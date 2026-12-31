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

//! Multithreading- and async-aware OS-reclaimable caches.
//!
//! Unlike wrapping [`crate::HashCache`] or [`crate::BTreeCache`] in a `Mutex`,
//! caches in this module hold internal metadata locks only for fast O(1) map
//! and eviction updates. Data production, copying out of discardable memory,
//! sentinel scanning, OS advising/unmapping, waiting, and user callbacks all
//! run **outside** cache locks, so unrelated keys never block one another and
//! callbacks may use the same cache, as long as the dependencies between keys
//! [form no cycle](#deadlocks).
//!
//! Each cache type supports both synchronous threads and asynchronous tasks on
//! the same instance using only `std::sync::{Mutex, Condvar}` and
//! `std::task::Waker` (runtime-agnostic, zero extra dependencies). Two sibling
//! traits with identical method names and mirror signatures — [`SyncCache`]
//! (also [`blocking::Cache`]) and [`AsyncCache`] (also [`asynchronous::Cache`])
//! — enable sync/async-generic code with `bisync2`, `async-generic`,
//! `maybe-async`, and `maybe-async-cfg2`.
//!
//! Two kinds of access share one single-flight engine. The callback-based
//! methods ([`SyncCache::get_or_try_insert_with_buf`] and the `get_or_*`
//! helpers built on it) hand a whole entry to the caller, without a copy while
//! the entry is freshly produced. The range reads
//! ([`SyncCache::get_range_into_or_insert`] and its siblings) copy a part of
//! an entry into the caller's slice and, on a hit, touch only the pages of
//! that part, which suits taking one small file out of a large unpacked
//! archive.
//!
//! # Example
//!
//! ```
//! use std::io;
//! use mad_cache::Policy;
//! use mad_cache::concurrent::{HashCache, SyncCache};
//!
//! let cache = HashCache::<String>::new(Policy::NoEviction);
//! let sum = cache
//!     .get_or_try_insert_with_buf(
//!         "blob",
//!         |alloc| {
//!             let mut buf = alloc.alloc(16)?;
//!             buf.fill(3);
//!             Ok::<_, io::Error>(buf)
//!         },
//!         |data| Ok(data.iter().map(|&b| usize::from(b)).sum::<usize>()),
//!         |len| Ok(vec![0u8; len]),
//!     )
//!     .unwrap();
//! assert_eq!(sum, 48);
//! ```
//!
//! # Deadlocks
//!
//! No cache lock is held while `produce`, `use_data`, or `alloc_buf` run, so
//! these callbacks may use the same cache: `produce` for a file can request
//! the archive that contains it, whose `produce` requests a disk image, and
//! so on.
//!
//! Waiting for another caller's result is still a dependency between keys.
//! The `get_or_*` and `get_range_into_or_*` methods of [`SyncCache`] and
//! [`AsyncCache`] wait while another caller's `produce` for the same key is
//! running, so that all callers share one result. Such waits must not form a
//! cycle:
//!
//! * `produce` for key `A` that requests `A` again waits for itself.
//! * If `produce` for `X` requests `Y` while another thread's `produce` for
//!   `Y` requests `X`, each waits for the other.
//!
//! The cache does not detect cycles. The threads involved stay blocked and
//! the futures involved stay pending, along with every other caller waiting
//! for one of those keys. Dropping one of the futures breaks the cycle; a
//! cycle of blocked threads never ends. Make sure that `produce` never
//! waits, directly or through other keys, for its own key.
//!
//! Only a running `produce` makes other callers wait:
//!
//! * Once `produce` returns, the data is available to everyone, and
//!   `use_data` may even request its own key again.
//! * `get`, `get_into`, `get_range`, and `get_range_into` never wait for a
//!   producer. They report a miss for a key that is still being produced, as
//!   do `contains_key` and `slice_len`.
//! * A `produce` that fails, panics, or is cancelled wakes its waiters, and
//!   one of them takes over with its own `produce`.
//!
//! In async code, a producing future keeps its key in production until it
//! completes or is dropped, so its waiters make no progress while nobody
//! polls it. A blocking [`SyncCache`] call inside an async task blocks the
//! executor thread while it waits, which deadlocks if the producer needs
//! that thread; use [`AsyncCache`] there.
//!
//! The key's `Hash`, `Eq`, `Ord`, `Borrow`, `ToOwned`, `Clone`, and `Drop`
//! implementations and the hasher may run under internal locks and must not
//! use the cache.

#![forbid(unsafe_code)]

#[cfg(feature = "dashmap")]
mod dash;
mod flight;
mod map;
mod traits;

#[cfg(feature = "dashmap")]
pub use dash::DashCache;
pub use flight::{AccessError, Allocator, CachedSlice, PinnedBuf, RangeError};
pub use map::{BTreeCache, HashCache};
pub use traits::{AsyncCache, ConcurrentCache, KeyedCache, SyncCache, asynchronous, blocking};

