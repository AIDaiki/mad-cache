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
//! * Each step uses the kind of access that fits it:
//!   * Unpacking a `.7z` needs the whole archive, so it goes through the
//!     three callbacks of `get_or_try_insert_with_buf`. The archive is read in
//!     place while the download is still pinned, and copied into a reusable
//!     per-thread scratch buffer (`alloc_buf`) once it is discardable.
//!   * A packed CAB is a small part of a floppy image, and a file is a small
//!     part of the solid stream that a CAB unpacks to. Both are taken out with
//!     `get_range_into_or_insert`, which on a hit copies and verifies only the
//!     pages of the requested range instead of the whole entry.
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
use mad_cache::concurrent::{AccessError, Allocator, PinnedBuf, asynchronous, blocking};
use mad_cache::{Limits, Policy};

/// Size of a floppy `.7z` archive and of the image it unpacks to.
const FLOPPY_LEN: usize = 64 * 1024;
/// Size of a packed CAB inside a floppy image.
const CAB_PACKED_LEN: usize = 16 * 1024;
/// Size of the solid stream that a CAB unpacks to.
const CAB_UNPACKED_LEN: usize = 256 * 1024;
/// Size of every file in a CAB.
const FILE_LEN: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ArchiveKey {
    /// Compressed floppy archive downloaded asynchronously (e.g. `disk01.7z`).
    Floppy7z(u8),
    /// Unpacked floppy image produced synchronously on CPU workers.
    FloppyImg(u8),
    /// Solid stream unpacked from a CAB archive found in a floppy image.
    Cab { disk: u8, name: &'static str },
}

#[derive(Clone, Copy)]
struct RecipeEntry {
    disk: u8,
    cab: &'static str,
    /// Offset of the packed CAB in the floppy image.
    cab_offset: usize,
    file: &'static str,
    /// Offset of the file in the unpacked CAB stream.
    file_offset: usize,
    target_path: &'static str,
}

const RECIPES: &[RecipeEntry] = &[
    RecipeEntry {
        disk: 1,
        cab: "WIN95_01.CAB",
        cab_offset: 4096,
        file: "KERNEL32.DLL",
        file_offset: 8 * 1024,
        target_path: "WINDOWS/SYSTEM/KERNEL32.DLL",
    },
    RecipeEntry {
        disk: 1,
        cab: "WIN95_01.CAB",
        cab_offset: 4096,
        file: "GDI32.DLL",
        file_offset: 200 * 1024,
        target_path: "WINDOWS/SYSTEM/GDI32.DLL",
    },
    RecipeEntry {
        disk: 1,
        cab: "WIN95_02.CAB",
        cab_offset: 4096 + CAB_PACKED_LEN,
        file: "USER32.DLL",
        // The last file of the stream: everything before it must be unpacked
        // to reach it, but only its own pages are copied out.
        file_offset: CAB_UNPACKED_LEN - FILE_LEN,
        target_path: "WINDOWS/SYSTEM/USER32.DLL",
    },
    RecipeEntry {
        disk: 2,
        cab: "WIN95_03.CAB",
        cab_offset: 4096,
        file: "EXPLORER.EXE",
        file_offset: 100 * 1024,
        target_path: "WINDOWS/EXPLORER.EXE",
    },
    RecipeEntry {
        disk: 2,
        cab: "WIN95_03.CAB",
        cab_offset: 4096,
        file: "NOTEPAD.EXE",
        file_offset: CAB_UNPACKED_LEN - FILE_LEN,
        target_path: "WINDOWS/NOTEPAD.EXE",
    },
    RecipeEntry {
        disk: 2,
        cab: "WIN95_04.CAB",
        cab_offset: 4096 + CAB_PACKED_LEN,
        file: "CALC.EXE",
        file_offset: 0,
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
    /// Whole `.7z` archives read in place from a pinned mapping.
    pinned_reads: AtomicUsize,
    /// Whole `.7z` archives copied out of discardable memory.
    copied_reads: AtomicUsize,
    /// Bytes copied out by range reads.
    range_bytes: AtomicUsize,
}

impl Counters {
    fn new() -> Self {
        Self {
            downloads: AtomicUsize::new(0),
            seven_zip_unpacks: AtomicUsize::new(0),
            cab_extractions: AtomicUsize::new(0),
            pinned_reads: AtomicUsize::new(0),
            copied_reads: AtomicUsize::new(0),
            range_bytes: AtomicUsize::new(0),
        }
    }
}

/// Deterministic synthetic payload representing a compressed 7z floppy archive.
fn synthetic_7z(disk: u8) -> Vec<u8> {
    let mut out = vec![0u8; FLOPPY_LEN];
    for (i, b) in out.iter_mut().enumerate() {
        *b = floppy_image_byte(disk, i) ^ 0xA5;
    }
    out
}

/// Byte `i` of the floppy image that `synthetic_7z(disk)` unpacks to.
fn floppy_image_byte(disk: u8, i: usize) -> u8 {
    disk.wrapping_mul(31).wrapping_add((i % 251) as u8)
}

/// Byte `p` of the solid stream that a packed CAB unpacks to.
fn cab_stream_byte(packed: impl Fn(usize) -> u8, p: usize) -> u8 {
    packed(p % CAB_PACKED_LEN).wrapping_add((p / CAB_PACKED_LEN) as u8)
}

/// Expected file payload, computed without the cache.
fn expected_file_bytes(entry: RecipeEntry) -> Vec<u8> {
    (entry.file_offset..entry.file_offset + FILE_LEN)
        .map(|p| cab_stream_byte(|q| floppy_image_byte(entry.disk, entry.cab_offset + q), p))
        .collect()
}

/// Asynchronous downloader populating `ArchiveKey::Floppy7z(disk)`.
async fn download_floppy_7z<C: asynchronous::Cache<ArchiveKey>>(
    cache: &C,
    disk: u8,
    counters: &Counters,
) -> io::Result<usize> {
    cache
        .get_or_try_insert(
            &ArchiveKey::Floppy7z(disk),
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

/// Unpacks a floppy image from its `.7z` archive, as the `produce` callback of
/// `ArchiveKey::FloppyImg`.
///
/// Unpacking needs the whole archive, so this is a job for the three
/// callbacks: `use_data` reads the archive in place while it is still pinned,
/// and `alloc_buf` lends `scratch` only if it is already discardable.
fn unpack_floppy_image<C: blocking::Cache<ArchiveKey>>(
    cache: &C,
    disk: u8,
    alloc: Allocator<C::Backend>,
    scratch: &mut Vec<u8>,
    counters: &Counters,
) -> io::Result<PinnedBuf<C::Backend>> {
    counters.seven_zip_unpacks.fetch_add(1, Ordering::SeqCst);
    cache
        .get_or_try_insert_with_buf(
            &ArchiveKey::Floppy7z(disk),
            // Runs only if nobody has started the download yet. If the async
            // downloader is in flight, this worker waits for it instead.
            |alloc| {
                counters.downloads.fetch_add(1, Ordering::SeqCst);
                alloc.from_slice(&synthetic_7z(disk))
            },
            |archive| {
                if archive.is_pinned() {
                    counters.pinned_reads.fetch_add(1, Ordering::SeqCst);
                } else {
                    counters.copied_reads.fetch_add(1, Ordering::SeqCst);
                }
                let mut img = alloc.alloc(archive.len())?;
                for (dst, &src) in img.iter_mut().zip(archive.iter()) {
                    *dst = src ^ 0xA5;
                }
                Ok(img)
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

/// Unpacks the solid stream of a CAB, as the `produce` callback of
/// `ArchiveKey::Cab`.
///
/// The packed CAB is a small part of the floppy image, so a range read takes
/// just that part out of the image, unpacking the image first if needed.
fn unpack_cab<C: blocking::Cache<ArchiveKey>>(
    cache: &C,
    entry: RecipeEntry,
    alloc: Allocator<C::Backend>,
    scratch: &mut Vec<u8>,
    counters: &Counters,
) -> io::Result<PinnedBuf<C::Backend>> {
    counters.cab_extractions.fetch_add(1, Ordering::SeqCst);
    let mut packed = vec![0u8; CAB_PACKED_LEN];
    cache.get_range_into_or_insert(
        &ArchiveKey::FloppyImg(entry.disk),
        entry.cab_offset,
        &mut packed,
        |alloc| unpack_floppy_image(cache, entry.disk, alloc, scratch, counters),
    )?;
    counters
        .range_bytes
        .fetch_add(packed.len(), Ordering::SeqCst);

    let mut stream = alloc.alloc(CAB_UNPACKED_LEN)?;
    for (p, byte) in stream.iter_mut().enumerate() {
        *byte = cab_stream_byte(|q| packed[q], p);
    }
    Ok(stream)
}

/// Synchronous CPU-bound helper that copies one file out of its CAB,
/// recursively resolving `Cab { disk, name }` -> `FloppyImg(disk)` ->
/// `Floppy7z(disk)` inside the same cache for whatever is not cached yet.
///
/// The CAB is a solid archive: reaching a file means unpacking everything
/// before it. The range read does that at most once for all the files of the
/// CAB, and then copies and verifies only the pages of each file.
fn extract_file_sync<C: blocking::Cache<ArchiveKey>>(
    cache: &C,
    entry: RecipeEntry,
    scratch: &mut Vec<u8>,
    counters: &Counters,
) -> io::Result<Vec<u8>> {
    let mut file = vec![0u8; FILE_LEN];
    cache.get_range_into_or_insert(
        &ArchiveKey::Cab {
            disk: entry.disk,
            name: entry.cab,
        },
        entry.file_offset,
        &mut file,
        |alloc| unpack_cab(cache, entry, alloc, scratch, counters),
    )?;
    counters.range_bytes.fetch_add(file.len(), Ordering::SeqCst);
    Ok(file)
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
                assert_eq!(bytes, expected_file_bytes(recipe));
                Ok::<_, io::Error>((recipe, bytes.len()))
            }));
        }

        for h in download_handles {
            let len = h.join().expect("downloader thread panicked")?;
            assert_eq!(len, FLOPPY_LEN);
        }
        for h in worker_handles {
            let (recipe, len) = h.join().expect("worker thread panicked")?;
            println!(
                "extracted {} ({len} bytes) from {} on disk {} to {}",
                recipe.file, recipe.cab, recipe.disk, recipe.target_path
            );
        }
        Ok(())
    })?;

    // Run a second pass synchronously. Every CAB is in discardable memory by
    // now, so each read copies and verifies only the pages of one file.
    let before_second_pass = counters.range_bytes.load(Ordering::SeqCst);
    let mut scratch = Vec::new();
    for &recipe in RECIPES {
        let bytes = extract_file_sync(&cache.blocking(), recipe, &mut scratch, &counters)?;
        assert_eq!(bytes, expected_file_bytes(recipe));
    }
    let second_pass_bytes = counters.range_bytes.load(Ordering::SeqCst) - before_second_pass;

    assert_eq!(counters.downloads.load(Ordering::SeqCst), 2);
    assert_eq!(counters.seven_zip_unpacks.load(Ordering::SeqCst), 2);
    assert_eq!(counters.cab_extractions.load(Ordering::SeqCst), 4);
    assert_eq!(second_pass_bytes, RECIPES.len() * FILE_LEN);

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
        "whole 7z reads: {} zero-copy pinned, {} verified discardable copies",
        counters.pinned_reads.load(Ordering::SeqCst),
        counters.copied_reads.load(Ordering::SeqCst),
    );
    println!(
        "range reads: {} KiB in total; the second pass copied {} KiB out of {} KiB of cached CABs",
        counters.range_bytes.load(Ordering::SeqCst) / 1024,
        second_pass_bytes / 1024,
        4 * CAB_UNPACKED_LEN / 1024,
    );

    Ok(())
}
