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
//! [`async_generic`].
//!
//! Each `#[async_generic(async_signature(...))]` function generates both a
//! synchronous `fn foo(cache: impl SyncCache<String> + Copy, ...)` and an
//! asynchronous `async fn foo_async(cache: impl AsyncCache<String> + Copy, ...)`
//! in the same module, sharing key formatting, payload transforms, buffer
//! reuse, and error handling while branching on `if _async` only at the cache
//! call boundary.
//!
//! Both generated APIs share a single [`mad_cache::concurrent::HashCache`]
//! instance, exercising `get_or_try_insert_with_buf` (with a reusable scratch
//! buffer), `get_or_try_insert`, `get_or_fetch`, `get`, nested cache lookups,
//! and self-recursion (stack recursion in sync, `Box::pin` only in async).
//!
//! Run with:
//! ```sh
//! cargo run --example async_generic
//! ```

#![forbid(unsafe_code)]

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Wake, Waker};

use async_generic::async_generic;
use mad_cache::concurrent::{AccessError, Allocator, AsyncCache, HashCache, PinnedBuf, SyncCache};
use mad_cache::{Backend, Limits, Policy};

const PAYLOAD_LEN: usize = 4096;

fn build_raw<B: Backend>(alloc: Allocator<B>, id: u8) -> io::Result<PinnedBuf<B>> {
    let mut buf = alloc.alloc(PAYLOAD_LEN)?;
    for (i, byte) in buf.iter_mut().enumerate() {
        *byte = id.wrapping_mul(17).wrapping_add((i % 251) as u8);
    }
    Ok(buf)
}

fn decode_payload<B: Backend>(alloc: Allocator<B>, raw: &[u8]) -> io::Result<PinnedBuf<B>> {
    let mut buf = alloc.alloc(raw.len())?;
    for (dst, &src) in buf.iter_mut().zip(raw.iter()) {
        *dst = src ^ 0x5A;
    }
    Ok(buf)
}

fn checksum(bytes: &[u8]) -> usize {
    bytes.iter().map(|&b| usize::from(b)).sum()
}

fn prepare_scratch(scratch: &mut Vec<u8>, needed: usize) -> &mut [u8] {
    if scratch.len() < needed {
        scratch.resize(needed, 0);
    }
    &mut scratch[..needed]
}

fn extend_chain<B: Backend>(
    alloc: Allocator<B>,
    prev: &[u8],
    depth: u8,
) -> io::Result<PinnedBuf<B>> {
    let mut buf = alloc.alloc(prev.len() + 1)?;
    buf[..prev.len()].copy_from_slice(prev);
    buf[prev.len()] = depth;
    Ok(buf)
}

#[async_generic(async_signature(cache: impl AsyncCache<String> + Copy, id: u8))]
fn load_raw(cache: impl SyncCache<String> + Copy, id: u8) -> io::Result<Vec<u8>> {
    let key = format!("raw:{id}");
    let slice = if _async {
        cache
            .get_or_fetch(&key, |alloc| async move { build_raw(alloc, id) })
            .await?
    } else {
        cache.get_or_fetch(&key, |alloc| build_raw(alloc, id))?
    };
    Ok(slice.to_vec())
}

#[async_generic(async_signature(
    cache: impl AsyncCache<String> + Copy,
    id: u8,
    scratch: &mut Vec<u8>
))]
fn load_decoded(
    cache: impl SyncCache<String> + Copy,
    id: u8,
    scratch: &mut Vec<u8>,
) -> io::Result<(usize, bool)> {
    let key = format!("decoded:{id}");
    let result = if _async {
        cache
            .get_or_try_insert_with_buf(
                &key,
                |alloc| async move {
                    let raw = load_raw_async(cache, id).await?;
                    decode_payload(alloc, &raw)
                },
                |slice| async move { Ok::<_, io::Error>((checksum(&slice), slice.is_pinned())) },
                |needed| async move { Ok(prepare_scratch(scratch, needed)) },
            )
            .await
    } else {
        cache.get_or_try_insert_with_buf(
            &key,
            |alloc| {
                let raw = load_raw(cache, id)?;
                decode_payload(alloc, &raw)
            },
            |slice| Ok::<_, io::Error>((checksum(&slice), slice.is_pinned())),
            |needed| Ok(prepare_scratch(scratch, needed)),
        )
    };
    match result {
        Ok(val) => Ok(val),
        Err(AccessError::Callback(err)) => Err(err),
        Err(AccessError::BufferTooSmall { .. }) => {
            unreachable!("scratch was resized to at least `needed`")
        }
    }
}

