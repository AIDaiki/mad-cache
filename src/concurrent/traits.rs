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

//! Sibling synchronous and asynchronous cache traits ([`SyncCache`] /
//! [`blocking::Cache`] and [`AsyncCache`] / [`asynchronous::Cache`]) sharing
//! their operations that never wait via [`ConcurrentCache`] and
//! [`KeyedCache`].
//!
//! Designed for mirror compatibility with `bisync2`, `async-generic`,
//! `maybe-async`, and `maybe-async-cfg2`.

#![forbid(unsafe_code)]

use std::future::Future;
use std::io;
use std::ops::RangeBounds;
use std::sync::Arc;

use super::flight::{AccessError, Allocator, CachedSlice, PinnedBuf, RangeError};
use crate::{Backend, OutOfBounds, Policy};

/// Cache-wide operations shared by [`SyncCache`] and [`AsyncCache`]: the
/// ones that take no key and never wait.
///
/// Defining these operations on a shared supertrait keeps calls such as
/// `cache.len()` and `cache.clear()` unambiguous even when both [`SyncCache`]
/// and [`AsyncCache`] are in scope on an `Arc<C>`.
pub trait ConcurrentCache: Send + Sync {
    /// Platform discardable-memory storage backend.
    type Backend: Backend + 'static;

    /// Returns the active [`Policy`].
    fn policy(&self) -> Policy;

    /// Returns the number of sealed entries currently tracked in metadata.
    fn len(&self) -> usize;

    /// Returns `true` if no sealed entries are currently tracked in metadata.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the sum of logical byte lengths across tracked entries.
    fn logical_bytes(&self) -> usize;

    /// Returns the sum of OS-mapped discardable bytes across tracked entries.
    fn mapped_bytes(&self) -> usize;

    /// Removes all entries and detaches any in-flight productions.
    fn clear(&self);

    /// Allocates a temporarily non-discardable OS mapping of `len` zeroed
    /// bytes compatible with this cache's backend.
    fn alloc_buf(&self, len: usize) -> io::Result<PinnedBuf<Self::Backend>> {
        PinnedBuf::new(len)
    }
}

/// Operations on one key that never wait, shared by [`SyncCache`] and
/// [`AsyncCache`].
///
/// The methods borrow the key as `&Q`. A cache with keys of type `K`
/// implements this trait for `K` itself and for every borrowed form `Q` of
/// `K` that can make an owned key: `K: Borrow<Q>` and
/// `Q: ToOwned<Owned = K>`, with the `Hash + Eq` or `Ord` that the cache
/// asks of its keys. A cache with `String` keys is thus a
/// `KeyedCache<String>` and a `KeyedCache<str>`, and the argument of a call
/// tells which one is meant: `cache.remove(&name)` or
/// `cache.remove("name")`.
///
/// Like [`ConcurrentCache`], this shared supertrait keeps calls such as
/// `cache.remove(&k)` unambiguous even when both [`SyncCache`] and
/// [`AsyncCache`] are in scope on an `Arc<C>`.
pub trait KeyedCache<Q: ?Sized>: ConcurrentCache {
    /// Returns `true` if `key` currently has a sealed entry in metadata.
    fn contains_key(&self, key: &Q) -> bool;

    /// Returns the logical byte length of the sealed entry for `key`, if any.
    fn slice_len(&self, key: &Q) -> Option<usize>;

    /// Removes `key` from the cache (and detaches any in-flight production),
    /// returning `true` if a sealed entry was removed.
    fn remove(&self, key: &Q) -> bool;

    /// Copies `data` into discardable memory under `key`, replacing any
    /// existing entry. All allocation and copying occur outside cache locks.
    ///
    /// The key is borrowed, and the cache stores an owned copy of it.
    fn insert(&self, key: &Q, data: &[u8]) -> io::Result<bool>;

    /// Seals `buf` into discardable memory and installs it under `key`,
    /// replacing any existing entry. Sealing occurs outside cache locks.
    ///
    /// The key is borrowed, and the cache stores an owned copy of it.
    fn insert_pinned(&self, key: &Q, buf: PinnedBuf<Self::Backend>) -> io::Result<bool>;
}

