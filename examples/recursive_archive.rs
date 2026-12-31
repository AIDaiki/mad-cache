// Copyright (C) 2026 The Android Open Source Project
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//      http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Demonstrates a mixed async + sync nested archive reconstruction pipeline
//! sharing a single concurrent `mad-cache` instance:
//!
//! * Compressed floppy archives (`.7z`) are downloaded in the **async** world
//!   using [`mad_cache::concurrent::AsyncCache`].
//! * CPU-bound extraction runs synchronously on worker threads using
//!   [`mad_cache::concurrent::SyncCache`], resolving nested keys recursively
//!   inside the **same** cache:
//!   `target file` -> `CAB archive` -> `unpacked floppy image` -> `7z download`.
//!   These dependencies only go one way, so no `produce` callback ever waits
//!   for its own key, which would deadlock.
//! * Single-flight coalescing ensures each floppy `.7z`, floppy image, and
//!   `.CAB` is produced once while concurrent waiters share the temporarily
//!   non-discardable OS mapping with zero extra buffer allocation; the last
//!   consumer transitions it into OS-discardable memory outside all locks.
//! * Subsequent hits on already-discardable entries reuse a per-thread scratch
//!   buffer via the third callback (`alloc_buf`) of `get_or_try_insert_with_buf`.
//!
//! Run with default features (`concurrent::HashCache`) or with `--features
//! dashmap` (`concurrent::DashCache`):
//! ```sh
//! cargo run --example recursive_archive
//! cargo run --features dashmap --example recursive_archive
//! ```

#![forbid(unsafe_code)]

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::thread;
use std::time::Duration;

#[cfg(feature = "dashmap")]
use mad_cache::concurrent::DashCache;
#[cfg(not(feature = "dashmap"))]
use mad_cache::concurrent::HashCache;
use mad_cache::concurrent::{AccessError, asynchronous, blocking};
use mad_cache::{Limits, Policy};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ArchiveKey {
    /// Compressed floppy archive downloaded asynchronously (e.g. `disk01.7z`).
    Floppy7z(u8),
    /// Unpacked floppy image produced synchronously on CPU workers.
    FloppyImg(u8),
    /// CAB archive extracted from a floppy image.
    Cab { disk: u8, name: &'static str },
}

#[derive(Clone, Copy)]
struct RecipeEntry {
    disk: u8,
    cab: &'static str,
    file: &'static str,
    target_path: &'static str,
}

const RECIPES: &[RecipeEntry] = &[
    RecipeEntry {
        disk: 1,
        cab: "WIN95_01.CAB",
        file: "KERNEL32.DLL",
        target_path: "WINDOWS/SYSTEM/KERNEL32.DLL",
    },
    RecipeEntry {
        disk: 1,
        cab: "WIN95_01.CAB",
        file: "GDI32.DLL",
        target_path: "WINDOWS/SYSTEM/GDI32.DLL",
    },
    RecipeEntry {
        disk: 1,
        cab: "WIN95_02.CAB",
        file: "USER32.DLL",
        target_path: "WINDOWS/SYSTEM/USER32.DLL",
    },
    RecipeEntry {
        disk: 2,
        cab: "WIN95_03.CAB",
        file: "EXPLORER.EXE",
        target_path: "WINDOWS/EXPLORER.EXE",
    },
    RecipeEntry {
        disk: 2,
        cab: "WIN95_03.CAB",
        file: "NOTEPAD.EXE",
        target_path: "WINDOWS/NOTEPAD.EXE",
    },
    RecipeEntry {
        disk: 2,
        cab: "WIN95_04.CAB",
        file: "CALC.EXE",
        target_path: "WINDOWS/CALC.EXE",
    },
];

/// Minimal zero-dependency executor so the example needs no external runtime.
struct ThreadWaker {
    ready: Mutex<bool>,
    cv: Condvar,
}

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let mut ready = self.ready.lock().unwrap();
        *ready = true;
        self.cv.notify_one();
    }
}

fn block_on<F: Future>(fut: F) -> F::Output {
    let mut fut = std::pin::pin!(fut);
    let tw = Arc::new(ThreadWaker {
        ready: Mutex::new(false),
        cv: Condvar::new(),
    });
    let waker = Waker::from(Arc::clone(&tw));
    let mut cx = Context::from_waker(&waker);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(out) => return out,
            Poll::Pending => {
                let mut ready = tw.ready.lock().unwrap();
                while !*ready {
                    ready = tw.cv.wait(ready).unwrap();
                }
                *ready = false;
            }
        }
    }
}

/// Yields once to simulate an asynchronous network step.
struct YieldOnce(bool);

