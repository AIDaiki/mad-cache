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
//! [`maybe_async`].
//!
//! In a downstream crate that toggles its entire API via a Cargo feature
//! (`is_sync = ["maybe-async/is_sync"]`), `#[maybe_async::maybe_async(AFIT)]`
//! expands to async code when `is_sync` is off and invokes `maybe-async`'s
//! sync transform when `is_sync` is on, pairing with
//! `#[cfg(feature = "is_sync")] use mad_cache::concurrent::blocking::Cache;`
//! and
//! `#[cfg(not(feature = "is_sync"))] use mad_cache::concurrent::asynchronous::Cache;`.
//!
//! Because `mad-cache` is a library crate and must not expose a global
//! non-additive `is_sync` feature, this example loads
//! `examples/maybe_async/shared.rs` under both `mod asynchronous` (using
//! `maybe_async::maybe_async`) and `mod blocking` (aliasing
//! `maybe_async::must_be_sync as maybe_async`, which runs the exact same
//! `convert_sync` transform). Both modes compile, pass clippy, and share a
//! single [`mad_cache::concurrent::HashCache`] instance in one build.
//!
//! Run with:
//! ```sh
//! cargo run --example maybe_async
//! ```

#![forbid(unsafe_code)]
// Intentionally loads `shared.rs` twice so both async and sync expansions of
// `maybe-async` are compiled and exercised in a single build.
#![allow(clippy::duplicate_mod)]

use std::future::Future;
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Wake, Waker};

use mad_cache::concurrent::HashCache;
use mad_cache::{Limits, Policy};

#[path = "."]
mod asynchronous {
    use mad_cache::concurrent::asynchronous::Cache;
    use maybe_async::maybe_async;

    mod shared;
    pub use shared::*;
}

#[path = "."]
mod blocking {
    use mad_cache::concurrent::blocking::Cache;
    use maybe_async::must_be_sync as maybe_async;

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
    use asynchronous::BlobStore as AsyncBlobStore;
    use blocking::BlobStore as SyncBlobStore;

    let cache = HashCache::<String>::new(Policy::Sieve(Limits::entries(64)));
    let sync_store = blocking::CachedStore::new(cache.blocking());
    let async_store = asynchronous::CachedStore::new(cache.asynchronous());
    let mut scratch = Vec::new();

    // 1. Sync populates key 1 via `#[maybe_async(AFIT)]` trait + 3-callback
    //    API; async reads the same sealed entry reusing `scratch`.
    let (sync_sum_1, sync_pinned_1) = sync_store.load_decoded(1, &mut scratch).unwrap();
    let (async_sum_1, async_pinned_1) =
        block_on(async_store.load_decoded(1, &mut scratch)).unwrap();
    assert!(sync_pinned_1);
    assert!(!async_pinned_1);
    assert_eq!(sync_sum_1, async_sum_1);

    // 2. Async populates key 2; sync reads the same sealed entry with zero
    //    additional buffer allocation.
    let scratch_cap = scratch.capacity();
    let (async_sum_2, async_pinned_2) =
        block_on(async_store.load_decoded(2, &mut scratch)).unwrap();
    let (sync_sum_2, sync_pinned_2) = sync_store.load_decoded(2, &mut scratch).unwrap();
    assert!(async_pinned_2);
    assert!(!sync_pinned_2);
    assert_eq!(async_sum_2, sync_sum_2);
    assert_eq!(scratch.capacity(), scratch_cap);

    // 3. Self-recursive chain: `maybe-async` automatically unwraps
    //    `Pin<Box<dyn Future>>` + `Box::pin(async move { ... })` to direct
    //    stack recursion in sync mode while keeping `Box::pin` in async mode.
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
        "maybe-async OK: entries={}, decoded_sums=({}, {}), chain_4={:?}",
        cache.len(),
        sync_sum_1,
        async_sum_2,
        chain_4
    );
}