/// Synchronous (blocking) concurrent cache interface.
///
/// Mirrors [`AsyncCache`] method-for-method (with identical names, argument
/// orders, and return types modulo `async`/`.await`) so generic code can use
/// `bisync2`, `async-generic`, `maybe-async`, or `maybe-async-cfg2` by
/// swapping between [`blocking::Cache`] and [`asynchronous::Cache`].
///
/// # Key forms
///
/// `Q` is the type that the methods borrow the key as, and a cache
/// implements this trait for every borrowed form of its key (see
/// [`KeyedCache`]). Generic code names the form that it passes:
/// `C: SyncCache<String>` takes `&String`, and `C: SyncCache<str>` takes
/// `&str`. A concrete cache, a view of it, or an `Arc` of it takes any form
/// of its key, with nothing to name:
///
/// ```
/// use std::io;
/// use mad_cache::Policy;
/// use mad_cache::concurrent::{HashCache, SyncCache};
///
/// fn greeting<C: SyncCache<str>>(cache: &C) -> io::Result<Vec<u8>> {
///     cache.get_or_insert(
///         "greeting",
///         |alloc| alloc.from_slice(b"hello"),
///         |data| data.to_vec(),
///     )
/// }
///
/// let cache = HashCache::<String>::new(Policy::NoEviction);
/// assert_eq!(greeting(&cache).unwrap(), b"hello");
/// let owned = String::from("greeting");
/// assert_eq!(cache.blocking().get(&owned).unwrap(), b"hello");
/// assert_eq!(cache.blocking().get("greeting").unwrap(), b"hello");
/// ```
pub trait SyncCache<Q: ?Sized>: KeyedCache<Q> {
    /// Builds a value directly into a [`PinnedBuf`] via `produce` and installs
    /// it under `key`, replacing any existing entry.
    fn try_insert_with<P>(&self, key: &Q, produce: P) -> io::Result<bool>
    where
        P: FnOnce(Allocator<Self::Backend>) -> io::Result<PinnedBuf<Self::Backend>>,
    {
        let buf = produce(Allocator::new())?;
        self.insert_pinned(key, buf)
    }

    /// Core three-callback single-flight access:
    ///
    /// 1. On miss, one caller runs `produce` to populate a temporarily
    ///    non-discardable [`PinnedBuf`] while concurrent callers wait. Once
    ///    ready, the producer and all waiters invoke `use_data` directly on
    ///    that pinned mapping without calling `alloc_buf`. When the last
    ///    pinned [`CachedSlice`] drops, the mapping is sealed into
    ///    OS-discardable memory outside all cache locks.
    /// 2. If `key` is already in OS-discardable memory, `alloc_buf(len)`
    ///    provides a writable buffer of at least `len` bytes, the cache copies
    ///    and verifies the bytes outside all cache locks, and `use_data` runs
    ///    on the verified [`CachedSlice`]. If OS reclamation is detected, the
    ///    dead entry is lazily removed and the lookup retries.
    ///
    /// The key is borrowed: a hit needs no owned key, and a miss makes one.
    ///
    /// No cache, eviction, or shard lock is held during `produce`, `use_data`,
    /// `alloc_buf`, or waiting, so callbacks may use the same cache. Waiting
    /// for another caller's `produce` is still a dependency between keys: a
    /// `produce` that waits, directly or through other keys, for its own key
    /// never returns, and neither do the callers waiting for it. See
    /// [Deadlocks](crate::concurrent#deadlocks).
    fn get_or_try_insert_with_buf<P, U, A, Buf, R, E>(
        &self,
        key: &Q,
        produce: P,
        use_data: U,
        alloc_buf: A,
    ) -> Result<R, AccessError<E>>
    where
        P: FnOnce(Allocator<Self::Backend>) -> Result<PinnedBuf<Self::Backend>, E>,
        U: FnOnce(CachedSlice<Buf, Self::Backend>) -> Result<R, E>,
        A: FnOnce(usize) -> Result<Buf, E>,
        Buf: AsRef<[u8]> + AsMut<[u8]>;

    /// Two-callback fallible access built on [`Self::get_or_try_insert_with_buf`],
    /// using a newly allocated `Vec<u8>` only when reading from already-sealed
    /// OS-discardable memory.
    fn get_or_try_insert<P, U, R, E>(&self, key: &Q, produce: P, use_data: U) -> Result<R, E>
    where
        P: FnOnce(Allocator<Self::Backend>) -> Result<PinnedBuf<Self::Backend>, E>,
        U: FnOnce(CachedSlice<Vec<u8>, Self::Backend>) -> Result<R, E>,
    {
        match self.get_or_try_insert_with_buf(key, produce, use_data, |len| Ok(vec![0u8; len])) {
            Ok(val) => Ok(val),
            Err(AccessError::Callback(err)) => Err(err),
            Err(AccessError::BufferTooSmall { .. }) => {
                unreachable!("vec![0u8; len] always has length `len`")
            }
        }
    }

    /// Two-callback access with an `io::Result` producer and an infallible
    /// consumer, using a default `Vec<u8>` copy buffer on discardable hits.
    fn get_or_insert<P, U, R>(&self, key: &Q, produce: P, use_data: U) -> io::Result<R>
    where
        P: FnOnce(Allocator<Self::Backend>) -> io::Result<PinnedBuf<Self::Backend>>,
        U: FnOnce(CachedSlice<Vec<u8>, Self::Backend>) -> R,
    {
        self.get_or_try_insert(key, produce, |data| Ok(use_data(data)))
    }