#[async_generic(async_signature(cache: impl AsyncCache<String> + Copy, depth: u8))]
fn load_chain(cache: impl SyncCache<String> + Copy, depth: u8) -> io::Result<Vec<u8>> {
    let key = format!("chain:{depth}");
    if _async {
        cache
            .get_or_try_insert(
                &key,
                |alloc| async move {
                    if depth == 0 {
                        return alloc.from_slice(&[0]);
                    }
                    let prev = recurse_chain_async(cache, depth - 1).await?;
                    extend_chain(alloc, &prev, depth)
                },
                |slice| async move { Ok::<_, io::Error>(slice.to_vec()) },
            )
            .await
    } else {
        cache.get_or_try_insert(
            &key,
            |alloc| {
                if depth == 0 {
                    return alloc.from_slice(&[0]);
                }
                let prev = load_chain(cache, depth - 1)?;
                extend_chain(alloc, &prev, depth)
            },
            |slice| Ok::<_, io::Error>(slice.to_vec()),
        )
    }
}

fn recurse_chain_async<'a, C: AsyncCache<String> + Copy + 'a>(
    cache: C,
    depth: u8,
) -> Pin<Box<dyn Future<Output = io::Result<Vec<u8>>> + Send + 'a>> {
    Box::pin(load_chain_async(cache, depth))
}

#[async_generic(async_signature(cache: impl AsyncCache<String> + Copy, depth: u8))]
fn peek_chain(cache: impl SyncCache<String> + Copy, depth: u8) -> Option<Vec<u8>> {
    let key = format!("chain:{depth}");
    if _async {
        cache.get(&key).await
    } else {
        cache.get(&key)
    }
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
    let mut scratch = Vec::new();

    // 1. Sync populates key 1 (pinned miss); async reads the same sealed entry.
    let (sync_sum_1, sync_pinned_1) = load_decoded(cache.blocking(), 1, &mut scratch).unwrap();
    let (async_sum_1, async_pinned_1) =
        block_on(load_decoded_async(cache.asynchronous(), 1, &mut scratch)).unwrap();
    assert!(sync_pinned_1);
    assert!(!async_pinned_1);
    assert_eq!(sync_sum_1, async_sum_1);

    // 2. Async populates key 2 (pinned miss); sync reads the same sealed entry
    //    reusing `scratch` with zero additional buffer allocation.
    let scratch_cap = scratch.capacity();
    let (async_sum_2, async_pinned_2) =
        block_on(load_decoded_async(cache.asynchronous(), 2, &mut scratch)).unwrap();
    let (sync_sum_2, sync_pinned_2) = load_decoded(cache.blocking(), 2, &mut scratch).unwrap();
    assert!(async_pinned_2);
    assert!(!sync_pinned_2);
    assert_eq!(async_sum_2, sync_sum_2);
    assert_eq!(scratch.capacity(), scratch_cap);

    // 3. Self-recursive chain: sync builds depths 0..=3 (zero `Box`), then
    //    async builds depth 4 reusing cached depth 3, and both see the same
    //    bytes via `get`.
    let chain_3 = load_chain(cache.blocking(), 3).unwrap();
    let chain_4 = block_on(load_chain_async(cache.asynchronous(), 4)).unwrap();
    assert_eq!(chain_3, vec![0, 1, 2, 3]);
    assert_eq!(chain_4, vec![0, 1, 2, 3, 4]);
    assert_eq!(
        peek_chain(cache.blocking(), 4).as_deref(),
        Some(chain_4.as_slice())
    );
    assert_eq!(
        block_on(peek_chain_async(cache.asynchronous(), 3)).as_deref(),
        Some(chain_3.as_slice())
    );

    println!(
        "async-generic OK: entries={}, decoded_sums=({}, {}), chain_4={:?}",
        cache.len(),
        sync_sum_1,
        async_sum_2,
        chain_4
    );
}