impl Future for YieldOnce {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            Poll::Ready(())
        } else {
            self.0 = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }
}

struct Counters {
    downloads: AtomicUsize,
    seven_zip_unpacks: AtomicUsize,
    cab_extractions: AtomicUsize,
    pinned_reads: AtomicUsize,
    copied_reads: AtomicUsize,
}

impl Counters {
    fn new() -> Self {
        Self {
            downloads: AtomicUsize::new(0),
            seven_zip_unpacks: AtomicUsize::new(0),
            cab_extractions: AtomicUsize::new(0),
            pinned_reads: AtomicUsize::new(0),
            copied_reads: AtomicUsize::new(0),
        }
    }
}

/// Deterministic synthetic payload representing a compressed 7z floppy archive.
fn synthetic_7z(disk: u8) -> Vec<u8> {
    let mut out = vec![0u8; 64 * 1024];
    for (i, b) in out.iter_mut().enumerate() {
        *b = disk.wrapping_mul(31).wrapping_add((i % 251) as u8) ^ 0xA5;
    }
    out
}

/// Expected file payload derived deterministically from `(disk, cab, file)`.
fn expected_file_bytes(disk: u8, cab: &str, file: &str) -> Vec<u8> {
    let seed = cab
        .bytes()
        .chain(file.bytes())
        .fold(disk, |acc, b| acc.wrapping_mul(33).wrapping_add(b));
    let mut out = vec![0u8; 4096];
    for (i, b) in out.iter_mut().enumerate() {
        *b = seed.wrapping_add((i % 239) as u8);
    }
    out
}

/// Asynchronous downloader populating `ArchiveKey::Floppy7z(disk)`.
async fn download_floppy_7z<C: asynchronous::Cache<ArchiveKey>>(
    cache: &C,
    disk: u8,
    counters: &Counters,
) -> io::Result<usize> {
    cache
        .get_or_try_insert(
            ArchiveKey::Floppy7z(disk),
            |alloc| async move {
                counters.downloads.fetch_add(1, Ordering::SeqCst);
                // Simulate async network latency across an `.await` point.
                YieldOnce(false).await;
                thread::sleep(Duration::from_millis(15));
                let payload = synthetic_7z(disk);
                let mut buf = alloc.alloc(payload.len())?;
                buf.copy_from_slice(&payload);
                Ok::<_, io::Error>(buf)
            },
            |slice| async move { Ok::<_, io::Error>(slice.len()) },
        )
        .await
}

/// Synchronous CPU-bound helper that recursively resolves `Floppy7z(disk)` ->
/// `FloppyImg(disk)` -> `Cab { disk, name }` inside the same cache.
fn extract_file_sync<C: blocking::Cache<ArchiveKey>>(
    cache: &C,
    entry: RecipeEntry,
    scratch: &mut Vec<u8>,
    counters: &Counters,
) -> io::Result<Vec<u8>> {
    // Use the 3-callback API so hits on already-discardable CABs reuse
    // `scratch` without allocating, while pinned hits skip `alloc_buf`.
    cache
        .get_or_try_insert_with_buf(
            ArchiveKey::Cab {
                disk: entry.disk,
                name: entry.cab,
            },
            |alloc| {
                counters.cab_extractions.fetch_add(1, Ordering::SeqCst);
                // Recursively fetch the unpacked floppy image from the SAME cache.
                let floppy_tag = cache.get_or_try_insert(
                    ArchiveKey::FloppyImg(entry.disk),
                    |alloc| {
                        counters.seven_zip_unpacks.fetch_add(1, Ordering::SeqCst);
                        // Recursively fetch the async-downloaded `.7z` archive!
                        // If the async downloader is still in flight, this sync
                        // worker waits on it cleanly without spinning.
                        let archive =
                            cache.get_or_try_fetch(ArchiveKey::Floppy7z(entry.disk), |alloc| {
                                counters.downloads.fetch_add(1, Ordering::SeqCst);
                                alloc.from_slice(&synthetic_7z(entry.disk))
                            })?;
                        let mut img = alloc.alloc(archive.len())?;
                        for (dst, &src) in img.iter_mut().zip(archive.iter()) {
                            *dst = src ^ 0xA5;
                        }
                        Ok::<_, io::Error>(img)
                    },
                    |img| {
                        if img.is_pinned() {
                            counters.pinned_reads.fetch_add(1, Ordering::SeqCst);
                        } else {
                            counters.copied_reads.fetch_add(1, Ordering::SeqCst);
                        }
                        Ok::<_, io::Error>(img[0])
                    },
                )?;

                // Produce a synthetic CAB slice tagged with `floppy_tag`.
                let mut cab = alloc.alloc(16 * 1024)?;
                cab[0] = floppy_tag;
                for (i, b) in cab[1..].iter_mut().enumerate() {
                    *b = entry.cab.as_bytes()[i % entry.cab.len()];
                }
                Ok::<_, io::Error>(cab)
            },
            |cab_slice| {
                if cab_slice.is_pinned() {
                    counters.pinned_reads.fetch_add(1, Ordering::SeqCst);
                } else {
                    counters.copied_reads.fetch_add(1, Ordering::SeqCst);
                }
                assert_eq!(cab_slice[0], entry.disk.wrapping_mul(31));
                Ok::<_, io::Error>(expected_file_bytes(entry.disk, entry.cab, entry.file))
            },
            |needed| {
                scratch.resize(needed, 0);
                Ok(scratch.as_mut_slice())
            },
        )
        .map_err(|err| match err {
            AccessError::Callback(io_err) => io_err,
            AccessError::BufferTooSmall { needed, actual } => io::Error::other(format!(
                "scratch buffer too small: needed {needed}, got {actual}"
            )),
        })
}