    /// Two-callback access (`produce` + `alloc_buf`) returning the verified
    /// [`CachedSlice`] handle directly without a consumer callback.
    ///
    /// Keeping a pinned [`CachedSlice`] alive keeps the underlying OS mapping
    /// non-discardable until the last pinned handle is dropped.
    fn get_or_try_fetch_with_buf<P, A, Buf, E>(
        &self,
        key: &Q,
        produce: P,
        alloc_buf: A,
    ) -> Result<CachedSlice<Buf, Self::Backend>, AccessError<E>>
    where
        P: FnOnce(Allocator<Self::Backend>) -> Result<PinnedBuf<Self::Backend>, E>,
        A: FnOnce(usize) -> Result<Buf, E>,
        Buf: AsRef<[u8]> + AsMut<[u8]>,
    {
        self.get_or_try_insert_with_buf(key, produce, Ok, alloc_buf)
    }

    /// One-callback fallible access returning a verified [`CachedSlice`]
    /// (zero-copy pinned lease on miss/waiter paths, `Vec<u8>` copy on
    /// already-discardable hits).
    fn get_or_try_fetch<P, E>(
        &self,
        key: &Q,
        produce: P,
    ) -> Result<CachedSlice<Vec<u8>, Self::Backend>, E>
    where
        P: FnOnce(Allocator<Self::Backend>) -> Result<PinnedBuf<Self::Backend>, E>,
    {
        self.get_or_try_insert(key, produce, Ok)
    }

    /// One-callback `io::Result` access returning a verified [`CachedSlice`].
    fn get_or_fetch<P>(
        &self,
        key: &Q,
        produce: P,
    ) -> io::Result<CachedSlice<Vec<u8>, Self::Backend>>
    where
        P: FnOnce(Allocator<Self::Backend>) -> io::Result<PinnedBuf<Self::Backend>>,
    {
        self.get_or_try_fetch(key, produce)
    }

    /// Copies `slice[offset..offset + dst.len()]` for `key` into `dst`,
    /// producing the whole slice with `produce` if it is not cached.
    ///
    /// This is the single-flight counterpart of [`Self::get_range_into`] for
    /// callers that need a small part of a large entry, such as one file of
    /// an unpacked solid archive:
    ///
    /// * If `key` is in OS-discardable memory, only the pages covering the
    ///   range are copied and verified, and `produce` is not called. Unlike
    ///   [`Self::get_or_try_insert_with_buf`], this needs no buffer for the
    ///   whole entry.
    /// * If `key` is missing, or a page of the range was reclaimed by the OS,
    ///   one caller runs `produce` for the whole slice while concurrent
    ///   callers wait. Each of them then copies its range straight from the
    ///   temporarily non-discardable mapping, which is sealed into
    ///   OS-discardable memory once the last of them is done.
    ///
    /// The key is borrowed, as in [`Self::get_range_into`]: a hit needs no
    /// owned key, and a miss makes one.
    ///
    /// Returns [`RangeError::OutOfBounds`] if the range exceeds the slice. A
    /// slice produced by this call stays cached even so. Returns
    /// [`RangeError::Callback`] if `produce` fails, and then caches nothing.
    ///
    /// `produce` runs without any cache lock held, and the rules about
    /// [dependencies between keys](crate::concurrent#deadlocks) apply to it.
    fn get_range_into_or_try_insert<P, E>(
        &self,
        key: &Q,
        offset: usize,
        dst: &mut [u8],
        produce: P,
    ) -> Result<(), RangeError<E>>
    where
        P: FnOnce(Allocator<Self::Backend>) -> Result<PinnedBuf<Self::Backend>, E>;

    /// [`Self::get_range_into_or_try_insert`] for an `io::Result` producer.
    ///
    /// A range that exceeds the slice is reported as
    /// [`io::ErrorKind::UnexpectedEof`], with the [`OutOfBounds`] details as
    /// the inner error.
    ///
    /// # Example
    ///
    /// ```
    /// use mad_cache::Policy;
    /// use mad_cache::concurrent::{HashCache, SyncCache};
    ///
    /// let cache = HashCache::<String>::new(Policy::NoEviction);
    /// let offset = 1_000_000;
    /// let mut file = [0u8; 4];
    /// cache
    ///     .get_range_into_or_insert("setup.rar", offset, &mut file, |alloc| {
    ///         // Runs only if the archive is not cached: unpack all of it.
    ///         let mut unpacked = alloc.alloc(4 << 20)?;
    ///         unpacked[offset..offset + 4].copy_from_slice(b"MZ\x90\0");
    ///         Ok(unpacked)
    ///     })
    ///     .unwrap();
    /// assert_eq!(&file, b"MZ\x90\0");
    /// ```
    fn get_range_into_or_insert<P>(
        &self,
        key: &Q,
        offset: usize,
        dst: &mut [u8],
        produce: P,
    ) -> io::Result<()>
    where
        P: FnOnce(Allocator<Self::Backend>) -> io::Result<PinnedBuf<Self::Backend>>,
    {
        self.get_range_into_or_try_insert(key, offset, dst, produce)
            .map_err(io::Error::from)
    }

    /// Copies the entire cached slice for `key` into a newly allocated
    /// `Vec<u8>`.
    fn get(&self, key: &Q) -> Option<Vec<u8>>;

    /// Copies the entire cached slice for `key` into `dst`, reusing capacity.
    fn get_into(&self, key: &Q, dst: &mut Vec<u8>) -> bool;

