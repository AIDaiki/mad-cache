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

//! Demonstrates writing shared sync/async code against `mad-cache` using
//! [`maybe_async_cfg2`].
//!
//! A single [`maybe_async_cfg2::content!`] block generates both
//! `CachedStoreSync` (bound by [`mad_cache::concurrent::SyncCache`]) and
//! `CachedStoreAsync` (bound by [`mad_cache::concurrent::AsyncCache`]) in the
//! same module with no Cargo feature flags required.
//!
//! Both generated types share a single [`mad_cache::concurrent::HashCache`]
//! instance, exercising `get_or_try_insert_with_buf` (with a reusable scratch
//! buffer), `get_or_try_insert`, `get_or_fetch`, `get`, nested cache lookups,
//! and self-recursion (stack recursion in sync, `Box::pin` only in async).
//!
//! Run with:
//! ```sh
//! cargo run --example maybe_async_cfg2
//! ```

#![forbid(unsafe_code)]

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Wake, Waker};

use mad_cache::concurrent::{AccessError, AsyncCache, HashCache, SyncCache};
use mad_cache::{Limits, Policy};

const PAYLOAD_LEN: usize = 4096;

maybe_async_cfg2::content! {
#![maybe_async_cfg2::default(
    idents(
        Cache(sync = "SyncCache", async = "AsyncCache"),
        CachedStore,
        load_raw(fn),
        load_chain_impl(fn),
        recurse_chain(fn),
    ),
)]

#[maybe_async_cfg2::maybe(
    sync(key = "sync"),
    async(key = "async"),
)]
struct CachedStore<C> {
    cache: C,
}

#[maybe_async_cfg2::maybe(
    sync(key = "sync"),
    async(key = "async"),
)]
impl<C: Cache<String> + Copy> CachedStore<C> {
    fn new(cache: C) -> Self {
        Self { cache }
    }

    async fn load_decoded(&self, id: u8, scratch: &mut Vec<u8>) -> io::Result<(usize, bool)> {
        let cache = self.cache;
        match cache
            .get_or_try_insert_with_buf(
                &format!("decoded:{id}"),
                |alloc| async move {
                    let raw = load_raw(cache, id).await?;
                    let mut buf = alloc.alloc(raw.len())?;
                    for (dst, &src) in buf.iter_mut().zip(raw.iter()) {
                        *dst = src ^ 0x5A;
                    }
                    Ok::<_, io::Error>(buf)
                },
                |slice| async move {
                    let sum = slice.iter().map(|&b| usize::from(b)).sum::<usize>();
                    Ok((sum, slice.is_pinned()))
                },
                |needed| async move {
                    if scratch.len() < needed {
                        scratch.resize(needed, 0);
                    }
                    Ok(&mut scratch[..needed])
                },
            )
            .await
        {
            Ok(res) => Ok(res),
            Err(AccessError::Callback(err)) => Err(err),
            Err(AccessError::BufferTooSmall { .. }) => {
                unreachable!("scratch was resized to at least `needed`")
            }
        }
    }

    async fn load_chain(&self, depth: u8) -> io::Result<Vec<u8>> {
        load_chain_impl(self.cache, depth).await
    }

    async fn peek_chain(&self, depth: u8) -> Option<Vec<u8>> {
        self.cache.get(&format!("chain:{depth}")).await
    }
}

#[maybe_async_cfg2::maybe(
    sync(key = "sync"),
    async(key = "async"),
)]
async fn load_raw<C: Cache<String> + Copy>(cache: C, id: u8) -> io::Result<Vec<u8>> {
    let slice = cache
        .get_or_fetch(&format!("raw:{id}"), |alloc| async move {
            let mut buf = alloc.alloc(PAYLOAD_LEN)?;
            for (i, byte) in buf.iter_mut().enumerate() {
                *byte = id.wrapping_mul(17).wrapping_add((i % 251) as u8);
            }
            Ok(buf)
        })
        .await?;
    Ok(slice.to_vec())
}

#[maybe_async_cfg2::maybe(
    sync(key = "sync"),
    async(key = "async"),
)]
async fn load_chain_impl<C: Cache<String> + Copy>(cache: C, depth: u8) -> io::Result<Vec<u8>> {
    cache
        .get_or_try_insert(
            &format!("chain:{depth}"),
            |alloc| async move {
                if depth == 0 {
                    return alloc.from_slice(&[0]);
                }
                let prev = recurse_chain(cache, depth - 1).await?;
                let mut buf = alloc.alloc(prev.len() + 1)?;
                buf[..prev.len()].copy_from_slice(&prev);
                buf[prev.len()] = depth;
                Ok(buf)
            },
            |slice| async move { Ok::<_, io::Error>(slice.to_vec()) },
        )
        .await
}
}

fn recurse_chain_sync<C: SyncCache<String> + Copy>(cache: C, depth: u8) -> io::Result<Vec<u8>> {
    load_chain_impl_sync(cache, depth)
}

fn recurse_chain_async<'a, C: AsyncCache<String> + Copy + 'a>(
    cache: C,
    depth: u8,
) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send + 'a>> {
    Box::pin(load_chain_impl_async(cache, depth))
}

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

fn main() {
    let cache = HashCache::<String>::new(Policy::Sieve(Limits::entries(64)));
    let sync_store = CachedStoreSync::new(cache.blocking());
    let async_store = CachedStoreAsync::new(cache.asynchronous());
    let mut scratch = Vec::new();

    // 1. Sync populates key 1 (pinned miss); async reads the same sealed entry.
    let (sync_sum_1, sync_pinned_1) = sync_store.load_decoded(1, &mut scratch).unwrap();
    let (async_sum_1, async_pinned_1) =
        block_on(async_store.load_decoded(1, &mut scratch)).unwrap();
    assert!(sync_pinned_1);
    assert!(!async_pinned_1);
    assert_eq!(sync_sum_1, async_sum_1);

    // 2. Async populates key 2 (pinned miss); sync reads the same sealed entry
    //    reusing `scratch` with zero additional buffer allocation.
    let scratch_cap = scratch.capacity();
    let (async_sum_2, async_pinned_2) =
        block_on(async_store.load_decoded(2, &mut scratch)).unwrap();
    let (sync_sum_2, sync_pinned_2) = sync_store.load_decoded(2, &mut scratch).unwrap();
    assert!(async_pinned_2);
    assert!(!sync_pinned_2);
    assert_eq!(async_sum_2, sync_sum_2);
    assert_eq!(scratch.capacity(), scratch_cap);

    // 3. Self-recursive chain: sync builds depths 0..=3 (zero `Box`), then
    //    async builds depth 4 reusing cached depth 3, and both see the same
    //    bytes via `get`.
    let chain_3 = sync_store.load_chain(3).unwrap();
    let chain_4 = block_on(async_store.load_chain(4)).unwrap();
    assert_eq!(chain_3, vec![0, 1, 2, 3]);
    assert_eq!(chain_4, vec![0, 1, 2, 3, 4]);
    assert_eq!(
        sync_store.peek_chain(4).as_deref(),
        Some(chain_4.as_slice())
    );
    assert_eq!(
        block_on(async_store.peek_chain(3)).as_deref(),
        Some(chain_3.as_slice())
    );

    println!(
        "maybe-async-cfg2 OK: entries={}, decoded_sums=({}, {}), chain_4={:?}",
        cache.len(),
        sync_sum_1,
        async_sum_2,
        chain_4
    );
}