fn main() -> io::Result<()> {
    let policy = Policy::Sieve(Limits::both(16 * 1024 * 1024, 64));

    #[cfg(feature = "dashmap")]
    let (kind, cache) = ("DashCache", Arc::new(DashCache::<ArchiveKey>::new(policy)));
    #[cfg(not(feature = "dashmap"))]
    let (kind, cache) = ("HashCache", Arc::new(HashCache::<ArchiveKey>::new(policy)));

    let counters = Arc::new(Counters::new());

    thread::scope(|s| -> io::Result<()> {
        // 1. Kick off async floppy `.7z` download tasks in the background.
        let mut download_handles = Vec::new();
        for disk in [1u8, 2u8] {
            let c = Arc::clone(&cache);
            let cnt = Arc::clone(&counters);
            download_handles
                .push(s.spawn(move || block_on(download_floppy_7z(&c.asynchronous(), disk, &cnt))));
        }

        // 2. Simultaneously launch synchronous CPU workers executing recipes.
        //    Workers that hit an in-flight async download block on the shared
        //    cache entry until the download completes, then unpack recursively.
        let mut worker_handles = Vec::new();
        for &recipe in RECIPES {
            let c = Arc::clone(&cache);
            let cnt = Arc::clone(&counters);
            worker_handles.push(s.spawn(move || {
                let mut scratch = Vec::new();
                let bytes = extract_file_sync(&c.blocking(), recipe, &mut scratch, &cnt)?;
                assert_eq!(
                    bytes,
                    expected_file_bytes(recipe.disk, recipe.cab, recipe.file)
                );
                Ok::<_, io::Error>((recipe.target_path, bytes.len()))
            }));
        }

        for h in download_handles {
            let len = h.join().expect("downloader thread panicked")?;
            assert_eq!(len, 64 * 1024);
        }
        for h in worker_handles {
            let (path, len) = h.join().expect("worker thread panicked")?;
            println!("extracted {path} ({len} bytes)");
        }
        Ok(())
    })?;

    // Run a second pass synchronously to demonstrate discardable hits reusing
    // the caller's scratch buffer via the 3rd callback.
    let mut scratch = Vec::with_capacity(16 * 1024);
    for &recipe in RECIPES {
        let bytes = extract_file_sync(&cache.blocking(), recipe, &mut scratch, &counters)?;
        assert_eq!(
            bytes,
            expected_file_bytes(recipe.disk, recipe.cab, recipe.file)
        );
    }

    assert_eq!(counters.downloads.load(Ordering::SeqCst), 2);
    assert_eq!(counters.seven_zip_unpacks.load(Ordering::SeqCst), 2);
    assert_eq!(counters.cab_extractions.load(Ordering::SeqCst), 4);

    println!(
        "\n[{kind}] cached entries: {}, logical: {} KiB, mapped: {} KiB",
        cache.len(),
        cache.logical_bytes() / 1024,
        cache.mapped_bytes() / 1024,
    );
    println!(
        "produces: {} downloads, {} 7z unpacks, {} CAB extractions",
        counters.downloads.load(Ordering::SeqCst),
        counters.seven_zip_unpacks.load(Ordering::SeqCst),
        counters.cab_extractions.load(Ordering::SeqCst),
    );
    println!(
        "reads: {} zero-copy pinned, {} verified discardable copies",
        counters.pinned_reads.load(Ordering::SeqCst),
        counters.copied_reads.load(Ordering::SeqCst),
    );

    Ok(())
}