    /// Copies `range` of the cached slice for `key` into a newly allocated
    /// `Vec<u8>`.
    fn get_range<Rg>(&self, key: &Q, range: Rg) -> Result<Option<Vec<u8>>, OutOfBounds>
    where
        Rg: RangeBounds<usize>;

    /// Copies `slice[offset..offset + dst.len()]` for `key` into `dst` and
    /// verifies that every touched page is still intact.
    fn get_range_into(&self, key: &Q, offset: usize, dst: &mut [u8]) -> Result<bool, OutOfBounds>;
}

/// Asynchronous concurrent cache interface.
///
/// Mirrors [`SyncCache`] method-for-method so generic code can use `bisync2`,
/// `async-generic`, `maybe-async`, or `maybe-async-cfg2` by swapping between
/// [`asynchronous::Cache`] and [`blocking::Cache`]. Returned futures are
/// `Send` for multithreaded executors such as Tokio.
///
/// `Q` is the type that the methods borrow the key as, with the same
/// [key forms](SyncCache#key-forms) as in [`SyncCache`]. The futures hold
/// the borrowed key, so the caches implement this trait for the forms that
/// are [`Sync`].
pub trait AsyncCache<Q: ?Sized>: KeyedCache<Q> {
    /// Builds a value asynchronously into a [`PinnedBuf`] via `produce` and
    /// installs it under `key`, replacing any existing entry.
    fn try_insert_with<P, PFut>(
        &self,
        key: &Q,
        produce: P,
    ) -> impl Future<Output = io::Result<bool>> + Send
    where
        Q: Sync,
        P: FnOnce(Allocator<Self::Backend>) -> PFut + Send,
        PFut: Future<Output = io::Result<PinnedBuf<Self::Backend>>> + Send,
    {
        async move {
            let buf = produce(Allocator::new()).await?;
            self.insert_pinned(key, buf)
        }
    }

    /// Asynchronous sibling of [`SyncCache::get_or_try_insert_with_buf`].
    ///
    /// Waits on in-flight producers (whether sync or async) without blocking
    /// the executor thread. Dropping a waiting or producing future cleans up
    /// its registration or detaches the flight so remaining waiters can retry.
    /// A producing future that is neither polled nor dropped keeps its waiters
    /// pending, as does a `produce` that waits for its own key. See
    /// [Deadlocks](crate::concurrent#deadlocks).
    fn get_or_try_insert_with_buf<P, PFut, U, UFut, A, AFut, Buf, R, E>(
        &self,
        key: &Q,
        produce: P,
        use_data: U,
        alloc_buf: A,
    ) -> impl Future<Output = Result<R, AccessError<E>>> + Send
    where
        P: FnOnce(Allocator<Self::Backend>) -> PFut + Send,
        PFut: Future<Output = Result<PinnedBuf<Self::Backend>, E>> + Send,
        U: FnOnce(CachedSlice<Buf, Self::Backend>) -> UFut + Send,
        UFut: Future<Output = Result<R, E>> + Send,
        A: FnOnce(usize) -> AFut + Send,
        AFut: Future<Output = Result<Buf, E>> + Send,
        Buf: AsRef<[u8]> + AsMut<[u8]> + Send,
        R: Send,
        E: Send;

    /// Asynchronous sibling of [`SyncCache::get_or_try_insert`].
    fn get_or_try_insert<P, PFut, U, UFut, R, E>(
        &self,
        key: &Q,
        produce: P,
        use_data: U,
    ) -> impl Future<Output = Result<R, E>> + Send
    where
        P: FnOnce(Allocator<Self::Backend>) -> PFut + Send,
        PFut: Future<Output = Result<PinnedBuf<Self::Backend>, E>> + Send,
        U: FnOnce(CachedSlice<Vec<u8>, Self::Backend>) -> UFut + Send,
        UFut: Future<Output = Result<R, E>> + Send,
        R: Send,
        E: Send,
    {
        // The inner future is `Send` for every `Q`. Wrapping it, instead of
        // capturing `key`, keeps this method free of a `Q: Sync` bound.
        let access = self.get_or_try_insert_with_buf(key, produce, use_data, |len| async move {
            Ok(vec![0u8; len])
        });
        async move {
            match access.await {
                Ok(val) => Ok(val),
                Err(AccessError::Callback(err)) => Err(err),
                Err(AccessError::BufferTooSmall { .. }) => {
                    unreachable!("vec![0u8; len] always has length `len`")
                }
            }
        }
    }

    /// Asynchronous sibling of [`SyncCache::get_or_insert`].
    fn get_or_insert<P, PFut, U, UFut, R>(
        &self,
        key: &Q,
        produce: P,
        use_data: U,
    ) -> impl Future<Output = io::Result<R>> + Send
    where
        P: FnOnce(Allocator<Self::Backend>) -> PFut + Send,
        PFut: Future<Output = io::Result<PinnedBuf<Self::Backend>>> + Send,
        U: FnOnce(CachedSlice<Vec<u8>, Self::Backend>) -> UFut + Send,
        UFut: Future<Output = R> + Send,
        R: Send,
    {
        self.get_or_try_insert(key, produce, |data| async move { Ok(use_data(data).await) })
    }

