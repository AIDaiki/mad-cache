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
//! [`bisync2`].
//!
//! One source file (`examples/bisync2/shared.rs`) is compiled twice:
//! * under `mod asynchronous` with `bisync2::asynchronous::*` and
//!   [`mad_cache::concurrent::asynchronous::Cache`], and
//! * under `mod blocking` with `bisync2::synchronous::*` and
//!   [`mad_cache::concurrent::blocking::Cache`].
//!
//! Both generated APIs share a single [`mad_cache::concurrent::HashCache`]
//! instance, exercising the 3-callback API (`get_or_try_insert_with_buf` with
//! a reusable scratch buffer), convenience methods (`get_or_try_insert`,
//! `get_or_fetch`, `get`), nested cache lookups, and true self-recursion
//! (zero `Box` in sync; `Box::pin` only in async).
//!
//! Run with:
//! ```sh
//! cargo run --example bisync2
//! ```

#![forbid(unsafe_code)]
// `bisync2` intentionally loads `shared.rs` twice (once async, once blocking).
#![allow(clippy::duplicate_mod)]

use std::future::Future;
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Wake, Waker};

use mad_cache::concurrent::HashCache;
use mad_cache::{Limits, Policy};

#[path = "."]
mod asynchronous {
    use bisync2::asynchronous::*;
    use mad_cache::concurrent::asynchronous::Cache;

    mod shared;
    pub use shared::*;
}

#[path = "."]
mod blocking {
    use bisync2::synchronous::*;
    use mad_cache::concurrent::blocking::Cache;

    mod shared;
    pub use shared::*;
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
    let (sync_sum_1, sync_pinned_1) =
        blocking::load_decoded(&cache.blocking(), 1, &mut scratch).unwrap();
    let (async_sum_1, async_pinned_1) = block_on(asynchronous::load_decoded(
        &cache.asynchronous(),
        1,
        &mut scratch,
    ))
    .unwrap();
    assert!(sync_pinned_1);
    assert!(!async_pinned_1);
    assert_eq!(sync_sum_1, async_sum_1);

    // 2. Async populates key 2 (pinned miss); sync reads the same sealed entry
    //    reusing `scratch` with zero additional buffer allocation.
    let scratch_cap = scratch.capacity();
    let (async_sum_2, async_pinned_2) = block_on(asynchronous::load_decoded(
        &cache.asynchronous(),
        2,
        &mut scratch,
    ))
    .unwrap();
    let (sync_sum_2, sync_pinned_2) =
        blocking::load_decoded(&cache.blocking(), 2, &mut scratch).unwrap();
    assert!(async_pinned_2);
    assert!(!sync_pinned_2);
    assert_eq!(async_sum_2, sync_sum_2);
    assert_eq!(scratch.capacity(), scratch_cap);

    // 3. Self-recursive chain: sync builds depths 0..=3 (zero `Box`), then
    //    async builds depth 4 reusing cached depth 3, and both see the same
    //    bytes via `get`.
    let chain_3 = blocking::load_chain(cache.blocking(), 3).unwrap();
    let chain_4 = block_on(asynchronous::load_chain(cache.asynchronous(), 4)).unwrap();
    assert_eq!(chain_3, vec![0, 1, 2, 3]);
    assert_eq!(chain_4, vec![0, 1, 2, 3, 4]);
    assert_eq!(
        blocking::peek_chain(&cache.blocking(), 4).as_deref(),
        Some(chain_4.as_slice())
    );
    assert_eq!(
        block_on(asynchronous::peek_chain(&cache.asynchronous(), 3)).as_deref(),
        Some(chain_3.as_slice())
    );

    println!(
        "bisync2 OK: entries={}, decoded_sums=({}, {}), chain_4={:?}",
        cache.len(),
        sync_sum_1,
        async_sum_2,
        chain_4
    );
}