#[cfg(test)]
mod tests {
    use std::borrow::Borrow;
    use std::collections::hash_map::RandomState;
    use std::future::Future;
    use std::io;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, Condvar, Mutex};
    use std::task::{Context, Poll, Wake, Waker};
    use std::thread;

    use super::*;
    use crate::sys::Madvise;
    use crate::{Limits, OutOfBounds, Policy};

    /// Minimal zero-dependency single-future executor for testing `AsyncCache`
    /// across threads without external async runtime crates.
    struct ThreadWaker {
        ready: Mutex<bool>,
        cv: Condvar,
    }

    impl ThreadWaker {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                ready: Mutex::new(false),
                cv: Condvar::new(),
            })
        }

        fn wait(&self) {
            let mut ready = self.ready.lock().unwrap();
            while !*ready {
                ready = self.cv.wait(ready).unwrap();
            }
            *ready = false;
        }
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

    pub(crate) fn block_on<F: Future>(fut: F) -> F::Output {
        let mut fut = std::pin::pin!(fut);
        let tw = ThreadWaker::new();
        let waker = Waker::from(Arc::clone(&tw));
        let mut cx = Context::from_waker(&waker);
        loop {
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(val) => return val,
                Poll::Pending => tw.wait(),
            }
        }
    }

    /// Counting waker that lets tests poll a future manually step-by-step and
    /// drop it mid-flight to verify async cancellation safety.
    struct FlagWaker(AtomicBool);

    impl Wake for FlagWaker {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// One-shot async gate used to pause a producer at an `.await` point.
    struct Gate {
        state: Mutex<(bool, Option<Waker>)>,
    }

    impl Gate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new((false, None)),
            })
        }

        fn open(&self) {
            let waker = {
                let mut g = self.state.lock().unwrap();
                g.0 = true;
                g.1.take()
            };
            if let Some(w) = waker {
                w.wake();
            }
        }

        fn wait(self: &Arc<Self>) -> GateWait {
            GateWait(Arc::clone(self))
        }
    }

    struct GateWait(Arc<Gate>);

    impl Future for GateWait {
        type Output = ();

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            let mut g = self.0.state.lock().unwrap();
            if g.0 {
                Poll::Ready(())
            } else {
                g.1 = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }

    fn assert_send_future<F: Future + Send>(f: F) -> F {
        f
    }

    #[test]
    fn single_flight_coalesces_waiters_and_skips_alloc_buf_until_sealed() {
        let cache = Arc::new(HashCache::<&str>::new(Policy::NoEviction));
        let produced = Arc::new(AtomicUsize::new(0));
        let alloc_calls = Arc::new(AtomicUsize::new(0));
        let pinned_hits = Arc::new(AtomicUsize::new(0));
        let prod_started = Arc::new(Barrier::new(2));
        let release_prod = Arc::new(Barrier::new(2));
        let all_consuming = Arc::new(Barrier::new(4));

        thread::scope(|s| {
            // Producer thread pauses mid-production so 3 waiters pile up.
            let c0 = Arc::clone(&cache);
            let p0 = Arc::clone(&produced);
            let a0 = Arc::clone(&alloc_calls);
            let ph0 = Arc::clone(&pinned_hits);
            let ps0 = Arc::clone(&prod_started);
            let rp0 = Arc::clone(&release_prod);
            let ac0 = Arc::clone(&all_consuming);
            s.spawn(move || {
                let res = c0.blocking().get_or_try_insert_with_buf(
                    &"chunk",
                    |alloc| {
                        p0.fetch_add(1, Ordering::SeqCst);
                        ps0.wait();
                        rp0.wait();
                        let mut buf = alloc.alloc(8192)?;
                        buf.fill(0x5a);
                        Ok::<_, io::Error>(buf)
                    },
                    |data| {
                        assert!(data.is_pinned());
                        ph0.fetch_add(1, Ordering::SeqCst);
                        ac0.wait();
                        Ok(data.len())
                    },
                    |len| {
                        a0.fetch_add(1, Ordering::SeqCst);
                        Ok(vec![0u8; len])
                    },
                );
                assert_eq!(res.unwrap(), 8192);
            });

            // Wait until the producer holds the Active slot, then spawn 3
            // waiters and release the producer.
            prod_started.wait();
            let mut handles = Vec::new();
            for _ in 0..3 {
                let c = Arc::clone(&cache);
                let p = Arc::clone(&produced);
                let a = Arc::clone(&alloc_calls);
                let ph = Arc::clone(&pinned_hits);
                let ac = Arc::clone(&all_consuming);
                handles.push(s.spawn(move || {
                    let res = c.blocking().get_or_try_insert_with_buf(
                        &"chunk",
                        |_| {
                            p.fetch_add(1, Ordering::SeqCst);
                            unreachable!("waiter must not produce");
                        },
                        |data| {
                            assert!(data.is_pinned());
                            assert!(data.iter().all(|&b| b == 0x5a));
                            ph.fetch_add(1, Ordering::SeqCst);
                            ac.wait();
                            Ok::<_, io::Error>(data[0])
                        },
                        |len| {
                            a.fetch_add(1, Ordering::SeqCst);
                            Ok(vec![0u8; len])
                        },
                    );
                    assert_eq!(res.unwrap(), 0x5a);
                }));
            }
            // Wait until all 3 waiters have queued alongside the producer.
            while cache.active_holders("chunk") < 4 {
                thread::yield_now();
            }
            release_prod.wait();
            for h in handles {
                h.join().unwrap();
            }
        });

        assert_eq!(produced.load(Ordering::SeqCst), 1);
        assert_eq!(pinned_hits.load(Ordering::SeqCst), 4);
        assert_eq!(alloc_calls.load(Ordering::SeqCst), 0);
        assert_eq!(cache.len(), 1);
        assert!(cache.contains_key(&"chunk"));
        cache.check_invariants();

        // Subsequent hit reads from discardable memory via the 3rd callback.
        let mut scratch = vec![0u8; 8192];
        let mut used_copied = false;
        let len = cache
            .blocking()
            .get_or_try_insert_with_buf(
                &"chunk",
                |_| unreachable!("already cached"),
                |data| {
                    assert!(!data.is_pinned());
                    assert!(data.iter().all(|&b| b == 0x5a));
                    used_copied = true;
                    Ok::<_, io::Error>(data.len())
                },
                |needed| {
                    alloc_calls.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(needed, 8192);
                    Ok(&mut scratch[..])
                },
            )
            .unwrap();
        assert_eq!(len, 8192);
        assert!(used_copied);
        assert_eq!(alloc_calls.load(Ordering::SeqCst), 1);
        cache.check_invariants();
    }

    #[test]
    fn buffer_too_small_and_os_reclamation_fallback() {
        let cache = HashCache::<&str>::new(Policy::NoEviction);
        assert!(cache.insert(&"k", b"hello world").unwrap());

        // Short buffer returns BufferTooSmall without panicking or removing.
        let err = cache
            .blocking()
            .get_or_try_insert_with_buf(
                &"k",
                |_| unreachable!("already cached"),
                |_| -> io::Result<()> { unreachable!("must not run on short buffer") },
                |_| Ok::<_, io::Error>([0u8; 4]),
            )
            .unwrap_err();
        assert!(matches!(
            err,
            AccessError::BufferTooSmall {
                needed: 11,
                actual: 4
            }
        ));
        assert!(cache.contains_key("k"));

        // Forced OS reclamation falls back to producing fresh data.
        assert!(cache.force_discard("k"));
        let mut alloc_count = 0usize;
        let out = cache
            .blocking()
            .get_or_try_insert_with_buf(
                &"k",
                |alloc| alloc.from_slice(b"regenerated"),
                |data| {
                    assert!(data.is_pinned());
                    Ok::<_, io::Error>(data.to_vec())
                },
                |len| {
                    alloc_count += 1;
                    Ok(vec![0u8; len])
                },
            )
            .unwrap();
        assert_eq!(out, b"regenerated");
        assert_eq!(alloc_count, 1);
        assert_eq!(
            cache.blocking().get(&"k").as_deref(),
            Some(b"regenerated".as_slice())
        );

        // Post-reclaim race where a concurrent insert installs a larger entry
        // after `alloc_buf` already returned a smaller buffer: falls back
        // directly to `produce` -> `use_data` on non-discardable memory
        // without returning `BufferTooSmall` or clobbering the racing entry.
        assert!(cache.insert(&"grow", b"tiny").unwrap());
        assert!(cache.force_discard("grow"));
        let mut alloc_calls = 0usize;
        let out = cache
            .blocking()
            .get_or_try_insert_with_buf(
                &"grow",
                |alloc| alloc.from_slice(b"local-pinned-fallback"),
                |data| {
                    assert!(data.is_pinned());
                    Ok::<_, io::Error>(data.to_vec())
                },
                |len| {
                    alloc_calls += 1;
                    assert_eq!(len, 4);
                    // Simulate a racing writer installing a larger entry while
                    // we hold the old reclaimed entry handle.
                    assert!(cache.insert(&"grow", b"much-larger-racing-entry").unwrap());
                    Ok(vec![0u8; len])
                },
            )
            .unwrap();
        assert_eq!(out, b"local-pinned-fallback");
        assert_eq!(alloc_calls, 1);
        assert_eq!(
            cache.blocking().get(&"grow").as_deref(),
            Some(b"much-larger-racing-entry".as_slice())
        );
        cache.check_invariants();
    }

    #[test]
    fn recursive_callbacks_do_not_deadlock() {
        // Models nested extraction: file -> cab -> floppy, plus recursive
        // lookup inside `use_data` (including re-reading the same key!).
        let cache = BTreeCache::<String>::new(Policy::Sieve(Limits::entries(16)));

        let result = cache
            .blocking()
            .get_or_try_insert_with_buf(
                &"file.dll".to_string(),
                |alloc| {
                    let cab_bytes = cache
                        .blocking()
                        .get_or_try_insert_with_buf(
                            &"win95.cab".to_string(),
                            |alloc| {
                                let floppy = cache
                                    .blocking()
                                    .get_or_try_insert_with_buf(
                                        &"disk1.7z".to_string(),
                                        |alloc| alloc.from_slice(b"FLOPPY:CAB:FILE"),
                                        |data| Ok::<_, io::Error>(data.to_vec()),
                                        |len| Ok(vec![0u8; len]),
                                    )
                                    .map_err(|e| e.into_callback().unwrap())?;
                                alloc.from_slice(&floppy[7..])
                            },
                            |data| {
                                // Re-enter cache for the SAME key while still
                                // in `Consuming` state!
                                let nested = cache
                                    .blocking()
                                    .get_or_try_insert_with_buf(
                                        &"win95.cab".to_string(),
                                        |_| unreachable!("already pinned"),
                                        |inner| {
                                            assert!(inner.is_pinned());
                                            Ok::<_, io::Error>(inner.to_vec())
                                        },
                                        |_| -> io::Result<Vec<u8>> {
                                            unreachable!("pinned skips alloc_buf")
                                        },
                                    )
                                    .map_err(|e| e.into_callback().unwrap())?;
                                assert_eq!(&*data, nested.as_slice());
                                Ok::<_, io::Error>(data.to_vec())
                            },
                            |len| Ok(vec![0u8; len]),
                        )
                        .map_err(|e| e.into_callback().unwrap())?;
                    alloc.from_slice(&cab_bytes[4..])
                },
                |data| Ok::<_, io::Error>(data.to_vec()),
                |len| Ok(vec![0u8; len]),
            )
            .unwrap();

        assert_eq!(result, b"FILE");
        assert_eq!(cache.len(), 3);
        cache.check_invariants();
    }

    #[test]
    fn reads_of_a_key_in_production_miss_instead_of_waiting() {
        let cache = HashCache::<&str>::new(Policy::NoEviction);
        let sync = cache.blocking();

        let len = sync
            .get_or_try_insert(
                &"a",
                |alloc| {
                    // `produce` must not wait for its own key, but it may
                    // look at it: non-producing reads report a miss.
                    assert_eq!(sync.get(&"a"), None);
                    let mut dst = vec![1u8];
                    assert!(!sync.get_into(&"a", &mut dst));
                    assert!(dst.is_empty());
                    assert_eq!(sync.get_range(&"a", ..), Ok(None));
                    assert_eq!(sync.get_range_into(&"a", 0, &mut [0u8; 1]), Ok(false));
                    assert_eq!(block_on(cache.asynchronous().get(&"a")), None);
                    assert!(!cache.contains_key(&"a"));
                    assert_eq!(cache.slice_len(&"a"), None);
                    alloc.from_slice(b"abc")
                },
                |data| Ok::<_, io::Error>(data.len()),
            )
            .unwrap();
        assert_eq!(len, 3);
        assert_eq!(sync.get(&"a").as_deref(), Some(b"abc".as_slice()));
        cache.check_invariants();
    }

    #[test]
    fn dependency_cycles_stay_pending_until_a_future_is_dropped() {
        let cache = HashCache::<&str>::new(Policy::NoEviction);
        let ac = cache.asynchronous();
        let flag = || Arc::new(FlagWaker(AtomicBool::new(false)));

        // 1. `produce` for "a" requests "a": it waits for itself. Nothing
        //    wakes the future, and polling it again changes nothing.
        let w = flag();
        let waker = Waker::from(Arc::clone(&w));
        let mut cx = Context::from_waker(&waker);
        let mut fut = Box::pin(ac.get_or_fetch(&"a", |alloc| async move {
            let again = ac
                .get_or_fetch(&"a", |_| async move { unreachable!("a is in production") })
                .await?;
            alloc.from_slice(&again)
        }));
        for _ in 0..3 {
            assert!(fut.as_mut().poll(&mut cx).is_pending());
        }
        assert!(!w.0.load(Ordering::SeqCst));
        // The producer and its own nested waiter.
        assert_eq!(cache.active_holders("a"), 2);

        // Dropping the future releases the key for other callers.
        drop(fut);
        let a = block_on(ac.get_or_fetch(&"a", |alloc| async move { alloc.from_slice(b"a") }));
        assert_eq!(&*a.unwrap(), b"a");

        // 2. `produce` for "x" requests "y" while `produce` for "y" requests
        //    "x": each waits for the other.
        let gate = Gate::new();
        let (wx, wy) = (flag(), flag());
        let waker_x = Waker::from(Arc::clone(&wx));
        let waker_y = Waker::from(Arc::clone(&wy));
        let mut cx_x = Context::from_waker(&waker_x);
        let mut cx_y = Context::from_waker(&waker_y);
        let mut fut_x = Box::pin(ac.get_or_fetch(&"x", {
            let opened = gate.wait();
            move |alloc| async move {
                opened.await;
                let y = ac
                    .get_or_fetch(&"y", |_| async move { unreachable!("y is in production") })
                    .await?;
                alloc.from_slice(&y)
            }
        }));
        let mut fut_y = std::pin::pin!(ac.get_or_fetch(&"y", |alloc| async move {
            // Produces "x" itself once `fut_x` is dropped.
            let x = ac
                .get_or_fetch(&"x", |alloc| async move { alloc.from_slice(b"x") })
                .await?;
            alloc.from_slice(&x)
        }));
        // "x" is in production, paused at the gate.
        assert!(fut_x.as_mut().poll(&mut cx_x).is_pending());
        // "y" is in production and waits for "x".
        assert!(fut_y.as_mut().poll(&mut cx_y).is_pending());
        // "x" now waits for "y", which closes the cycle.
        gate.open();
        assert!(fut_x.as_mut().poll(&mut cx_x).is_pending());
        wx.0.store(false, Ordering::SeqCst);
        for _ in 0..3 {
            assert!(fut_x.as_mut().poll(&mut cx_x).is_pending());
            assert!(fut_y.as_mut().poll(&mut cx_y).is_pending());
        }
        assert!(!wx.0.load(Ordering::SeqCst));
        assert!(!wy.0.load(Ordering::SeqCst));

        // Dropping one future fails its flight, which wakes the other one.
        drop(fut_x);
        assert!(wy.0.load(Ordering::SeqCst));
        let y = match fut_y.as_mut().poll(&mut cx_y) {
            Poll::Ready(res) => res.unwrap(),
            Poll::Pending => panic!("the cycle is broken"),
        };
        assert_eq!(&*y, b"x");
        drop(y);
        assert_eq!(cache.blocking().get(&"x").as_deref(), Some(b"x".as_slice()));
        assert_eq!(cache.blocking().get(&"y").as_deref(), Some(b"x".as_slice()));
        cache.check_invariants();
    }

    #[test]
    fn producer_error_and_panic_wake_waiters_cleanly() {
        let cache = Arc::new(HashCache::<u32>::new(Policy::NoEviction));

        // 1. Producer returns Err -> waiter takes over and succeeds.
        let started = Arc::new(Barrier::new(2));
        let go = Arc::new(Barrier::new(2));
        thread::scope(|s| {
            let c1 = Arc::clone(&cache);
            let st1 = Arc::clone(&started);
            let go1 = Arc::clone(&go);
            s.spawn(move || {
                let err = c1
                    .blocking()
                    .get_or_try_insert_with_buf(
                        &1,
                        |_| {
                            st1.wait();
                            go1.wait();
                            Err::<PinnedBuf, _>(io::Error::other("network down"))
                        },
                        |_| -> io::Result<()> { unreachable!() },
                        |len| Ok(vec![0u8; len]),
                    )
                    .unwrap_err();
                assert!(matches!(err, AccessError::Callback(_)));
            });

            started.wait();
            let c2 = Arc::clone(&cache);
            let h2 = s.spawn(move || {
                c2.blocking()
                    .get_or_try_insert_with_buf(
                        &1,
                        |alloc| alloc.from_slice(b"fallback"),
                        |data| Ok::<_, io::Error>(data.to_vec()),
                        |len| Ok(vec![0u8; len]),
                    )
                    .unwrap()
            });
            while cache.active_holders(&1) < 2 {
                thread::yield_now();
            }
            go.wait();
            assert_eq!(h2.join().unwrap(), b"fallback");
        });

        // 2. Producer panics -> waiter still recovers cleanly.
        let started = Arc::new(Barrier::new(2));
        let go = Arc::new(Barrier::new(2));
        thread::scope(|s| {
            let c1 = Arc::clone(&cache);
            let st1 = Arc::clone(&started);
            let go1 = Arc::clone(&go);
            let h1 = s.spawn(move || {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let _ = c1.blocking().get_or_try_insert_with_buf(
                        &2,
                        |_| {
                            st1.wait();
                            go1.wait();
                            panic!("boom");
                        },
                        |_| Ok::<_, io::Error>(()),
                        |len| Ok(vec![0u8; len]),
                    );
                }))
            });

            started.wait();
            let c2 = Arc::clone(&cache);
            let h2 = s.spawn(move || {
                c2.blocking()
                    .get_or_try_insert_with_buf(
                        &2,
                        |alloc| alloc.from_slice(b"recovered"),
                        |data| Ok::<_, io::Error>(data.to_vec()),
                        |len| Ok(vec![0u8; len]),
                    )
                    .unwrap()
            });
            while cache.active_holders(&2) < 2 {
                thread::yield_now();
            }
            go.wait();
            assert!(h1.join().unwrap().is_err());
            assert_eq!(h2.join().unwrap(), b"recovered");
        });
        cache.check_invariants();
    }

    #[test]
    fn mixed_sync_and_async_interop_on_same_cache() {
        let cache = Arc::new(HashCache::<&str>::new(Policy::Lru(Limits::entries(8))));

        // Case 1: Async producer wakes a blocking sync waiter.
        let gate = Gate::new();
        let prod_entered = Arc::new(Barrier::new(2));
        thread::scope(|s| {
            let c_async = Arc::clone(&cache);
            let g_async = Arc::clone(&gate);
            let pe = Arc::clone(&prod_entered);
            let h_async = s.spawn(move || {
                block_on(assert_send_future(
                    c_async.asynchronous().get_or_try_insert_with_buf(
                        &"floppy",
                        move |alloc| async move {
                            pe.wait();
                            g_async.wait().await;
                            alloc.from_slice(b"async-downloaded-floppy")
                        },
                        |data| async move { Ok::<_, io::Error>(data.len()) },
                        |len| async move { Ok(vec![0u8; len]) },
                    ),
                ))
                .unwrap()
            });

            prod_entered.wait();
            let c_sync = Arc::clone(&cache);
            let h_sync = s.spawn(move || {
                c_sync
                    .blocking()
                    .get_or_try_insert_with_buf(
                        &"floppy",
                        |_| unreachable!("async task produces"),
                        |data| {
                            assert!(data.is_pinned());
                            Ok::<_, io::Error>(data.to_vec())
                        },
                        |_| -> io::Result<Vec<u8>> { unreachable!("pinned avoids alloc_buf") },
                    )
                    .unwrap()
            });

            while cache.active_holders("floppy") < 2 {
                thread::yield_now();
            }
            gate.open();
            assert_eq!(h_async.join().unwrap(), b"async-downloaded-floppy".len());
            assert_eq!(h_sync.join().unwrap(), b"async-downloaded-floppy");
        });

        // Case 2: Sync producer wakes an async waiter.
        let started = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        thread::scope(|s| {
            let c_sync = Arc::clone(&cache);
            let st = Arc::clone(&started);
            let rel = Arc::clone(&release);
            let h_sync = s.spawn(move || {
                c_sync
                    .blocking()
                    .get_or_try_insert_with_buf(
                        &"cab",
                        |alloc| {
                            st.wait();
                            rel.wait();
                            alloc.from_slice(b"sync-unpacked-cab")
                        },
                        |data| Ok::<_, io::Error>(data.len()),
                        |len| Ok(vec![0u8; len]),
                    )
                    .unwrap()
            });

            started.wait();
            let c_async = Arc::clone(&cache);
            let h_async = s.spawn(move || {
                block_on(assert_send_future(
                    c_async.asynchronous().get_or_try_insert_with_buf(
                        &"cab",
                        |_| async move { unreachable!("sync thread produces") },
                        |data| async move {
                            assert!(data.is_pinned());
                            Ok::<_, io::Error>(data.to_vec())
                        },
                        |_| async move {
                            if true {
                                unreachable!("pinned avoids alloc_buf");
                            }
                            Ok::<Vec<u8>, io::Error>(Vec::new())
                        },
                    ),
                ))
                .unwrap()
            });

            while cache.active_holders("cab") < 2 {
                thread::yield_now();
            }
            release.wait();
            assert_eq!(h_sync.join().unwrap(), b"sync-unpacked-cab".len());
            assert_eq!(h_async.join().unwrap(), b"sync-unpacked-cab");
        });

        // Direct async reads hit sealed entries.
        assert_eq!(
            block_on(cache.asynchronous().get(&"floppy")).as_deref(),
            Some(b"async-downloaded-floppy".as_slice())
        );
        assert_eq!(
            block_on(cache.asynchronous().get_range(&"cab", 5..13)),
            Ok(Some(b"unpacked".to_vec()))
        );
        cache.check_invariants();
    }

    #[test]
    fn async_cancellation_of_producer_and_waiter_never_hangs_or_leaks() {
        let cache = Arc::new(HashCache::<&str>::new(Policy::NoEviction));

        let async_cache = cache.asynchronous();

        // 1. Cancelled async producer detaches slot and wakes waiting task.
        let gate = Gate::new();
        let mut prod_fut = Box::pin(async_cache.get_or_try_insert_with_buf(
            &"cancel-prod",
            {
                let g = Arc::clone(&gate);
                move |alloc| async move {
                    g.wait().await;
                    alloc.from_slice(b"never")
                }
            },
            |data| async move { Ok::<_, io::Error>(data.to_vec()) },
            |len| async move { Ok(vec![0u8; len]) },
        ));
        let w1 = Arc::new(FlagWaker(AtomicBool::new(false)));
        let waker1 = Waker::from(Arc::clone(&w1));
        assert!(matches!(
            prod_fut.as_mut().poll(&mut Context::from_waker(&waker1)),
            Poll::Pending
        ));

        let mut wait_fut = std::pin::pin!(async_cache.get_or_try_insert_with_buf(
            &"cancel-prod",
            |alloc| async move { alloc.from_slice(b"after-cancel") },
            |data| async move { Ok::<_, io::Error>(data.to_vec()) },
            |len| async move { Ok(vec![0u8; len]) },
        ));
        let w2 = Arc::new(FlagWaker(AtomicBool::new(false)));
        let waker2 = Waker::from(Arc::clone(&w2));
        assert!(matches!(
            wait_fut.as_mut().poll(&mut Context::from_waker(&waker2)),
            Poll::Pending
        ));

        // Cancel producer before gate opens -> waiter's waker fires and waiter
        // completes by producing itself!
        drop(prod_fut);
        assert!(w2.0.load(Ordering::SeqCst));
        let res = match wait_fut.as_mut().poll(&mut Context::from_waker(&waker2)) {
            Poll::Ready(r) => r.unwrap(),
            Poll::Pending => panic!("waiter should complete after producer cancellation"),
        };
        assert_eq!(res, b"after-cancel");
        assert!(cache.contains_key(&"cancel-prod"));

        // 2. Cancelled async waiter AFTER producer completes into Consuming
        // still releases its holder claim and seals the entry!
        let gate2 = Gate::new();
        let mut prod2 = std::pin::pin!(async_cache.get_or_try_insert_with_buf(
            &"cancel-waiter",
            {
                let g = Arc::clone(&gate2);
                move |alloc| async move {
                    g.wait().await;
                    alloc.from_slice(b"sealed-despite-cancel")
                }
            },
            |data| async move { Ok::<_, io::Error>(data.to_vec()) },
            |len| async move { Ok(vec![0u8; len]) },
        ));
        let wp = Arc::new(FlagWaker(AtomicBool::new(false)));
        let waker_p = Waker::from(Arc::clone(&wp));
        assert!(matches!(
            prod2.as_mut().poll(&mut Context::from_waker(&waker_p)),
            Poll::Pending
        ));

        let mut waiter2 = Box::pin(async_cache.get_or_try_insert_with_buf(
            &"cancel-waiter",
            |_| async move { unreachable!() },
            |data| async move { Ok::<_, io::Error>(data.to_vec()) },
            |len| async move { Ok(vec![0u8; len]) },
        ));
        let ww = Arc::new(FlagWaker(AtomicBool::new(false)));
        let waker_w = Waker::from(Arc::clone(&ww));
        assert!(matches!(
            waiter2.as_mut().poll(&mut Context::from_waker(&waker_w)),
            Poll::Pending
        ));

        // Open gate and drive producer to completion. Entry stays in Consuming
        // because waiter2 still holds a claim.
        gate2.open();
        let p_out = match prod2.as_mut().poll(&mut Context::from_waker(&waker_p)) {
            Poll::Ready(r) => r.unwrap(),
            Poll::Pending => panic!("producer should complete"),
        };
        assert_eq!(p_out, b"sealed-despite-cancel");
        assert!(!cache.contains_key(&"cancel-waiter"));
        assert!(ww.0.load(Ordering::SeqCst));

        // Drop waiter2 WITHOUT polling it again -> Drop triggers sealing!
        drop(waiter2);
        assert!(cache.contains_key(&"cancel-waiter"));
        assert_eq!(
            cache.blocking().get(&"cancel-waiter").as_deref(),
            Some(b"sealed-despite-cancel".as_slice())
        );
        cache.check_invariants();
    }

    #[test]
    fn oversized_entries_still_deliver_data_without_evicting_neighbors() {
        let ps = <crate::DefaultBackend as crate::sys::sealed::Storage>::mapped_len_for(1).unwrap();
        let cache = BTreeCache::<u32>::new(Policy::Lru(Limits::bytes(ps)));
        assert!(cache.insert(&1, &[1u8; 32]).unwrap());

        let oversized = vec![9u8; ps + 1];
        let sum = cache
            .blocking()
            .get_or_try_insert_with_buf(
                &2,
                |alloc| alloc.from_slice(&oversized),
                |data| {
                    assert!(data.is_pinned());
                    Ok::<_, io::Error>(data.len())
                },
                |len| Ok(vec![0u8; len]),
            )
            .unwrap();
        assert_eq!(sum, ps + 1);
        // Oversized entry was not retained, and existing entry 1 survived.
        assert!(!cache.contains_key(&2));
        assert!(cache.contains_key(&1));
        assert_eq!(cache.blocking().get(&1).as_deref(), Some(&[1u8; 32][..]));
        // Forced OS reclamation on BTreeCache lazily removes the dead entry.
        assert!(cache.force_discard(&1));
        assert_eq!(cache.blocking().get(&1), None);
        assert!(cache.is_empty());
        cache.check_invariants();
    }

    #[test]
    fn direct_reads_writes_and_sibling_trait_generics() {
        // Demonstrates identical generic code across `blocking::Cache` and
        // `asynchronous::Cache` (the pattern used by bisync2 / maybe-async).
        fn load_sync<C: blocking::Cache<String>>(cache: &C, key: String) -> Vec<u8> {
            cache
                .get_or_try_insert_with_buf(
                    &key,
                    |alloc| alloc.from_slice(b"mirror-api"),
                    |data| Ok::<_, io::Error>(data.to_vec()),
                    |len| Ok(vec![0u8; len]),
                )
                .unwrap()
        }

        async fn load_async<C: asynchronous::Cache<String>>(cache: &C, key: String) -> Vec<u8> {
            cache
                .get_or_try_insert_with_buf(
                    &key,
                    |alloc| async move { alloc.from_slice(b"mirror-api") },
                    |data| async move { Ok::<_, io::Error>(data.to_vec()) },
                    |len| async move { Ok(vec![0u8; len]) },
                )
                .await
                .unwrap()
        }

        let h = Arc::new(HashCache::<String>::new(Policy::Sieve(Limits::entries(4))));
        assert_eq!(load_sync(&h, "k1".into()), b"mirror-api");
        assert_eq!(block_on(load_async(&h, "k1".into())), b"mirror-api");
        assert_eq!(load_sync(&h.blocking(), "k2".into()), b"mirror-api");
        assert_eq!(
            block_on(load_async(&h.asynchronous(), "k2".into())),
            b"mirror-api"
        );

        let mut buf = Vec::new();
        assert!(h.blocking().get_into("k1", &mut buf));
        assert_eq!(buf, b"mirror-api");
        assert!(block_on(h.asynchronous().get_into("k2", &mut buf)));
        assert_eq!(buf, b"mirror-api");

        let mut sub = [0u8; 6];
        assert_eq!(h.blocking().get_range_into("k1", 0, &mut sub), Ok(true));
        assert_eq!(&sub, b"mirror");
        assert_eq!(
            block_on(h.asynchronous().get_range_into("k1", 7, &mut sub[..3])),
            Ok(true)
        );
        assert_eq!(&sub[..3], b"api");

        assert!(
            h.blocking()
                .try_insert_with("k3", |alloc| alloc.from_slice(b"via-sync"))
                .unwrap()
        );
        assert!(
            block_on(
                h.asynchronous()
                    .try_insert_with("k4", |alloc| async move { alloc.from_slice(b"via-async") })
            )
            .unwrap()
        );
        assert_eq!(h.len(), 4);
        assert!(h.remove(&"k1".to_string()));
        assert_eq!(h.len(), 3);
        h.clear();
        assert!(h.is_empty());
        h.check_invariants();
    }

    #[test]
    fn convenience_methods_cover_sync_async_fetch_and_buffer_recovery() {
        let cache = Arc::new(HashCache::<&str>::new(Policy::NoEviction));

        // 1. `get_or_try_insert` (sync + async)
        let n = cache
            .blocking()
            .get_or_try_insert(
                &"try_ins",
                |alloc| alloc.from_slice(b"hello"),
                |data| {
                    assert!(data.is_pinned());
                    Ok::<_, io::Error>(data.len())
                },
            )
            .unwrap();
        assert_eq!(n, 5);
        let bytes = block_on(assert_send_future(cache.asynchronous().get_or_try_insert(
            &"try_ins",
            |_| async move { unreachable!("already sealed") },
            |data| async move {
                assert!(!data.is_pinned());
                Ok::<_, io::Error>(data.to_vec())
            },
        )))
        .unwrap();
        assert_eq!(bytes, b"hello");

        // 2. `get_or_insert` (infallible consumer, sync + async)
        let first = cache
            .blocking()
            .get_or_insert(&"ins", |alloc| alloc.from_slice(b"world"), |data| data[0])
            .unwrap();
        assert_eq!(first, b'w');
        let last = block_on(assert_send_future(cache.asynchronous().get_or_insert(
            &"ins",
            |_| async move { unreachable!("already sealed") },
            |data| async move { data[data.len() - 1] },
        )))
        .unwrap();
        assert_eq!(last, b'd');

        // 3. `get_or_fetch` / `get_or_try_fetch`: pinned handle can move to a
        // worker thread before dropping, sealing only when that worker drops!
        let fetched = block_on(assert_send_future(
            cache
                .asynchronous()
                .get_or_fetch(&"fetched", |alloc| async move {
                    alloc.from_slice(b"move-across-thread")
                }),
        ))
        .unwrap();
        assert!(fetched.is_pinned());
        // Not sealed yet while the pinned handle is still alive!
        assert!(!cache.contains_key(&"fetched"));
        let worker_bytes = thread::spawn(move || {
            let out = fetched.to_vec();
            assert!(fetched.into_buf().is_none());
            out
        })
        .join()
        .unwrap();
        assert_eq!(worker_bytes, b"move-across-thread");
        // Now sealed!
        assert!(cache.contains_key(&"fetched"));

        // 4. `get_or_try_fetch_with_buf` on sealed entry lets caller recover
        // and recycle the copy buffer via `into_buf()`.
        let mut pool_buf = Vec::with_capacity(256);
        pool_buf.resize(18, 0);
        let copied = cache
            .blocking()
            .get_or_try_fetch_with_buf(
                &"fetched",
                |_| unreachable!("already sealed"),
                |len| {
                    assert_eq!(len, 18);
                    Ok::<_, io::Error>(pool_buf)
                },
            )
            .unwrap();
        assert!(!copied.is_pinned());
        assert_eq!(&*copied, b"move-across-thread");
        let recovered = copied.into_buf().expect("copied slice returns buffer");
        assert!(recovered.capacity() >= 256);

        // 5. `get_or_try_fetch` sync + async mirror parity.
        let s1 = cache
            .blocking()
            .get_or_try_fetch(&"one-cb", |alloc| alloc.from_slice(b"abc"))
            .unwrap();
        assert_eq!(&*s1, b"abc");
        drop(s1);
        let s2 = block_on(assert_send_future(
            cache
                .asynchronous()
                .get_or_try_fetch(&"one-cb", |_| async move {
                    Err::<PinnedBuf, _>(io::Error::other("hit"))
                }),
        ))
        .unwrap();
        assert_eq!(&*s2, b"abc");
        cache.check_invariants();
    }

    #[test]
    fn single_flight_methods_borrow_the_key_and_clone_it_only_on_a_miss() {
        static CLONES: AtomicUsize = AtomicUsize::new(0);
        #[derive(PartialEq, Eq, Hash)]
        struct CountedKey(u32);
        impl Clone for CountedKey {
            fn clone(&self) -> Self {
                CLONES.fetch_add(1, Ordering::SeqCst);
                Self(self.0)
            }
        }

        // The provided async methods ask nothing of the key type: their
        // futures are `Send` without a `K: Send` or `K: Sync` bound.
        fn len_of_any_key<K, C: asynchronous::Cache<K>>(
            cache: &C,
            key: &K,
        ) -> impl Future<Output = io::Result<usize>> + Send {
            cache.get_or_insert(
                key,
                |alloc| async move { alloc.from_slice(b"abc") },
                |data| async move { data.len() },
            )
        }

        let cache = HashCache::<CountedKey>::new(Policy::Lru(Limits::entries(2)));
        let (sync, asynchronous) = (cache.blocking(), cache.asynchronous());
        let key = CountedKey(1);

        // A miss clones the key to store it.
        assert_eq!(block_on(len_of_any_key(&asynchronous, &key)).unwrap(), 3);
        let clones_on_miss = CLONES.load(Ordering::SeqCst);
        assert!(clones_on_miss > 0);

        // A hit through any of the six methods clones nothing, blocking...
        let cached = |_| -> io::Result<PinnedBuf> { unreachable!("cached") };
        let len = sync
            .get_or_try_insert_with_buf(
                &key,
                cached,
                |data| Ok(data.len()),
                |len| Ok(vec![0u8; len]),
            )
            .unwrap();
        assert_eq!(len, 3);
        let len = sync.get_or_try_insert(&key, cached, |data| Ok(data.len()));
        assert_eq!(len.unwrap(), 3);
        let len = sync.get_or_insert(&key, cached, |data| data.len());
        assert_eq!(len.unwrap(), 3);
        let data = sync.get_or_try_fetch_with_buf(&key, cached, |len| Ok(vec![0u8; len]));
        assert_eq!(&*data.unwrap(), b"abc");
        assert_eq!(&*sync.get_or_try_fetch(&key, cached).unwrap(), b"abc");
        assert_eq!(&*sync.get_or_fetch(&key, cached).unwrap(), b"abc");

        // ...or asynchronous.
        let cached = |_| async move { Err::<PinnedBuf, _>(io::Error::other("cached")) };
        block_on(async {
            let len = asynchronous
                .get_or_try_insert_with_buf(
                    &key,
                    cached,
                    |data| async move { Ok(data.len()) },
                    |len| async move { Ok(vec![0u8; len]) },
                )
                .await
                .unwrap();
            assert_eq!(len, 3);
            let len = asynchronous
                .get_or_try_insert(&key, cached, |data| async move { Ok(data.len()) })
                .await;
            assert_eq!(len.unwrap(), 3);
            assert_eq!(len_of_any_key(&asynchronous, &key).await.unwrap(), 3);
            let data = asynchronous
                .get_or_try_fetch_with_buf(&key, cached, |len| async move { Ok(vec![0u8; len]) })
                .await;
            assert_eq!(&*data.unwrap(), b"abc");
            let data = asynchronous.get_or_try_fetch(&key, cached).await;
            assert_eq!(&*data.unwrap(), b"abc");
            let data = asynchronous.get_or_fetch(&key, cached).await;
            assert_eq!(&*data.unwrap(), b"abc");
        });
        assert_eq!(CLONES.load(Ordering::SeqCst), clones_on_miss);
        cache.check_invariants();
    }

    #[test]
    fn inserts_borrow_the_key_and_store_a_copy_of_it() {
        // The inherent methods take any borrowed form of the key.
        let hash = HashCache::<String>::new(Policy::NoEviction);
        let owned = String::from("b");
        assert!(hash.insert("a", b"alpha").unwrap());
        assert!(hash.insert(&owned, b"beta").unwrap());
        let pinned = PinnedBuf::from_slice(b"gamma").unwrap();
        assert!(hash.insert_pinned("c", pinned).unwrap());
        assert_eq!(hash.slice_len("a"), Some(5));
        assert_eq!(hash.slice_len("b"), Some(4));
        assert_eq!(hash.slice_len("c"), Some(5));

        let tree = BTreeCache::<Vec<u8>>::new(Policy::Lru(Limits::entries(4)));
        assert!(tree.insert(b"a".as_slice(), b"alpha").unwrap());
        let pinned = PinnedBuf::from_slice(b"beta").unwrap();
        assert!(tree.insert_pinned(&b"b"[..], pinned).unwrap());
        assert_eq!(tree.slice_len(b"a".as_slice()), Some(5));
        assert_eq!(tree.slice_len(b"b".as_slice()), Some(4));
        tree.check_invariants();

        // The sibling traits take the key in the form that a bound names,
        // in the same code for both flavors.
        fn fill_sync<C: blocking::Cache<String>>(cache: &C, key: &String) -> io::Result<bool> {
            Ok(cache.insert(key, b"one")?
                && cache.insert_pinned(key, cache.alloc_buf(2)?)?
                && cache.try_insert_with(key, |alloc| alloc.from_slice(b"three"))?)
        }

        async fn fill_async<C: asynchronous::Cache<String>>(
            cache: &C,
            key: &String,
        ) -> io::Result<bool> {
            Ok(cache.insert(key, b"one")?
                && cache.insert_pinned(key, cache.alloc_buf(2)?)?
                && cache
                    .try_insert_with(key, |alloc| async move { alloc.from_slice(b"four") })
                    .await?)
        }

        assert!(fill_sync(&hash, &owned).unwrap());
        assert_eq!(hash.slice_len("b"), Some(5));
        let filled = block_on(assert_send_future(fill_async(&hash.asynchronous(), &owned)));
        assert!(filled.unwrap());
        assert_eq!(hash.slice_len("b"), Some(4));
        assert_eq!(hash.len(), 3);
        hash.check_invariants();

        // Every insert clones the key once and leaves the caller's key alone.
        static CLONES: AtomicUsize = AtomicUsize::new(0);
        #[derive(PartialEq, Eq, Hash)]
        struct CountedKey(u32);
        impl Clone for CountedKey {
            fn clone(&self) -> Self {
                CLONES.fetch_add(1, Ordering::SeqCst);
                Self(self.0)
            }
        }
        let counted = HashCache::<CountedKey>::new(Policy::NoEviction);
        let key = CountedKey(7);
        assert!(counted.insert(&key, b"x").unwrap());
        assert_eq!(CLONES.load(Ordering::SeqCst), 1);
        let pinned = PinnedBuf::from_slice(b"y").unwrap();
        assert!(counted.insert_pinned(&key, pinned).unwrap());
        assert_eq!(CLONES.load(Ordering::SeqCst), 2);
        let sync = counted.blocking();
        assert!(
            sync.try_insert_with(&key, |alloc| alloc.from_slice(b"z"))
                .unwrap()
        );
        assert_eq!(CLONES.load(Ordering::SeqCst), 3);
        assert_eq!(sync.get(&key).as_deref(), Some(b"z".as_slice()));
        assert_eq!(CLONES.load(Ordering::SeqCst), 3);
        counted.check_invariants();
    }

    #[test]
    fn cache_wide_and_keyed_operations_come_from_two_shared_supertraits() {
        // Cache-wide operations need no key type...
        fn usage<C: ConcurrentCache>(cache: &C) -> (usize, usize, bool) {
            (cache.len(), cache.logical_bytes(), cache.is_empty())
        }

        // ...and a bound on either sibling trait brings both supertraits.
        fn refill<C: blocking::Cache<u32>>(cache: &C, key: &u32) -> io::Result<usize> {
            cache.remove(key);
            cache.insert_pinned(key, cache.alloc_buf(4)?)?;
            Ok(cache.slice_len(key).unwrap_or(0) + cache.len())
        }

        async fn refill_async<C: asynchronous::Cache<u32>>(
            cache: &C,
            key: &u32,
        ) -> io::Result<usize> {
            cache.remove(key);
            cache.insert_pinned(key, cache.alloc_buf(4)?)?;
            Ok(cache.slice_len(key).unwrap_or(0) + cache.len())
        }

        // With both sibling traits in scope, an `Arc` resolves these calls to
        // the shared supertraits instead of finding them ambiguous.
        let cache = Arc::new(HashCache::<u32>::new(Policy::Sieve(Limits::entries(4))));
        assert!(cache.insert(&1, b"one").unwrap());
        assert!(cache.contains_key(&1));
        assert_eq!(cache.slice_len(&1), Some(3));
        assert_eq!(usage(&cache), (1, 3, false));
        assert_eq!(usage(&&*cache), (1, 3, false));
        assert_eq!(usage(&cache.blocking()), (1, 3, false));
        assert_eq!(usage(&cache.asynchronous()), (1, 3, false));

        assert_eq!(refill(&cache, &2).unwrap(), 4 + 2);
        let refilled = block_on(refill_async(&cache.asynchronous(), &3));
        assert_eq!(refilled.unwrap(), 4 + 3);
        assert!(cache.remove(&1));
        assert_eq!(usage(&cache), (2, 8, false));
        cache.clear();
        assert_eq!(usage(&cache), (0, 0, true));
        cache.check_invariants();

        let tree = BTreeCache::<u32>::new(Policy::NoEviction);
        assert_eq!(refill(&tree.blocking(), &7).unwrap(), 4 + 1);
        assert_eq!(usage(&tree), (1, 4, false));
        tree.check_invariants();
    }

    #[test]
    fn sibling_traits_take_any_borrowed_form_of_the_key() {
        // Generic code names the form of the key that it passes...
        fn load<C: blocking::Cache<str>>(cache: &C, name: &str) -> io::Result<Vec<u8>> {
            let data = cache.get_or_fetch(name, |alloc| alloc.from_slice(name.as_bytes()))?;
            Ok(data.to_vec())
        }

        async fn load_async<C: asynchronous::Cache<str>>(
            cache: &C,
            name: &str,
        ) -> io::Result<Vec<u8>> {
            let bytes = name.as_bytes().to_vec();
            let data = cache
                .get_or_fetch(name, |alloc| async move { alloc.from_slice(&bytes) })
                .await?;
            Ok(data.to_vec())
        }

        // ...and may name several of them: the argument picks the form, and
        // whatever takes no key is the same for every form.
        fn refill<C>(cache: &C, name: &str) -> io::Result<(Option<usize>, Option<usize>, usize)>
        where
            C: blocking::Cache<String> + blocking::Cache<str>,
        {
            let owned = name.to_owned();
            let buf: PinnedBuf<C::Backend> = cache.alloc_buf(2)?;
            cache.insert_pinned(name, buf)?;
            Ok((cache.slice_len(&owned), cache.slice_len(name), cache.len()))
        }

        let hash = Arc::new(HashCache::<String>::new(Policy::NoEviction));
        assert_eq!(load(&hash, "alpha").unwrap(), b"alpha");
        assert_eq!(load(&hash.blocking(), "beta").unwrap(), b"beta");
        let loaded = block_on(assert_send_future(load_async(
            &hash.asynchronous(),
            "gamma",
        )));
        assert_eq!(loaded.unwrap(), b"gamma");
        assert_eq!(refill(&hash, "beta").unwrap(), (Some(2), Some(2), 3));

        // A view or an `Arc` of a concrete cache takes every form as it is.
        let owned = String::from("alpha");
        let (sync, asynchronous) = (hash.blocking(), hash.asynchronous());
        assert_eq!(sync.get(&owned).as_deref(), Some(&b"alpha"[..]));
        assert_eq!(sync.get("alpha").as_deref(), Some(&b"alpha"[..]));
        let read = block_on(asynchronous.get(&owned));
        assert_eq!(read.as_deref(), Some(&b"alpha"[..]));
        let read = block_on(asynchronous.get("gamma"));
        assert_eq!(read.as_deref(), Some(&b"gamma"[..]));
        assert!(hash.contains_key(&owned) && hash.contains_key("gamma"));
        assert!(asynchronous.insert("delta", b"four").unwrap());
        let mut part = [0u8; 2];
        sync.get_range_into_or_insert("delta", 2, &mut part, |_| unreachable!("cached"))
            .unwrap();
        assert_eq!(&part, b"ur");
        assert!(sync.remove("delta"));
        assert_eq!(hash.len(), 3);
        hash.check_invariants();

        // The ordered cache asks `Ord` of a form, and no `Hash`.
        let tree = BTreeCache::<Vec<u8>>::new(Policy::Lru(Limits::entries(4)));
        let sync = tree.blocking();
        let len = sync.get_or_insert(
            &b"raw"[..],
            |alloc| alloc.from_slice(b"bytes"),
            |data| data.len(),
        );
        assert_eq!(len.unwrap(), 5);
        assert_eq!(sync.get(&b"raw".to_vec()).as_deref(), Some(&b"bytes"[..]));
        assert_eq!(sync.slice_len(&b"raw"[..]), Some(5));
        tree.check_invariants();

        // A form that is not the key type makes an owned key on a miss only.
        static OWNED: AtomicUsize = AtomicUsize::new(0);
        static CLONES: AtomicUsize = AtomicUsize::new(0);
        #[derive(PartialEq, Eq, Hash)]
        struct Id(u32);
        #[derive(PartialEq, Eq, Hash)]
        struct Key(Id);
        impl Clone for Key {
            fn clone(&self) -> Self {
                CLONES.fetch_add(1, Ordering::SeqCst);
                Self(Id(self.0.0))
            }
        }
        impl Borrow<Id> for Key {
            fn borrow(&self) -> &Id {
                &self.0
            }
        }
        impl ToOwned for Id {
            type Owned = Key;
            fn to_owned(&self) -> Key {
                OWNED.fetch_add(1, Ordering::SeqCst);
                Key(Id(self.0))
            }
        }
        let counts = || (OWNED.load(Ordering::SeqCst), CLONES.load(Ordering::SeqCst));

        let counted = HashCache::<Key>::new(Policy::NoEviction);
        let sync = counted.blocking();
        let id = Id(7);
        let len = sync.get_or_insert(&id, |alloc| alloc.from_slice(b"seven"), |data| data.len());
        assert_eq!(len.unwrap(), 5);
        let on_miss = counts();
        assert_eq!(on_miss.0, 1);

        let len = sync.get_or_insert(&id, |_| unreachable!("cached"), |data| data.len());
        assert_eq!(len.unwrap(), 5);
        assert_eq!(sync.get(&id).as_deref(), Some(&b"seven"[..]));
        sync.get_range_into_or_insert(&id, 3, &mut part, |_| unreachable!("cached"))
            .unwrap();
        assert_eq!(&part, b"en");
        assert!(sync.contains_key(&id));
        let read = block_on(counted.asynchronous().get(&id));
        assert_eq!(read.as_deref(), Some(&b"seven"[..]));
        assert_eq!(counts(), on_miss);

        // The key type itself is one of the forms.
        assert_eq!(sync.slice_len(&Key(Id(7))), Some(5));
        counted.check_invariants();
    }

    #[test]
    fn range_reads_copy_only_the_requested_pages_and_regenerate_on_reclaim() {
        let ps = <Madvise as crate::sys::sealed::Storage>::mapped_len_for(1).unwrap();
        let len = ps * 3 + 10;
        let payload: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let cache = HashCache::<&str, RandomState, Madvise>::new(Policy::NoEviction);
        let produced = AtomicUsize::new(0);
        let read = |offset: usize, dst: &mut [u8]| {
            cache
                .blocking()
                .get_range_into_or_insert(&"solid", offset, dst, |alloc| {
                    produced.fetch_add(1, Ordering::SeqCst);
                    alloc.from_slice(&payload)
                })
        };
        let mut buf = [0u8; 16];

        // A miss produces the whole slice once and caches it.
        read(ps + 5, &mut buf).unwrap();
        assert_eq!(buf, payload[ps + 5..ps + 21]);
        assert_eq!(produced.load(Ordering::SeqCst), 1);
        assert_eq!(cache.slice_len("solid"), Some(len));

        // Hits copy from discardable memory without producing, including
        // across a page boundary and an empty read at the very end.
        read(ps * 2 - 8, &mut buf).unwrap();
        assert_eq!(buf, payload[ps * 2 - 8..ps * 2 + 8]);
        read(len, &mut []).unwrap();
        assert_eq!(produced.load(Ordering::SeqCst), 1);

        // Only the pages of the range are verified: losing page 0 does not
        // affect a read of pages 1 and 2.
        assert!(cache.force_discard_page("solid", 0));
        read(ps * 2 - 8, &mut buf).unwrap();
        assert_eq!(buf, payload[ps * 2 - 8..ps * 2 + 8]);
        assert_eq!(produced.load(Ordering::SeqCst), 1);

        // A range that touches the reclaimed page regenerates the whole slice.
        read(ps - 8, &mut buf).unwrap();
        assert_eq!(buf, payload[ps - 8..ps + 8]);
        assert_eq!(produced.load(Ordering::SeqCst), 2);
        assert_eq!(
            cache.blocking().get(&"solid").as_deref(),
            Some(payload.as_slice())
        );
        cache.check_invariants();
    }

    #[test]
    fn range_reads_report_out_of_bounds_and_producer_errors() {
        let cache = HashCache::<&str>::new(Policy::NoEviction);
        let sync = cache.blocking();
        let mut buf = [0u8; 4];

        // A failed `produce` caches nothing, so the next caller produces.
        assert_eq!(
            sync.get_range_into_or_try_insert(&"k", 0, &mut buf, |_| Err("corrupt")),
            Err(RangeError::Callback("corrupt"))
        );
        assert!(!cache.contains_key(&"k"));

        // The range is checked against the slice that `produce` returns, and
        // that slice is cached even if the range does not fit.
        let out_of_bounds = OutOfBounds {
            offset: 8,
            len: 4,
            slice_len: 10,
        };
        let err = sync
            .get_range_into_or_try_insert(&"k", 8, &mut buf, |alloc| {
                alloc.from_slice(b"0123456789")
            })
            .unwrap_err();
        assert!(matches!(err, RangeError::OutOfBounds(oob) if oob == out_of_bounds));
        assert_eq!(cache.slice_len(&"k"), Some(10));

        // The same range fails on a hit without calling `produce`, as does an
        // offset whose end overflows. A range that fits still hits.
        let cached = |_| -> io::Result<PinnedBuf> { unreachable!("cached") };
        let err = sync
            .get_range_into_or_try_insert(&"k", 8, &mut buf, cached)
            .unwrap_err();
        assert!(matches!(err, RangeError::OutOfBounds(oob) if oob == out_of_bounds));
        assert!(matches!(
            sync.get_range_into_or_try_insert(&"k", usize::MAX, &mut buf, cached),
            Err(RangeError::OutOfBounds(_))
        ));
        sync.get_range_into_or_try_insert(&"k", 6, &mut buf, cached)
            .unwrap();
        assert_eq!(&buf, b"6789");

        // The `io::Result` variant reports the range as `UnexpectedEof` and
        // passes producer errors through.
        let err = sync
            .get_range_into_or_insert(&"k", 8, &mut buf, cached)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert_eq!(
            err.get_ref().and_then(|e| e.downcast_ref::<OutOfBounds>()),
            Some(&out_of_bounds)
        );
        let err = sync
            .get_range_into_or_insert(&"other", 0, &mut buf, |_| {
                Err(io::Error::new(io::ErrorKind::NotFound, "no such disk"))
            })
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(!cache.contains_key(&"other"));

        // `RangeError` displays its inner error and does not repeat it as
        // its source.
        let range_err = RangeError::<io::Error>::from(out_of_bounds);
        assert_eq!(range_err.to_string(), out_of_bounds.to_string());
        assert!(std::error::Error::source(&range_err).is_none());
        assert!(range_err.into_callback().is_none());
        let callback_err = RangeError::Callback(io::Error::other("no such disk"));
        assert_eq!(callback_err.to_string(), "no such disk");
        assert!(std::error::Error::source(&callback_err).is_none());
        assert!(callback_err.into_callback().is_some());
        cache.check_invariants();
    }

    #[test]
    fn range_reads_share_one_production_with_other_waiters() {
        let cache = HashCache::<&str>::new(Policy::NoEviction);
        let payload: Vec<u8> = (0..8192usize).map(|i| (i % 251) as u8).collect();
        let produced = AtomicUsize::new(0);
        let started = Barrier::new(2);
        let release = Barrier::new(2);
        {
            let (cache, payload, produced) = (&cache, &payload, &produced);
            let (started, release) = (&started, &release);
            thread::scope(|s| {
                // A range read misses and unpacks the whole "archive".
                s.spawn(move || {
                    let mut head = [0u8; 4];
                    cache
                        .blocking()
                        .get_range_into_or_insert(&"solid", 0, &mut head, |alloc| {
                            produced.fetch_add(1, Ordering::SeqCst);
                            started.wait();
                            release.wait();
                            alloc.from_slice(payload)
                        })
                        .unwrap();
                    assert_eq!(head, payload[..4]);
                });
                started.wait();

                // A blocking range read, an async range read, and a
                // callback-based read all wait for that one production.
                let sync_reader = s.spawn(move || {
                    let mut dst = [0u8; 16];
                    cache
                        .blocking()
                        .get_range_into_or_insert(&"solid", 2000, &mut dst, |_| {
                            unreachable!("single flight")
                        })
                        .unwrap();
                    dst
                });
                let async_reader = s.spawn(move || {
                    let mut dst = [0u8; 16];
                    block_on(assert_send_future(
                        cache.asynchronous().get_range_into_or_insert(
                            &"solid",
                            4000,
                            &mut dst,
                            |_| async move { unreachable!("single flight") },
                        ),
                    ))
                    .unwrap();
                    dst
                });
                let whole_reader = s.spawn(move || {
                    cache
                        .blocking()
                        .get_or_insert(
                            &"solid",
                            |_| unreachable!("single flight"),
                            |data| {
                                assert!(data.is_pinned());
                                data.len()
                            },
                        )
                        .unwrap()
                });
                while cache.active_holders("solid") < 4 {
                    thread::yield_now();
                }
                release.wait();
                assert_eq!(sync_reader.join().unwrap(), payload[2000..2016]);
                assert_eq!(async_reader.join().unwrap(), payload[4000..4016]);
                assert_eq!(whole_reader.join().unwrap(), payload.len());
            });
        }
        assert_eq!(produced.load(Ordering::SeqCst), 1);
        assert!(cache.contains_key("solid"));

        // Dropping an async range read in mid-production leaves nothing
        // behind, so the next caller produces the key itself.
        let gate = Gate::new();
        let ac = cache.asynchronous();
        let mut dst = [0u8; 4];
        let mut cancelled = Box::pin(ac.get_range_into_or_insert(&"cancel", 0, &mut dst, {
            let opened = gate.wait();
            move |alloc| async move {
                opened.await;
                alloc.from_slice(b"never")
            }
        }));
        let flag = Arc::new(FlagWaker(AtomicBool::new(false)));
        let waker = Waker::from(Arc::clone(&flag));
        assert!(
            cancelled
                .as_mut()
                .poll(&mut Context::from_waker(&waker))
                .is_pending()
        );
        assert_eq!(cache.active_holders("cancel"), 1);
        drop(cancelled);
        assert_eq!(cache.active_holders("cancel"), 0);
        block_on(
            ac.get_range_into_or_insert(&"cancel", 1, &mut dst, |alloc| async move {
                alloc.from_slice(b"again")
            }),
        )
        .unwrap();
        assert_eq!(&dst, b"gain");
        cache.check_invariants();
    }

    #[test]
    fn range_reads_mirror_across_sibling_traits_and_wrappers() {
        // The same code for `blocking::Cache` and `asynchronous::Cache`, as
        // bisync2 / maybe-async generate it.
        fn read_sync<C: blocking::Cache<String>>(cache: &C, offset: usize) -> io::Result<[u8; 4]> {
            let mut dst = [0u8; 4];
            cache.get_range_into_or_insert(&String::from("k"), offset, &mut dst, |alloc| {
                alloc.from_slice(b"0123456789")
            })?;
            Ok(dst)
        }

        async fn read_async<C: asynchronous::Cache<String>>(
            cache: &C,
            offset: usize,
        ) -> io::Result<[u8; 4]> {
            let mut dst = [0u8; 4];
            cache
                .get_range_into_or_insert(
                    &String::from("k"),
                    offset,
                    &mut dst,
                    |alloc| async move { alloc.from_slice(b"0123456789") },
                )
                .await?;
            Ok(dst)
        }

        // The `io::Result` variant asks no more of the key than the trait
        // does: its future is `Send` without a `K: Sync` bound.
        fn read_any_key<K, C: asynchronous::Cache<K>>(
            cache: &C,
            key: &K,
            dst: &mut [u8],
        ) -> impl Future<Output = io::Result<()>> + Send {
            cache.get_range_into_or_insert(key, 8, dst, |alloc| async move {
                alloc.from_slice(b"0123456789")
            })
        }

        let hash = Arc::new(HashCache::<String>::new(Policy::Sieve(Limits::entries(4))));
        let mut tail = [0u8; 2];
        block_on(read_any_key(&hash, &String::from("k"), &mut tail)).unwrap();
        assert_eq!(&tail, b"89");
        assert_eq!(&read_sync(&hash, 0).unwrap(), b"0123");
        assert_eq!(&read_sync(&hash.blocking(), 3).unwrap(), b"3456");
        assert_eq!(&read_sync(&&*hash, 6).unwrap(), b"6789");
        assert_eq!(&block_on(read_async(&hash, 1)).unwrap(), b"1234");
        assert_eq!(
            &block_on(read_async(&hash.asynchronous(), 2)).unwrap(),
            b"2345"
        );
        assert_eq!(&block_on(read_async(&&*hash, 5)).unwrap(), b"5678");
        assert_eq!(
            read_sync(&hash, 7).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert_eq!(
            block_on(read_async(&hash, 7)).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        hash.check_invariants();

        let tree = BTreeCache::<String>::new(Policy::Lru(Limits::entries(4)));
        assert_eq!(&read_sync(&tree, 4).unwrap(), b"4567");
        assert_eq!(&block_on(read_async(&tree, 6)).unwrap(), b"6789");
        tree.check_invariants();
    }

    #[test]
    fn range_reads_count_as_hits_borrow_keys_and_deliver_oversized_entries() {
        // A range hit refreshes the entry for the eviction policy: without it,
        // key 1 would be the least recently used one and get evicted.
        let lru = HashCache::<u32>::new(Policy::Lru(Limits::entries(2)));
        let mut byte = [0u8; 1];
        for key in [1u32, 2] {
            lru.blocking()
                .get_range_into_or_insert(&key, 0, &mut byte, |alloc| {
                    alloc.from_slice(&[key as u8])
                })
                .unwrap();
        }
        lru.blocking()
            .get_range_into_or_insert(&1, 0, &mut byte, |_| unreachable!("cached"))
            .unwrap();
        assert_eq!(byte, [1]);
        lru.blocking()
            .get_range_into_or_insert(&3, 0, &mut byte, |alloc| alloc.from_slice(&[3]))
            .unwrap();
        assert!(lru.contains_key(&1));
        assert!(!lru.contains_key(&2));
        assert!(lru.contains_key(&3));
        lru.check_invariants();

        // The key is borrowed: a miss clones it to store it, a hit does not.
        static CLONES: AtomicUsize = AtomicUsize::new(0);
        #[derive(PartialEq, Eq, Hash)]
        struct CountedKey(u32);
        impl Clone for CountedKey {
            fn clone(&self) -> Self {
                CLONES.fetch_add(1, Ordering::SeqCst);
                Self(self.0)
            }
        }
        let counted = HashCache::<CountedKey>::new(Policy::Lru(Limits::entries(2)));
        let key = CountedKey(1);
        counted
            .blocking()
            .get_range_into_or_insert(&key, 0, &mut byte, |alloc| alloc.from_slice(&[5]))
            .unwrap();
        let clones_on_miss = CLONES.load(Ordering::SeqCst);
        assert!(clones_on_miss > 0);
        counted
            .blocking()
            .get_range_into_or_insert(&key, 0, &mut byte, |_| unreachable!("cached"))
            .unwrap();
        assert_eq!(byte, [5]);
        assert_eq!(CLONES.load(Ordering::SeqCst), clones_on_miss);
        counted.check_invariants();

        // An entry too large for the policy is still delivered, just not kept.
        let ps = <crate::DefaultBackend as crate::sys::sealed::Storage>::mapped_len_for(1).unwrap();
        let small = BTreeCache::<u32>::new(Policy::Lru(Limits::bytes(ps)));
        let oversized = vec![9u8; ps + 1];
        let mut tail = [0u8; 2];
        small
            .blocking()
            .get_range_into_or_insert(&7, ps - 1, &mut tail, |alloc| alloc.from_slice(&oversized))
            .unwrap();
        assert_eq!(tail, [9, 9]);
        assert!(!small.contains_key(&7));
        small.check_invariants();
    }

    #[test]
    fn callback_errors_are_transparent_in_error_chains() {
        // An error with a cause of its own, to tell the callback's error
        // from that error's source.
        #[derive(Debug)]
        struct Unpack(io::Error);
        impl std::fmt::Display for Unpack {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("cannot unpack")
            }
        }
        impl std::error::Error for Unpack {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        fn unpack() -> Unpack {
            Unpack(io::Error::other("bad CRC"))
        }
        // The messages that an error reporter prints for `err`.
        fn chain(err: &dyn std::error::Error) -> Vec<String> {
            let mut messages = vec![err.to_string()];
            let mut source = err.source();
            while let Some(err) = source {
                messages.push(err.to_string());
                source = err.source();
            }
            messages
        }

        // `Callback` stands for the callback's error: it adds no message of
        // its own and does not list that error a second time as its source.
        let expected = ["cannot unpack", "bad CRC"];
        assert_eq!(chain(&unpack()), expected);
        assert_eq!(chain(&AccessError::Callback(unpack())), expected);
        assert_eq!(chain(&RangeError::Callback(unpack())), expected);

        let too_small = AccessError::<Unpack>::BufferTooSmall {
            needed: 8,
            actual: 4,
        };
        assert_eq!(
            chain(&too_small),
            ["copy buffer too small: needed 8 bytes, got 4"]
        );
    }
}