    /// Asynchronous sibling of [`SyncCache::get_or_try_fetch_with_buf`].
    fn get_or_try_fetch_with_buf<P, PFut, A, AFut, Buf, E>(
        &self,
        key: &Q,
        produce: P,
        alloc_buf: A,
    ) -> impl Future<Output = Result<CachedSlice<Buf, Self::Backend>, AccessError<E>>> + Send
    where
        P: FnOnce(Allocator<Self::Backend>) -> PFut + Send,
        PFut: Future<Output = Result<PinnedBuf<Self::Backend>, E>> + Send,
        A: FnOnce(usize) -> AFut + Send,
        AFut: Future<Output = Result<Buf, E>> + Send,
        Buf: AsRef<[u8]> + AsMut<[u8]> + Send,
        E: Send,
    {
        self.get_or_try_insert_with_buf(key, produce, |data| async move { Ok(data) }, alloc_buf)
    }

    /// Asynchronous sibling of [`SyncCache::get_or_try_fetch`].
    ///
    /// The returned [`CachedSlice`] is `Send + Sync + 'static`, so async tasks
    /// can move it directly onto a blocking thread pool (for example
    /// `tokio::task::spawn_blocking`) with zero extra copies.
    fn get_or_try_fetch<P, PFut, E>(
        &self,
        key: &Q,
        produce: P,
    ) -> impl Future<Output = Result<CachedSlice<Vec<u8>, Self::Backend>, E>> + Send
    where
        P: FnOnce(Allocator<Self::Backend>) -> PFut + Send,
        PFut: Future<Output = Result<PinnedBuf<Self::Backend>, E>> + Send,
        E: Send,
    {
        self.get_or_try_insert(key, produce, |data| async move { Ok(data) })
    }

    /// Asynchronous sibling of [`SyncCache::get_or_fetch`].
    fn get_or_fetch<P, PFut>(
        &self,
        key: &Q,
        produce: P,
    ) -> impl Future<Output = io::Result<CachedSlice<Vec<u8>, Self::Backend>>> + Send
    where
        P: FnOnce(Allocator<Self::Backend>) -> PFut + Send,
        PFut: Future<Output = io::Result<PinnedBuf<Self::Backend>>> + Send,
    {
        self.get_or_try_fetch(key, produce)
    }

    /// Asynchronous sibling of [`SyncCache::get_range_into_or_try_insert`].
    ///
    /// Waits for an in-flight producer without blocking the executor thread.
    /// Dropping the future while it waits or produces is safe: a cancelled
    /// production leaves nothing cached and wakes the other waiters.
    fn get_range_into_or_try_insert<P, PFut, E>(
        &self,
        key: &Q,
        offset: usize,
        dst: &mut [u8],
        produce: P,
    ) -> impl Future<Output = Result<(), RangeError<E>>> + Send
    where
        P: FnOnce(Allocator<Self::Backend>) -> PFut + Send,
        PFut: Future<Output = Result<PinnedBuf<Self::Backend>, E>> + Send,
        E: Send;

    /// Asynchronous sibling of [`SyncCache::get_range_into_or_insert`].
    fn get_range_into_or_insert<P, PFut>(
        &self,
        key: &Q,
        offset: usize,
        dst: &mut [u8],
        produce: P,
    ) -> impl Future<Output = io::Result<()>> + Send
    where
        P: FnOnce(Allocator<Self::Backend>) -> PFut + Send,
        PFut: Future<Output = io::Result<PinnedBuf<Self::Backend>>> + Send,
    {
        // The inner future is `Send` for every `Q`. Wrapping it, instead of
        // capturing `key`, keeps this method free of a `Q: Sync` bound.
        let read = self.get_range_into_or_try_insert(key, offset, dst, produce);
        async move { read.await.map_err(io::Error::from) }
    }

    /// Asynchronous sibling of [`SyncCache::get`].
    fn get(&self, key: &Q) -> impl Future<Output = Option<Vec<u8>>> + Send;

    /// Asynchronous sibling of [`SyncCache::get_into`].
    fn get_into(&self, key: &Q, dst: &mut Vec<u8>) -> impl Future<Output = bool> + Send;

    /// Asynchronous sibling of [`SyncCache::get_range`].
    fn get_range<Rg>(
        &self,
        key: &Q,
        range: Rg,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, OutOfBounds>> + Send
    where
        Rg: RangeBounds<usize> + Send;

    /// Asynchronous sibling of [`SyncCache::get_range_into`].
    fn get_range_into(
        &self,
        key: &Q,
        offset: usize,
        dst: &mut [u8],
    ) -> impl Future<Output = Result<bool, OutOfBounds>> + Send;
}

/// Synchronous (blocking) trait alias and view wrapper for `bisync2` /
/// `maybe-async-cfg2` integration.
pub mod blocking {
    use std::io;
    use std::ops::RangeBounds;

    pub use super::SyncCache as Cache;
    use super::{ConcurrentCache, KeyedCache};
    use crate::concurrent::flight::{AccessError, Allocator, CachedSlice, PinnedBuf, RangeError};
    use crate::{OutOfBounds, Policy};

    /// Zero-cost synchronous view over a concurrent cache.
    ///
    /// Implements only [`Cache`] ([`super::SyncCache`]), allowing mixed
    /// sync+async code to call blocking methods unambiguously without
    /// accidentally invoking async methods.
    #[derive(Debug)]
    pub struct View<'a, C>(pub(crate) &'a C);

    impl<C> Clone for View<'_, C> {
        fn clone(&self) -> Self {
            *self
        }
    }

    impl<C> Copy for View<'_, C> {}

    impl<C: ConcurrentCache> ConcurrentCache for View<'_, C> {
        type Backend = C::Backend;

        fn policy(&self) -> Policy {
            self.0.policy()
        }

        fn len(&self) -> usize {
            self.0.len()
        }

        fn logical_bytes(&self) -> usize {
            self.0.logical_bytes()
        }

        fn mapped_bytes(&self) -> usize {
            self.0.mapped_bytes()
        }

        fn clear(&self) {
            self.0.clear();
        }
    }

    impl<Q: ?Sized, C: KeyedCache<Q>> KeyedCache<Q> for View<'_, C> {
        fn contains_key(&self, key: &Q) -> bool {
            self.0.contains_key(key)
        }

        fn slice_len(&self, key: &Q) -> Option<usize> {
            self.0.slice_len(key)
        }

        fn remove(&self, key: &Q) -> bool {
            self.0.remove(key)
        }

        fn insert(&self, key: &Q, data: &[u8]) -> io::Result<bool> {
            self.0.insert(key, data)
        }

        fn insert_pinned(&self, key: &Q, buf: PinnedBuf<Self::Backend>) -> io::Result<bool> {
            self.0.insert_pinned(key, buf)
        }
    }

    impl<Q: ?Sized, C: Cache<Q>> Cache<Q> for View<'_, C> {
        fn get_or_try_insert_with_buf<P, U, A, Buf, R, E>(
            &self,
            key: &Q,
            produce: P,
            use_data: U,
            alloc_buf: A,
        ) -> Result<R, AccessError<E>>
        where
            P: FnOnce(Allocator<Self::Backend>) -> Result<PinnedBuf<Self::Backend>, E>,
            U: FnOnce(CachedSlice<Buf, Self::Backend>) -> Result<R, E>,
            A: FnOnce(usize) -> Result<Buf, E>,
            Buf: AsRef<[u8]> + AsMut<[u8]>,
        {
            self.0
                .get_or_try_insert_with_buf(key, produce, use_data, alloc_buf)
        }

        fn get_range_into_or_try_insert<P, E>(
            &self,
            key: &Q,
            offset: usize,
            dst: &mut [u8],
            produce: P,
        ) -> Result<(), RangeError<E>>
        where
            P: FnOnce(Allocator<Self::Backend>) -> Result<PinnedBuf<Self::Backend>, E>,
        {
            self.0
                .get_range_into_or_try_insert(key, offset, dst, produce)
        }

        fn get(&self, key: &Q) -> Option<Vec<u8>> {
            self.0.get(key)
        }

        fn get_into(&self, key: &Q, dst: &mut Vec<u8>) -> bool {
            self.0.get_into(key, dst)
        }

        fn get_range<Rg>(&self, key: &Q, range: Rg) -> Result<Option<Vec<u8>>, OutOfBounds>
        where
            Rg: RangeBounds<usize>,
        {
            self.0.get_range(key, range)
        }

        fn get_range_into(
            &self,
            key: &Q,
            offset: usize,
            dst: &mut [u8],
        ) -> Result<bool, OutOfBounds> {
            self.0.get_range_into(key, offset, dst)
        }
    }
}

/// Asynchronous trait alias and view wrapper for `bisync2` /
/// `maybe-async-cfg2` integration.
pub mod asynchronous {
    use std::future::Future;
    use std::io;
    use std::ops::RangeBounds;

    pub use super::AsyncCache as Cache;
    use super::{ConcurrentCache, KeyedCache};
    use crate::concurrent::flight::{AccessError, Allocator, CachedSlice, PinnedBuf, RangeError};
    use crate::{OutOfBounds, Policy};

    /// Zero-cost asynchronous view over a concurrent cache.
    ///
    /// Implements only [`Cache`] ([`super::AsyncCache`]), allowing mixed
    /// sync+async code to call async methods unambiguously and statically
    /// preventing accidental blocking calls inside async subsystems.
    #[derive(Debug)]
    pub struct View<'a, C>(pub(crate) &'a C);

    impl<C> Clone for View<'_, C> {
        fn clone(&self) -> Self {
            *self
        }
    }

    impl<C> Copy for View<'_, C> {}

    impl<C: ConcurrentCache> ConcurrentCache for View<'_, C> {
        type Backend = C::Backend;

        fn policy(&self) -> Policy {
            self.0.policy()
        }

        fn len(&self) -> usize {
            self.0.len()
        }

        fn logical_bytes(&self) -> usize {
            self.0.logical_bytes()
        }

        fn mapped_bytes(&self) -> usize {
            self.0.mapped_bytes()
        }

        fn clear(&self) {
            self.0.clear();
        }
    }

    impl<Q: ?Sized, C: KeyedCache<Q>> KeyedCache<Q> for View<'_, C> {
        fn contains_key(&self, key: &Q) -> bool {
            self.0.contains_key(key)
        }

        fn slice_len(&self, key: &Q) -> Option<usize> {
            self.0.slice_len(key)
        }

        fn remove(&self, key: &Q) -> bool {
            self.0.remove(key)
        }

        fn insert(&self, key: &Q, data: &[u8]) -> io::Result<bool> {
            self.0.insert(key, data)
        }

        fn insert_pinned(&self, key: &Q, buf: PinnedBuf<Self::Backend>) -> io::Result<bool> {
            self.0.insert_pinned(key, buf)
        }
    }

    impl<Q: ?Sized, C: Cache<Q>> Cache<Q> for View<'_, C> {
        fn get_or_try_insert_with_buf<P, PFut, U, UFut, A, AFut, Buf, R, E>(
            &self,
            key: &Q,
            produce: P,
            use_data: U,
            alloc_buf: A,
        ) -> impl Future<Output = Result<R, AccessError<E>>> + Send
        where
            P: FnOnce(Allocator<Self::Backend>) -> PFut + Send,
            PFut: Future<Output = Result<PinnedBuf<Self::Backend>, E>> + Send,
            U: FnOnce(CachedSlice<Buf, Self::Backend>) -> UFut + Send,
            UFut: Future<Output = Result<R, E>> + Send,
            A: FnOnce(usize) -> AFut + Send,
            AFut: Future<Output = Result<Buf, E>> + Send,
            Buf: AsRef<[u8]> + AsMut<[u8]> + Send,
            R: Send,
            E: Send,
        {
            self.0
                .get_or_try_insert_with_buf(key, produce, use_data, alloc_buf)
        }

        fn get_range_into_or_try_insert<P, PFut, E>(
            &self,
            key: &Q,
            offset: usize,
            dst: &mut [u8],
            produce: P,
        ) -> impl Future<Output = Result<(), RangeError<E>>> + Send
        where
            P: FnOnce(Allocator<Self::Backend>) -> PFut + Send,
            PFut: Future<Output = Result<PinnedBuf<Self::Backend>, E>> + Send,
            E: Send,
        {
            self.0
                .get_range_into_or_try_insert(key, offset, dst, produce)
        }

        fn get(&self, key: &Q) -> impl Future<Output = Option<Vec<u8>>> + Send {
            self.0.get(key)
        }

        fn get_into(&self, key: &Q, dst: &mut Vec<u8>) -> impl Future<Output = bool> + Send {
            self.0.get_into(key, dst)
        }

        fn get_range<Rg>(
            &self,
            key: &Q,
            range: Rg,
        ) -> impl Future<Output = Result<Option<Vec<u8>>, OutOfBounds>> + Send
        where
            Rg: RangeBounds<usize> + Send,
        {
            self.0.get_range(key, range)
        }

        fn get_range_into(
            &self,
            key: &Q,
            offset: usize,
            dst: &mut [u8],
        ) -> impl Future<Output = Result<bool, OutOfBounds>> + Send {
            self.0.get_range_into(key, offset, dst)
        }
    }
}

macro_rules! delegate_concurrent_cache {
    ($($wrapper:tt)+) => {
        impl<C: ConcurrentCache + ?Sized> ConcurrentCache for $($wrapper)+ {
            type Backend = C::Backend;

            fn policy(&self) -> Policy {
                (**self).policy()
            }

            fn len(&self) -> usize {
                (**self).len()
            }

            fn logical_bytes(&self) -> usize {
                (**self).logical_bytes()
            }

            fn mapped_bytes(&self) -> usize {
                (**self).mapped_bytes()
            }

            fn clear(&self) {
                (**self).clear();
            }
        }
    };
}

macro_rules! delegate_keyed_cache {
    ($($wrapper:tt)+) => {
        impl<Q: ?Sized, C: KeyedCache<Q> + ?Sized> KeyedCache<Q> for $($wrapper)+ {
            fn contains_key(&self, key: &Q) -> bool {
                (**self).contains_key(key)
            }

            fn slice_len(&self, key: &Q) -> Option<usize> {
                (**self).slice_len(key)
            }

            fn remove(&self, key: &Q) -> bool {
                (**self).remove(key)
            }

            fn insert(&self, key: &Q, data: &[u8]) -> io::Result<bool> {
                (**self).insert(key, data)
            }

            fn insert_pinned(&self, key: &Q, buf: PinnedBuf<Self::Backend>) -> io::Result<bool> {
                (**self).insert_pinned(key, buf)
            }
        }
    };
}

macro_rules! delegate_sync_cache {
    ($($wrapper:tt)+) => {
        impl<Q: ?Sized, C: SyncCache<Q> + ?Sized> SyncCache<Q> for $($wrapper)+ {
            fn get_or_try_insert_with_buf<P, U, A, Buf, R, E>(
                &self,
                key: &Q,
                produce: P,
                use_data: U,
                alloc_buf: A,
            ) -> Result<R, AccessError<E>>
            where
                P: FnOnce(Allocator<Self::Backend>) -> Result<PinnedBuf<Self::Backend>, E>,
                U: FnOnce(CachedSlice<Buf, Self::Backend>) -> Result<R, E>,
                A: FnOnce(usize) -> Result<Buf, E>,
                Buf: AsRef<[u8]> + AsMut<[u8]>,
            {
                (**self).get_or_try_insert_with_buf(key, produce, use_data, alloc_buf)
            }

            fn get_range_into_or_try_insert<P, E>(
                &self,
                key: &Q,
                offset: usize,
                dst: &mut [u8],
                produce: P,
            ) -> Result<(), RangeError<E>>
            where
                P: FnOnce(Allocator<Self::Backend>) -> Result<PinnedBuf<Self::Backend>, E>,
            {
                (**self).get_range_into_or_try_insert(key, offset, dst, produce)
            }

            fn get(&self, key: &Q) -> Option<Vec<u8>> {
                (**self).get(key)
            }

            fn get_into(&self, key: &Q, dst: &mut Vec<u8>) -> bool {
                (**self).get_into(key, dst)
            }

            fn get_range<Rg>(&self, key: &Q, range: Rg) -> Result<Option<Vec<u8>>, OutOfBounds>
            where
                Rg: RangeBounds<usize>,
            {
                (**self).get_range(key, range)
            }

            fn get_range_into(
                &self,
                key: &Q,
                offset: usize,
                dst: &mut [u8],
            ) -> Result<bool, OutOfBounds> {
                (**self).get_range_into(key, offset, dst)
            }
        }
    };
}

macro_rules! delegate_async_cache {
    ($($wrapper:tt)+) => {
        impl<Q: ?Sized, C: AsyncCache<Q> + ?Sized> AsyncCache<Q> for $($wrapper)+ {
            fn get_or_try_insert_with_buf<P, PFut, U, UFut, A, AFut, Buf, R, E>(
                &self,
                key: &Q,
                produce: P,
                use_data: U,
                alloc_buf: A,
            ) -> impl Future<Output = Result<R, AccessError<E>>> + Send
            where
                P: FnOnce(Allocator<Self::Backend>) -> PFut + Send,
                PFut: Future<Output = Result<PinnedBuf<Self::Backend>, E>> + Send,
                U: FnOnce(CachedSlice<Buf, Self::Backend>) -> UFut + Send,
                UFut: Future<Output = Result<R, E>> + Send,
                A: FnOnce(usize) -> AFut + Send,
                AFut: Future<Output = Result<Buf, E>> + Send,
                Buf: AsRef<[u8]> + AsMut<[u8]> + Send,
                R: Send,
                E: Send,
            {
                (**self).get_or_try_insert_with_buf(key, produce, use_data, alloc_buf)
            }

            fn get_range_into_or_try_insert<P, PFut, E>(
                &self,
                key: &Q,
                offset: usize,
                dst: &mut [u8],
                produce: P,
            ) -> impl Future<Output = Result<(), RangeError<E>>> + Send
            where
                P: FnOnce(Allocator<Self::Backend>) -> PFut + Send,
                PFut: Future<Output = Result<PinnedBuf<Self::Backend>, E>> + Send,
                E: Send,
            {
                (**self).get_range_into_or_try_insert(key, offset, dst, produce)
            }

            fn get(&self, key: &Q) -> impl Future<Output = Option<Vec<u8>>> + Send {
                (**self).get(key)
            }

            fn get_into(&self, key: &Q, dst: &mut Vec<u8>) -> impl Future<Output = bool> + Send {
                (**self).get_into(key, dst)
            }

            fn get_range<Rg>(
                &self,
                key: &Q,
                range: Rg,
            ) -> impl Future<Output = Result<Option<Vec<u8>>, OutOfBounds>> + Send
            where
                Rg: RangeBounds<usize> + Send,
            {
                (**self).get_range(key, range)
            }

            fn get_range_into(
                &self,
                key: &Q,
                offset: usize,
                dst: &mut [u8],
            ) -> impl Future<Output = Result<bool, OutOfBounds>> + Send {
                (**self).get_range_into(key, offset, dst)
            }
        }
    };
}

delegate_concurrent_cache!(&C);
delegate_concurrent_cache!(Arc<C>);
delegate_keyed_cache!(&C);
delegate_keyed_cache!(Arc<C>);
delegate_sync_cache!(&C);
delegate_sync_cache!(Arc<C>);
delegate_async_cache!(&C);
delegate_async_cache!(Arc<C>);
