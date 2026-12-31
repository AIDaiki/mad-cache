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

//! Map-agnostic single-flight coordination, pinned buffers, and shared-read
//! drivers for concurrent caches.

#![forbid(unsafe_code)]

use std::fmt;
use std::future::Future;
use std::io;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut, RangeBounds};
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Waker};

use crate::cache::resolve_range;
use crate::evict::{Handle, entry_cost};
use crate::sys::sealed::{PinnedStorage, SharedStorage};
use crate::sys::{Backend, DefaultBackend, OutOfBounds};

/// Owned, zero-initialized, temporarily non-discardable OS mapping.
///
/// Producers allocate a `PinnedBuf` via [`Allocator::alloc`] (or
/// [`PinnedBuf::new`]) and populate it directly as `&mut [u8]`. While active
/// consumers are reading the produced data, the mapping stays non-discardable
/// and is shared directly via [`CachedSlice`] without copying. Once the last
/// consumer finishes, the cache transitions the mapping into OS-discardable
/// memory outside all cache locks.
#[derive(Debug)]
pub struct PinnedBuf<B: Backend = DefaultBackend> {
    inner: B::Pinned,
}

impl<B: Backend> PinnedBuf<B> {
    /// Allocates a fresh zero-initialized non-discardable OS mapping of `len`
    /// bytes.
    ///
    /// Empty (`0`-byte) allocations succeed without making any OS mapping
    /// call.
    pub fn new(len: usize) -> io::Result<Self> {
        B::Pinned::new(len).map(|inner| Self { inner })
    }

    /// Allocates a non-discardable OS mapping initialized from `data`.
    pub fn from_slice(data: &[u8]) -> io::Result<Self> {
        B::Pinned::from_slice(data).map(|inner| Self { inner })
    }

    /// Returns the logical byte length of the buffer.
    pub fn len(&self) -> usize {
        self.inner.len()
    }

    /// Returns `true` if the buffer has length zero.
    pub fn is_empty(&self) -> bool {
        self.inner.len() == 0
    }

    /// Returns the OS-mapped byte size of this allocation.
    pub fn mapped_len(&self) -> usize {
        self.inner.mapped_len()
    }

    pub(crate) fn into_inner(self) -> B::Pinned {
        self.inner
    }
}

impl<B: Backend> Deref for PinnedBuf<B> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.inner.as_slice()
    }
}

impl<B: Backend> DerefMut for PinnedBuf<B> {
    fn deref_mut(&mut self) -> &mut [u8] {
        self.inner.as_mut_slice()
    }
}

impl<B: Backend> AsRef<[u8]> for PinnedBuf<B> {
    fn as_ref(&self) -> &[u8] {
        self.inner.as_slice()
    }
}

impl<B: Backend> AsMut<[u8]> for PinnedBuf<B> {
    fn as_mut(&mut self) -> &mut [u8] {
        self.inner.as_mut_slice()
    }
}

/// Zero-sized allocation handle passed to producer callbacks so callers can
/// allocate [`PinnedBuf`] instances for the cache's storage backend without
/// naming the backend type parameter.
pub struct Allocator<B: Backend = DefaultBackend> {
    _backend: PhantomData<fn() -> B>,
}

impl<B: Backend> Copy for Allocator<B> {}

impl<B: Backend> Clone for Allocator<B> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<B: Backend> fmt::Debug for Allocator<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Allocator").finish()
    }
}

impl<B: Backend> Allocator<B> {
    pub(crate) const fn new() -> Self {
        Self {
            _backend: PhantomData,
        }
    }

    /// Allocates a fresh zero-initialized non-discardable OS mapping of `len`
    /// bytes.
    pub fn alloc(&self, len: usize) -> io::Result<PinnedBuf<B>> {
        PinnedBuf::new(len)
    }

    /// Allocates a non-discardable OS mapping initialized from `data`.
    pub fn from_slice(&self, data: &[u8]) -> io::Result<PinnedBuf<B>> {
        PinnedBuf::from_slice(data)
    }
}

/// Error returned by the three-callback concurrent cache access methods.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessError<E> {
    /// Error returned by the `produce`, `use_data`, or `alloc_buf` callback.
    Callback(E),
    /// The buffer returned by `alloc_buf` was shorter than the cached entry.
    BufferTooSmall {
        /// Number of bytes required to hold the cached slice.
        needed: usize,
        /// Byte length of the buffer returned by `alloc_buf`.
        actual: usize,
    },
}

impl<E> AccessError<E> {
    /// Extracts the inner callback error, returning `None` for
    /// [`AccessError::BufferTooSmall`].
    pub fn into_callback(self) -> Option<E> {
        match self {
            Self::Callback(err) => Some(err),
            Self::BufferTooSmall { .. } => None,
        }
    }
}

impl<E: fmt::Display> fmt::Display for AccessError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Callback(err) => fmt::Display::fmt(err, f),
            Self::BufferTooSmall { needed, actual } => write!(
                f,
                "copy buffer too small: needed {needed} bytes, got {actual}"
            ),
        }
    }
}

// `Callback` displays its inner error, so `source` continues with the inner
// error's own source instead of repeating that error.
impl<E: std::error::Error + 'static> std::error::Error for AccessError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Callback(err) => err.source(),
            Self::BufferTooSmall { .. } => None,
        }
    }
}

/// Error returned by the single-flight range reads
/// (`get_range_into_or_try_insert` of [`SyncCache`] and [`AsyncCache`]).
///
/// [`SyncCache`]: super::SyncCache
/// [`AsyncCache`]: super::AsyncCache
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RangeError<E> {
    /// Error returned by the `produce` callback.
    Callback(E),
    /// The requested range exceeds the cached slice.
    OutOfBounds(OutOfBounds),
}

impl<E> RangeError<E> {
    /// Extracts the inner callback error, returning `None` for
    /// [`RangeError::OutOfBounds`].
    pub fn into_callback(self) -> Option<E> {
        match self {
            Self::Callback(err) => Some(err),
            Self::OutOfBounds(_) => None,
        }
    }
}

impl<E> From<OutOfBounds> for RangeError<E> {
    fn from(err: OutOfBounds) -> Self {
        Self::OutOfBounds(err)
    }
}

impl<E: fmt::Display> fmt::Display for RangeError<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Callback(err) => fmt::Display::fmt(err, f),
            Self::OutOfBounds(err) => fmt::Display::fmt(err, f),
        }
    }
}

// Both variants display their inner error, so `source` continues with the
// inner error's own source instead of repeating that error.
impl<E: std::error::Error + 'static> std::error::Error for RangeError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Callback(err) => err.source(),
            Self::OutOfBounds(_) => None,
        }
    }
}

/// Reports a range that exceeds the cached slice as
/// [`io::ErrorKind::UnexpectedEof`], with the [`OutOfBounds`] details as the
/// inner error.
impl From<RangeError<io::Error>> for io::Error {
    fn from(err: RangeError<io::Error>) -> Self {
        match err {
            RangeError::Callback(err) => err,
            RangeError::OutOfBounds(err) => io::Error::new(io::ErrorKind::UnexpectedEof, err),
        }
    }
}

/// Type-erased release handle for an [`ActiveEntry`], obtained by unsized
/// coercion from an existing `Arc<ActiveEntry<B, S>>` with zero allocation.
pub(crate) trait ActiveHolder: Send + Sync {
    fn release(&self);
}

enum CachedSliceInner<Buf, B: Backend> {
    Lease(PinnedLease<B>),
    Pinned(PinnedBuf<B>),
    Copied { buf: Buf, len: usize },
}

/// Verified byte slice passed to the consumer callback (`use_data`).
///
/// A `CachedSlice` holds either:
/// * a refcounted lease on the temporarily non-discardable OS mapping produced
///   on the miss/waiter path (avoiding any copy or buffer allocation),
/// * a standalone non-discardable [`PinnedBuf`] (used on rare post-reclaim
///   resize races), or
/// * a caller-provided buffer `Buf` holding bytes copied and verified from
///   OS-discardable memory.
///
/// Dropping the last leased `CachedSlice` transitions the underlying OS
/// mapping into discardable memory and installs it into the cache outside all
/// cache locks.
pub struct CachedSlice<Buf = Vec<u8>, B: Backend = DefaultBackend> {
    inner: CachedSliceInner<Buf, B>,
}

impl<Buf, B: Backend> fmt::Debug for CachedSlice<Buf, B>
where
    Buf: AsRef<[u8]>,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedSlice")
            .field("len", &self.len())
            .field("is_pinned", &self.is_pinned())
            .finish()
    }
}

impl<Buf, B: Backend> CachedSlice<Buf, B> {
    pub(crate) fn from_pinned(lease: PinnedLease<B>) -> Self {
        Self {
            inner: CachedSliceInner::Lease(lease),
        }
    }

    pub(crate) fn from_pinned_buf(buf: PinnedBuf<B>) -> Self {
        Self {
            inner: CachedSliceInner::Pinned(buf),
        }
    }

    pub(crate) fn from_copied(buf: Buf, len: usize) -> Self {
        Self {
            inner: CachedSliceInner::Copied { buf, len },
        }
    }

    /// Returns `true` if this slice borrows directly from the temporarily
    /// non-discardable OS mapping without copying into `Buf`.
    pub fn is_pinned(&self) -> bool {
        matches!(
            self.inner,
            CachedSliceInner::Lease(_) | CachedSliceInner::Pinned(_)
        )
    }

    /// Recovers the caller-provided buffer if this slice came from
    /// OS-discardable memory, or returns `None` (releasing the pinned mapping)
    /// if it came directly from the temporarily non-discardable mapping.
    pub fn into_buf(self) -> Option<Buf> {
        match self.inner {
            CachedSliceInner::Lease(_) | CachedSliceInner::Pinned(_) => None,
            CachedSliceInner::Copied { buf, .. } => Some(buf),
        }
    }
}

impl<Buf: AsRef<[u8]>, B: Backend> CachedSlice<Buf, B> {
    /// Returns the verified bytes as a slice.
    pub fn as_slice(&self) -> &[u8] {
        match &self.inner {
            CachedSliceInner::Lease(lease) => lease.as_slice(),
            CachedSliceInner::Pinned(buf) => buf.as_ref(),
            CachedSliceInner::Copied { buf, len } => &buf.as_ref()[..*len],
        }
    }

    /// Returns the byte length of the cached slice.
    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    /// Returns `true` if the cached slice is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<Buf: AsRef<[u8]>, B: Backend> Deref for CachedSlice<Buf, B> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl<Buf: AsRef<[u8]>, B: Backend> AsRef<[u8]> for CachedSlice<Buf, B> {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

/// Map-specific callbacks invoked by [`ActiveEntry`] when detaching a failed
/// flight or sealing a completed pinned mapping into discardable storage.
pub(crate) trait SealTarget<B: Backend>: Send + Sync {
    /// Removes the active entry if its `id` still matches the map slot.
    fn detach_active(&self, id: u64);

    /// Checks whether `id` is still active in the map and `cost` fits policy
    /// limits. Detaches `id` and returns `false` if it cannot fit.
    fn prepare_seal(&self, id: u64, cost: usize) -> bool;

    /// Replaces the active entry `id` with `shared`, evicting victims outside
    /// locks as needed. Returns `true` if installed into the map.
    fn install_sealed(&self, id: u64, shared: Arc<B::Shared>) -> bool;
}

enum ActiveStatus<B: Backend> {
    Producing,
    Consuming { data: Option<Arc<B::Pinned>> },
    Sealing,
    Sealed(Option<Arc<B::Shared>>),
    Failed,
}

struct ActiveInner<B: Backend> {
    status: ActiveStatus<B>,
    holders: usize,
    wakers: Vec<Option<Waker>>,
}

impl<B: Backend> ActiveInner<B> {
    fn register_waker(&mut self, slot: &mut Option<usize>, waker: &Waker) {
        if let Some(idx) = *slot
            && let Some(existing) = self.wakers.get_mut(idx)
        {
            if existing.as_ref().is_some_and(|w| w.will_wake(waker)) {
                return;
            }
            *existing = Some(waker.clone());
            return;
        }
        if let Some((idx, entry)) = self
            .wakers
            .iter_mut()
            .enumerate()
            .find(|(_, w)| w.is_none())
        {
            *entry = Some(waker.clone());
            *slot = Some(idx);
        } else {
            let idx = self.wakers.len();
            self.wakers.push(Some(waker.clone()));
            *slot = Some(idx);
        }
    }

    fn clear_waker(&mut self, slot: &mut Option<usize>) {
        if let Some(idx) = slot.take()
            && let Some(entry) = self.wakers.get_mut(idx)
        {
            *entry = None;
        }
    }

    fn drain_wakers(&mut self) -> Vec<Option<Waker>> {
        // Phase-1 (`Producing`) waiters hold `holders >= 1` until polled or
        // dropped, so Phase-2 (`Sealing`) cannot start until every Phase-1
        // waiter has exited; taking the Vec here avoids a second allocation
        // while keeping `waker_slot` indices disjoint across phases.
        std::mem::take(&mut self.wakers)
    }
}

/// Transient in-flight coordination state shared by the producer and all sync
/// and async waiters for one key until the last consumer seals it.
pub(crate) struct ActiveEntry<B: Backend, S> {
    id: u64,
    state: Mutex<ActiveInner<B>>,
    condvar: Condvar,
    sealer: S,
}

impl<B, S> ActiveHolder for ActiveEntry<B, S>
where
    B: Backend + 'static,
    S: SealTarget<B> + 'static,
{
    fn release(&self) {
        release_holder(self);
    }
}

impl<B: Backend + 'static, S: SealTarget<B> + 'static> ActiveEntry<B, S> {
    pub(crate) fn new(id: u64, sealer: S) -> (Arc<Self>, ProducerGuard<B, S>) {
        let entry = Arc::new(Self {
            id,
            state: Mutex::new(ActiveInner {
                status: ActiveStatus::Producing,
                holders: 1,
                wakers: Vec::new(),
            }),
            condvar: Condvar::new(),
            sealer,
        });
        let guard = ProducerGuard {
            active: Arc::clone(&entry),
            completed: false,
        };
        (entry, guard)
    }

    /// Synchronously attaches to this active entry, waiting for production or
    /// sealing if needed.
    pub(crate) fn attach_sync(self: &Arc<Self>) -> AttachOutcome<B> {
        let mut inner = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match inner.status {
            ActiveStatus::Producing => {
                inner.holders += 1;
                while matches!(inner.status, ActiveStatus::Producing) {
                    inner = self.condvar.wait(inner).unwrap_or_else(|e| e.into_inner());
                }
                match inner.status {
                    ActiveStatus::Consuming { data: Some(ref p) } => {
                        let pinned = Arc::clone(p);
                        drop(inner);
                        AttachOutcome::Pinned(PinnedLease::new(self, pinned))
                    }
                    ActiveStatus::Failed => {
                        inner.holders -= 1;
                        drop(inner);
                        AttachOutcome::Retry
                    }
                    _ => unreachable!("holders >= 1 prevents sealing while waiting"),
                }
            }
            ActiveStatus::Consuming { data: Some(ref p) } => {
                let pinned = Arc::clone(p);
                inner.holders += 1;
                drop(inner);
                AttachOutcome::Pinned(PinnedLease::new(self, pinned))
            }
            ActiveStatus::Sealing => {
                while matches!(inner.status, ActiveStatus::Sealing) {
                    inner = self.condvar.wait(inner).unwrap_or_else(|e| e.into_inner());
                }
                match inner.status {
                    ActiveStatus::Sealed(Some(ref sh)) => {
                        let data = Arc::clone(sh);
                        drop(inner);
                        AttachOutcome::Sealed { id: self.id, data }
                    }
                    _ => {
                        drop(inner);
                        AttachOutcome::Retry
                    }
                }
            }
            ActiveStatus::Sealed(Some(ref sh)) => {
                let data = Arc::clone(sh);
                drop(inner);
                AttachOutcome::Sealed { id: self.id, data }
            }
            ActiveStatus::Sealed(None) | ActiveStatus::Failed => {
                drop(inner);
                self.sealer.detach_active(self.id);
                AttachOutcome::Retry
            }
            ActiveStatus::Consuming { data: None } => {
                unreachable!("Consuming always holds pinned data")
            }
        }
    }

    /// Returns a future that attaches to this active entry asynchronously.
    pub(crate) fn attach_async(self: Arc<Self>) -> AttachFuture<B, S> {
        AttachFuture {
            active: self,
            holding: false,
            waker_slot: None,
        }
    }

    /// Non-producing synchronous peek: returns pinned data if already produced
    /// (`Consuming`), waits briefly if mid-`Sealing`, or returns `None` if
    /// still `Producing` / `Failed`.
    pub(crate) fn peek_sync(self: &Arc<Self>) -> Option<PeekOutcome<B>> {
        let mut inner = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match inner.status {
            ActiveStatus::Producing | ActiveStatus::Failed | ActiveStatus::Sealed(None) => None,
            ActiveStatus::Consuming { data: Some(ref p) } => {
                let pinned = Arc::clone(p);
                inner.holders += 1;
                drop(inner);
                Some(PeekOutcome::Pinned(PinnedLease::new(self, pinned)))
            }
            ActiveStatus::Sealing => {
                while matches!(inner.status, ActiveStatus::Sealing) {
                    inner = self.condvar.wait(inner).unwrap_or_else(|e| e.into_inner());
                }
                match inner.status {
                    ActiveStatus::Sealed(Some(ref sh)) => Some(PeekOutcome::Discardable {
                        id: self.id,
                        data: Arc::clone(sh),
                    }),
                    _ => None,
                }
            }
            ActiveStatus::Sealed(Some(ref sh)) => Some(PeekOutcome::Discardable {
                id: self.id,
                data: Arc::clone(sh),
            }),
            ActiveStatus::Consuming { data: None } => {
                unreachable!("Consuming always holds pinned data")
            }
        }
    }

    /// Non-producing asynchronous peek corresponding to [`Self::peek_sync`].
    pub(crate) fn peek_async(self: Arc<Self>) -> PeekFuture<B, S> {
        PeekFuture {
            active: self,
            waker_slot: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn holders(&self) -> usize {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).holders
    }
}

/// RAII guard owned by the single producer for an [`ActiveEntry`].
///
/// Dropping this guard without calling [`Self::complete`] (on callback error,
/// panic, or async cancellation) detaches the entry from the map and wakes all
/// waiters so they can retry cleanly.
pub(crate) struct ProducerGuard<B: Backend, S: SealTarget<B>> {
    active: Arc<ActiveEntry<B, S>>,
    completed: bool,
}

impl<B: Backend + 'static, S: SealTarget<B> + 'static> ProducerGuard<B, S> {
    pub(crate) fn complete(mut self, buf: PinnedBuf<B>) -> PinnedLease<B> {
        self.completed = true;
        let pinned = Arc::new(buf.into_inner());
        let wakers = {
            let mut inner = self.active.state.lock().unwrap_or_else(|e| e.into_inner());
            inner.status = ActiveStatus::Consuming {
                data: Some(Arc::clone(&pinned)),
            };
            inner.drain_wakers()
        };
        self.active.condvar.notify_all();
        for waker in wakers.into_iter().flatten() {
            waker.wake();
        }
        PinnedLease::new(&self.active, pinned)
    }
}

impl<B: Backend, S: SealTarget<B>> Drop for ProducerGuard<B, S> {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let wakers = {
            let mut inner = self.active.state.lock().unwrap_or_else(|e| e.into_inner());
            inner.status = ActiveStatus::Failed;
            debug_assert!(inner.holders > 0);
            inner.holders -= 1;
            inner.drain_wakers()
        };
        // Detach before waking waiters so retriers see a clean map slot.
        self.active.sealer.detach_active(self.active.id);
        self.active.condvar.notify_all();
        for waker in wakers.into_iter().flatten() {
            waker.wake();
        }
    }
}

/// RAII guard ensuring any `Sealing` waiters are always woken even if sealing
/// unwinds (for example if `K::clone` panics).
struct SealingGuard<'a, B: Backend, S: SealTarget<B>> {
    active: &'a ActiveEntry<B, S>,
    finished: bool,
}

impl<B: Backend, S: SealTarget<B>> SealingGuard<'_, B, S> {
    fn finish(mut self, result: Option<Arc<B::Shared>>) {
        self.finished = true;
        let wakers = {
            let mut inner = self.active.state.lock().unwrap_or_else(|e| e.into_inner());
            inner.status = ActiveStatus::Sealed(result);
            inner.drain_wakers()
        };
        self.active.condvar.notify_all();
        for waker in wakers.into_iter().flatten() {
            waker.wake();
        }
    }
}

impl<B: Backend, S: SealTarget<B>> Drop for SealingGuard<'_, B, S> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        self.active.sealer.detach_active(self.active.id);
        let wakers = {
            let mut inner = self.active.state.lock().unwrap_or_else(|e| e.into_inner());
            inner.status = ActiveStatus::Sealed(None);
            inner.drain_wakers()
        };
        self.active.condvar.notify_all();
        for waker in wakers.into_iter().flatten() {
            waker.wake();
        }
    }
}

/// Releases one holder claim on `active`; if it was the last holder in
/// `Consuming`, takes exclusive ownership of `B::Pinned`, seals it into
/// discardable storage outside all locks, and wakes any `Sealing` waiters.
fn release_holder<B: Backend, S: SealTarget<B>>(active: &ActiveEntry<B, S>) {
    let pinned_arc = {
        let mut inner = active.state.lock().unwrap_or_else(|e| e.into_inner());
        debug_assert!(inner.holders > 0);
        inner.holders -= 1;
        if inner.holders > 0 {
            return;
        }
        match inner.status {
            ActiveStatus::Consuming { ref mut data } => {
                let arc = data.take().expect("pinned data present while Consuming");
                inner.status = ActiveStatus::Sealing;
                arc
            }
            _ => return,
        }
    };

    let guard = SealingGuard {
        active,
        finished: false,
    };
    let pinned = Arc::try_unwrap(pinned_arc).expect("last holder owns sole Arc<B::Pinned>");
    let cost = entry_cost(pinned.mapped_len());
    if !active.sealer.prepare_seal(active.id, cost) {
        drop(pinned);
        guard.finish(None);
        return;
    }

    match pinned.into_shared() {
        Ok(shared) => {
            let shared_arc = Arc::new(shared);
            let installed = active
                .sealer
                .install_sealed(active.id, Arc::clone(&shared_arc));
            guard.finish(if installed { Some(shared_arc) } else { None });
        }
        Err(_) => {
            active.sealer.detach_active(active.id);
            guard.finish(None);
        }
    }
}

/// Lease on a temporarily non-discardable OS mapping.
///
/// Drops its `Arc<B::Pinned>` clone *before* decrementing `holders` so that
/// when the final holder drops, `Arc::try_unwrap` is guaranteed to succeed.
pub(crate) struct PinnedLease<B: Backend> {
    active: Arc<dyn ActiveHolder>,
    pinned: Option<Arc<B::Pinned>>,
}

impl<B: Backend + 'static> PinnedLease<B> {
    fn new<S: SealTarget<B> + 'static>(
        active: &Arc<ActiveEntry<B, S>>,
        pinned: Arc<B::Pinned>,
    ) -> Self {
        let active: Arc<ActiveEntry<B, S>> = Arc::clone(active);
        Self {
            active,
            pinned: Some(pinned),
        }
    }
}

impl<B: Backend> PinnedLease<B> {
    pub(crate) fn as_slice(&self) -> &[u8] {
        self.pinned
            .as_ref()
            .expect("pinned present until Drop")
            .as_slice()
    }
}

impl<B: Backend> Drop for PinnedLease<B> {
    fn drop(&mut self) {
        // Drop our `Arc<B::Pinned>` reference BEFORE decrementing `holders`.
        drop(self.pinned.take());
        self.active.release();
    }
}

pub(crate) enum AttachOutcome<B: Backend> {
    Pinned(PinnedLease<B>),
    Sealed { id: u64, data: Arc<B::Shared> },
    Retry,
}

pub(crate) struct AttachFuture<B: Backend, S: SealTarget<B>> {
    active: Arc<ActiveEntry<B, S>>,
    holding: bool,
    waker_slot: Option<usize>,
}

impl<B: Backend + 'static, S: SealTarget<B> + 'static> Future for AttachFuture<B, S> {
    type Output = AttachOutcome<B>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.as_mut().get_mut();
        let mut inner = this.active.state.lock().unwrap_or_else(|e| e.into_inner());
        if this.holding {
            match inner.status {
                ActiveStatus::Producing => {
                    inner.register_waker(&mut this.waker_slot, cx.waker());
                    Poll::Pending
                }
                ActiveStatus::Consuming { data: Some(ref p) } => {
                    let pinned = Arc::clone(p);
                    inner.clear_waker(&mut this.waker_slot);
                    this.holding = false;
                    drop(inner);
                    Poll::Ready(AttachOutcome::Pinned(PinnedLease::new(
                        &this.active,
                        pinned,
                    )))
                }
                ActiveStatus::Failed => {
                    inner.clear_waker(&mut this.waker_slot);
                    inner.holders -= 1;
                    this.holding = false;
                    drop(inner);
                    Poll::Ready(AttachOutcome::Retry)
                }
                _ => unreachable!("holding claim prevents sealing while waiting"),
            }
        } else {
            match inner.status {
                ActiveStatus::Producing => {
                    inner.holders += 1;
                    this.holding = true;
                    inner.register_waker(&mut this.waker_slot, cx.waker());
                    Poll::Pending
                }
                ActiveStatus::Consuming { data: Some(ref p) } => {
                    let pinned = Arc::clone(p);
                    inner.clear_waker(&mut this.waker_slot);
                    inner.holders += 1;
                    drop(inner);
                    Poll::Ready(AttachOutcome::Pinned(PinnedLease::new(
                        &this.active,
                        pinned,
                    )))
                }
                ActiveStatus::Sealing => {
                    inner.register_waker(&mut this.waker_slot, cx.waker());
                    Poll::Pending
                }
                ActiveStatus::Sealed(Some(ref sh)) => {
                    let data = Arc::clone(sh);
                    inner.clear_waker(&mut this.waker_slot);
                    drop(inner);
                    Poll::Ready(AttachOutcome::Sealed {
                        id: this.active.id,
                        data,
                    })
                }
                ActiveStatus::Sealed(None) | ActiveStatus::Failed => {
                    inner.clear_waker(&mut this.waker_slot);
                    drop(inner);
                    this.active.sealer.detach_active(this.active.id);
                    Poll::Ready(AttachOutcome::Retry)
                }
                ActiveStatus::Consuming { data: None } => {
                    unreachable!("Consuming always holds pinned data")
                }
            }
        }
    }
}

impl<B: Backend, S: SealTarget<B>> Drop for AttachFuture<B, S> {
    fn drop(&mut self) {
        let should_release = {
            let mut inner = self.active.state.lock().unwrap_or_else(|e| e.into_inner());
            inner.clear_waker(&mut self.waker_slot);
            if !self.holding {
                false
            } else {
                self.holding = false;
                match inner.status {
                    ActiveStatus::Producing | ActiveStatus::Failed => {
                        inner.holders -= 1;
                        false
                    }
                    ActiveStatus::Consuming { .. } => true,
                    _ => unreachable!("holding claim prevents sealing before Drop"),
                }
            }
        };
        if should_release {
            release_holder(&self.active);
        }
    }
}

pub(crate) enum PeekOutcome<B: Backend> {
    Pinned(PinnedLease<B>),
    Discardable { id: u64, data: Arc<B::Shared> },
}

pub(crate) struct PeekFuture<B: Backend, S> {
    active: Arc<ActiveEntry<B, S>>,
    waker_slot: Option<usize>,
}

impl<B: Backend + 'static, S: SealTarget<B> + 'static> Future for PeekFuture<B, S> {
    type Output = Option<PeekOutcome<B>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.as_mut().get_mut();
        let mut inner = this.active.state.lock().unwrap_or_else(|e| e.into_inner());
        match inner.status {
            ActiveStatus::Producing | ActiveStatus::Failed | ActiveStatus::Sealed(None) => {
                inner.clear_waker(&mut this.waker_slot);
                Poll::Ready(None)
            }
            ActiveStatus::Consuming { data: Some(ref p) } => {
                let pinned = Arc::clone(p);
                inner.clear_waker(&mut this.waker_slot);
                inner.holders += 1;
                drop(inner);
                Poll::Ready(Some(PeekOutcome::Pinned(PinnedLease::new(
                    &this.active,
                    pinned,
                ))))
            }
            ActiveStatus::Sealing => {
                inner.register_waker(&mut this.waker_slot, cx.waker());
                Poll::Pending
            }
            ActiveStatus::Sealed(Some(ref sh)) => {
                let data = Arc::clone(sh);
                inner.clear_waker(&mut this.waker_slot);
                drop(inner);
                Poll::Ready(Some(PeekOutcome::Discardable {
                    id: this.active.id,
                    data,
                }))
            }
            ActiveStatus::Consuming { data: None } => {
                unreachable!("Consuming always holds pinned data")
            }
        }
    }
}

impl<B: Backend, S> Drop for PeekFuture<B, S> {
    fn drop(&mut self) {
        if self.waker_slot.is_some() {
            let mut inner = self.active.state.lock().unwrap_or_else(|e| e.into_inner());
            inner.clear_waker(&mut self.waker_slot);
        }
    }
}

pub(crate) enum LookupOutcome<B: Backend, S: SealTarget<B>> {
    Discardable {
        id: u64,
        handle: Handle,
        data: Arc<B::Shared>,
    },
    Active(Arc<ActiveEntry<B, S>>),
    Produce(ProducerGuard<B, S>),
}

pub(crate) enum ReadLookup<B: Backend, S> {
    Miss,
    Discardable {
        id: u64,
        handle: Handle,
        data: Arc<B::Shared>,
    },
    Active(Arc<ActiveEntry<B, S>>),
}

/// Internal map-backend operations shared by `HashCache`, `BTreeCache`, and
/// `DashCache` so all three reuse the exact same single-flight engine.
///
/// `Q` is the form in which callers pass the key: the key type of the map or
/// a borrowed form of it that can make a key (`Q: ToOwned`).
pub(crate) trait MapBackend<Q: ?Sized, B: Backend>: Sync {
    type Sealer: SealTarget<B> + 'static;

    fn lookup_or_start(&self, key: &Q) -> LookupOutcome<B, Self::Sealer>;
    fn lookup_read(&self, key: &Q) -> ReadLookup<B, Self::Sealer>;
    fn record_hit(&self, key: &Q, id: u64, handle: Handle);
    fn remove_reclaimed(&self, key: &Q, id: u64);
}

/// Synchronous three-callback single-flight driver.
///
/// The key is borrowed, so a hit neither needs nor clones an owned key.
pub(crate) fn run_sync<T, Q, B, P, U, A, Buf, R, E>(
    table: &T,
    key: &Q,
    produce: P,
    use_data: U,
    alloc_buf: A,
) -> Result<R, AccessError<E>>
where
    T: MapBackend<Q, B> + ?Sized,
    Q: ?Sized,
    B: Backend + 'static,
    P: FnOnce(Allocator<B>) -> Result<PinnedBuf<B>, E>,
    U: FnOnce(CachedSlice<Buf, B>) -> Result<R, E>,
    A: FnOnce(usize) -> Result<Buf, E>,
    Buf: AsRef<[u8]> + AsMut<[u8]>,
{
    let mut produce = Some(produce);
    let mut use_data = Some(use_data);
    let mut alloc_buf = Some(alloc_buf);
    let mut reused_buf: Option<Buf> = None;

    loop {
        let (shared, entry_id, hit_handle) = match table.lookup_or_start(key) {
            LookupOutcome::Produce(guard) => {
                let prod = produce.take().expect("produce called at most once");
                let pinned_buf = prod(Allocator::new()).map_err(AccessError::Callback)?;
                let lease = guard.complete(pinned_buf);
                drop(reused_buf);
                let slice = CachedSlice::from_pinned(lease);
                let consumer = use_data.take().expect("use_data called at most once");
                return consumer(slice).map_err(AccessError::Callback);
            }
            LookupOutcome::Active(active) => match active.attach_sync() {
                AttachOutcome::Pinned(lease) => {
                    drop(reused_buf);
                    let slice = CachedSlice::from_pinned(lease);
                    let consumer = use_data.take().expect("use_data called at most once");
                    return consumer(slice).map_err(AccessError::Callback);
                }
                AttachOutcome::Sealed { id, data } => (data, id, None),
                AttachOutcome::Retry => continue,
            },
            LookupOutcome::Discardable { id, handle, data } => (data, id, Some(handle)),
        };

        let len = shared.len();
        let mut buf = match reused_buf.take() {
            Some(existing) if existing.as_ref().len() >= len => existing,
            Some(too_small) => {
                // `alloc_buf` was already spent on an earlier reclaimed entry,
                // and a racing replacement grew larger than `too_small`. Fall
                // back directly to `produce` -> `use_data` on a fresh
                // non-discardable mapping without touching the racing entry.
                drop(too_small);
                let prod = produce.take().expect("produce called at most once");
                let pinned_buf = prod(Allocator::new()).map_err(AccessError::Callback)?;
                let slice = CachedSlice::from_pinned_buf(pinned_buf);
                let consumer = use_data.take().expect("use_data called at most once");
                return consumer(slice).map_err(AccessError::Callback);
            }
            None => {
                let alloc = alloc_buf.take().expect("alloc_buf called at most once");
                let provided = alloc(len).map_err(AccessError::Callback)?;
                let actual = provided.as_ref().len();
                if actual < len {
                    return Err(AccessError::BufferTooSmall {
                        needed: len,
                        actual,
                    });
                }
                provided
            }
        };
        let intact = shared
            .read_range_shared(0, &mut buf.as_mut()[..len])
            .expect("0..shared.len() is always in bounds");
        if intact {
            if let Some(handle) = hit_handle {
                table.record_hit(key, entry_id, handle);
            }
            let slice = CachedSlice::from_copied(buf, len);
            let consumer = use_data.take().expect("use_data called at most once");
            return consumer(slice).map_err(AccessError::Callback);
        }

        table.remove_reclaimed(key, entry_id);
        reused_buf = Some(buf);
    }
}

/// Asynchronous three-callback single-flight driver.
pub(crate) async fn run_async<T, Q, B, P, PFut, U, UFut, A, AFut, Buf, R, E>(
    table: &T,
    key: &Q,
    produce: P,
    use_data: U,
    alloc_buf: A,
) -> Result<R, AccessError<E>>
where
    T: MapBackend<Q, B> + ?Sized,
    Q: Sync + ?Sized,
    B: Backend + 'static,
    P: FnOnce(Allocator<B>) -> PFut + Send,
    PFut: Future<Output = Result<PinnedBuf<B>, E>> + Send,
    U: FnOnce(CachedSlice<Buf, B>) -> UFut + Send,
    UFut: Future<Output = Result<R, E>> + Send,
    A: FnOnce(usize) -> AFut + Send,
    AFut: Future<Output = Result<Buf, E>> + Send,
    Buf: AsRef<[u8]> + AsMut<[u8]> + Send,
    R: Send,
    E: Send,
{
    let mut produce = Some(produce);
    let mut use_data = Some(use_data);
    let mut alloc_buf = Some(alloc_buf);
    let mut reused_buf: Option<Buf> = None;

    loop {
        let (shared, entry_id, hit_handle) = match table.lookup_or_start(key) {
            LookupOutcome::Produce(guard) => {
                let prod = produce.take().expect("produce called at most once");
                let pinned_buf = prod(Allocator::new())
                    .await
                    .map_err(AccessError::Callback)?;
                let lease = guard.complete(pinned_buf);
                drop(reused_buf);
                let slice = CachedSlice::from_pinned(lease);
                let consumer = use_data.take().expect("use_data called at most once");
                return consumer(slice).await.map_err(AccessError::Callback);
            }
            LookupOutcome::Active(active) => match active.attach_async().await {
                AttachOutcome::Pinned(lease) => {
                    drop(reused_buf);
                    let slice = CachedSlice::from_pinned(lease);
                    let consumer = use_data.take().expect("use_data called at most once");
                    return consumer(slice).await.map_err(AccessError::Callback);
                }
                AttachOutcome::Sealed { id, data } => (data, id, None),
                AttachOutcome::Retry => continue,
            },
            LookupOutcome::Discardable { id, handle, data } => (data, id, Some(handle)),
        };

        let len = shared.len();
        let mut buf = match reused_buf.take() {
            Some(existing) if existing.as_ref().len() >= len => existing,
            Some(too_small) => {
                drop(too_small);
                let prod = produce.take().expect("produce called at most once");
                let pinned_buf = prod(Allocator::new())
                    .await
                    .map_err(AccessError::Callback)?;
                let slice = CachedSlice::from_pinned_buf(pinned_buf);
                let consumer = use_data.take().expect("use_data called at most once");
                return consumer(slice).await.map_err(AccessError::Callback);
            }
            None => {
                let alloc = alloc_buf.take().expect("alloc_buf called at most once");
                let provided = alloc(len).await.map_err(AccessError::Callback)?;
                let actual = provided.as_ref().len();
                if actual < len {
                    return Err(AccessError::BufferTooSmall {
                        needed: len,
                        actual,
                    });
                }
                provided
            }
        };
        let intact = shared
            .read_range_shared(0, &mut buf.as_mut()[..len])
            .expect("0..shared.len() is always in bounds");
        if intact {
            if let Some(handle) = hit_handle {
                table.record_hit(key, entry_id, handle);
            }
            let slice = CachedSlice::from_copied(buf, len);
            let consumer = use_data.take().expect("use_data called at most once");
            return consumer(slice).await.map_err(AccessError::Callback);
        }

        table.remove_reclaimed(key, entry_id);
        reused_buf = Some(buf);
    }
}

/// Synchronous single-flight range read.
///
/// Copies `slice[offset..offset + dst.len()]` for `key` into `dst`. A hit on
/// discardable memory copies and verifies only the pages of that range. A
/// miss, or a range whose pages were reclaimed, runs `produce` for the whole
/// slice (or waits for the caller that already does) and copies the range
/// from the pinned mapping, which is sealed when its last lease drops.
///
/// The key is borrowed, so a hit neither needs nor clones an owned key.
pub(crate) fn run_range_sync<T, Q, B, P, E>(
    table: &T,
    key: &Q,
    offset: usize,
    dst: &mut [u8],
    produce: P,
) -> Result<(), RangeError<E>>
where
    T: MapBackend<Q, B> + ?Sized,
    Q: ?Sized,
    B: Backend + 'static,
    P: FnOnce(Allocator<B>) -> Result<PinnedBuf<B>, E>,
{
    loop {
        let (shared, id, handle) = match table.lookup_or_start(key) {
            LookupOutcome::Produce(guard) => {
                let buf = produce(Allocator::new()).map_err(RangeError::Callback)?;
                let lease = guard.complete(buf);
                copy_pinned_range(lease.as_slice(), offset, dst)?;
                return Ok(());
            }
            LookupOutcome::Active(active) => match active.attach_sync() {
                AttachOutcome::Pinned(lease) => {
                    copy_pinned_range(lease.as_slice(), offset, dst)?;
                    return Ok(());
                }
                AttachOutcome::Sealed { id, data } => (data, id, None),
                AttachOutcome::Retry => continue,
            },
            LookupOutcome::Discardable { id, handle, data } => (data, id, Some(handle)),
        };
        if read_discardable_range(table, key, id, handle, &shared, offset, dst)? {
            return Ok(());
        }
    }
}

/// Asynchronous sibling of [`run_range_sync`].
pub(crate) async fn run_range_async<T, Q, B, P, PFut, E>(
    table: &T,
    key: &Q,
    offset: usize,
    dst: &mut [u8],
    produce: P,
) -> Result<(), RangeError<E>>
where
    T: MapBackend<Q, B> + ?Sized,
    Q: Sync + ?Sized,
    B: Backend + 'static,
    P: FnOnce(Allocator<B>) -> PFut + Send,
    PFut: Future<Output = Result<PinnedBuf<B>, E>> + Send,
    E: Send,
{
    loop {
        let (shared, id, handle) = match table.lookup_or_start(key) {
            LookupOutcome::Produce(guard) => {
                let buf = produce(Allocator::new())
                    .await
                    .map_err(RangeError::Callback)?;
                let lease = guard.complete(buf);
                copy_pinned_range(lease.as_slice(), offset, dst)?;
                return Ok(());
            }
            LookupOutcome::Active(active) => match active.attach_async().await {
                AttachOutcome::Pinned(lease) => {
                    copy_pinned_range(lease.as_slice(), offset, dst)?;
                    return Ok(());
                }
                AttachOutcome::Sealed { id, data } => (data, id, None),
                AttachOutcome::Retry => continue,
            },
            LookupOutcome::Discardable { id, handle, data } => (data, id, Some(handle)),
        };
        if read_discardable_range(table, key, id, handle, &shared, offset, dst)? {
            return Ok(());
        }
    }
}

fn copy_pinned_range(src: &[u8], offset: usize, dst: &mut [u8]) -> Result<bool, OutOfBounds> {
    let end = offset.checked_add(dst.len()).ok_or(OutOfBounds {
        offset,
        len: dst.len(),
        slice_len: src.len(),
    })?;
    if end > src.len() {
        return Err(OutOfBounds {
            offset,
            len: dst.len(),
            slice_len: src.len(),
        });
    }
    dst.copy_from_slice(&src[offset..end]);
    Ok(true)
}

fn read_discardable_range<T, Q, B>(
    table: &T,
    key: &Q,
    id: u64,
    handle: Option<Handle>,
    data: &B::Shared,
    offset: usize,
    dst: &mut [u8],
) -> Result<bool, OutOfBounds>
where
    T: MapBackend<Q, B> + ?Sized,
    Q: ?Sized,
    B: Backend,
{
    let intact = data.read_range_shared(offset, dst)?;
    if intact {
        if let Some(h) = handle {
            table.record_hit(key, id, h);
        }
        Ok(true)
    } else {
        table.remove_reclaimed(key, id);
        Ok(false)
    }
}

fn read_discardable_bounds<T, Q, B, Rg>(
    table: &T,
    key: &Q,
    id: u64,
    handle: Option<Handle>,
    data: &B::Shared,
    range: Rg,
) -> Result<Option<Vec<u8>>, OutOfBounds>
where
    T: MapBackend<Q, B> + ?Sized,
    Q: ?Sized,
    B: Backend,
    Rg: RangeBounds<usize>,
{
    let (offset, len) = resolve_range(range, data.len())?;
    let mut out = vec![0u8; len];
    let intact = data.read_range_shared(offset, &mut out)?;
    if intact {
        if let Some(h) = handle {
            table.record_hit(key, id, h);
        }
        Ok(Some(out))
    } else {
        table.remove_reclaimed(key, id);
        Ok(None)
    }
}

fn read_discardable_all<T, Q, B>(
    table: &T,
    key: &Q,
    id: u64,
    handle: Option<Handle>,
    data: &B::Shared,
) -> Option<Vec<u8>>
where
    T: MapBackend<Q, B> + ?Sized,
    Q: ?Sized,
    B: Backend,
{
    if let Some(bytes) = data.read_all_shared() {
        if let Some(h) = handle {
            table.record_hit(key, id, h);
        }
        Some(bytes)
    } else {
        table.remove_reclaimed(key, id);
        None
    }
}

fn read_discardable_into<T, Q, B>(
    table: &T,
    key: &Q,
    id: u64,
    handle: Option<Handle>,
    data: &B::Shared,
    dst: &mut Vec<u8>,
) -> bool
where
    T: MapBackend<Q, B> + ?Sized,
    Q: ?Sized,
    B: Backend,
{
    dst.resize(data.len(), 0);
    let intact = data
        .read_range_shared(0, dst)
        .expect("0..data.len() is always in bounds");
    if intact {
        if let Some(h) = handle {
            table.record_hit(key, id, h);
        }
        true
    } else {
        dst.clear();
        table.remove_reclaimed(key, id);
        false
    }
}

pub(crate) fn get_range_into_sync<T, Q, B>(
    table: &T,
    key: &Q,
    offset: usize,
    dst: &mut [u8],
) -> Result<bool, OutOfBounds>
where
    T: MapBackend<Q, B> + ?Sized,
    Q: ?Sized,
    B: Backend + 'static,
{
    match table.lookup_read(key) {
        ReadLookup::Miss => Ok(false),
        ReadLookup::Discardable { id, handle, data } => {
            read_discardable_range(table, key, id, Some(handle), &data, offset, dst)
        }
        ReadLookup::Active(active) => match active.peek_sync() {
            None => Ok(false),
            Some(PeekOutcome::Pinned(lease)) => copy_pinned_range(lease.as_slice(), offset, dst),
            Some(PeekOutcome::Discardable { id, data }) => {
                read_discardable_range(table, key, id, None, &data, offset, dst)
            }
        },
    }
}

pub(crate) async fn get_range_into_async<T, Q, B>(
    table: &T,
    key: &Q,
    offset: usize,
    dst: &mut [u8],
) -> Result<bool, OutOfBounds>
where
    T: MapBackend<Q, B> + ?Sized,
    Q: Sync + ?Sized,
    B: Backend + 'static,
{
    match table.lookup_read(key) {
        ReadLookup::Miss => Ok(false),
        ReadLookup::Discardable { id, handle, data } => {
            read_discardable_range(table, key, id, Some(handle), &data, offset, dst)
        }
        ReadLookup::Active(active) => match active.peek_async().await {
            None => Ok(false),
            Some(PeekOutcome::Pinned(lease)) => copy_pinned_range(lease.as_slice(), offset, dst),
            Some(PeekOutcome::Discardable { id, data }) => {
                read_discardable_range(table, key, id, None, &data, offset, dst)
            }
        },
    }
}

pub(crate) fn get_range_sync<T, Q, B, Rg>(
    table: &T,
    key: &Q,
    range: Rg,
) -> Result<Option<Vec<u8>>, OutOfBounds>
where
    T: MapBackend<Q, B> + ?Sized,
    Q: ?Sized,
    B: Backend + 'static,
    Rg: RangeBounds<usize>,
{
    match table.lookup_read(key) {
        ReadLookup::Miss => Ok(None),
        ReadLookup::Discardable { id, handle, data } => {
            read_discardable_bounds(table, key, id, Some(handle), &data, range)
        }
        ReadLookup::Active(active) => match active.peek_sync() {
            None => Ok(None),
            Some(PeekOutcome::Pinned(lease)) => {
                let src = lease.as_slice();
                let (offset, len) = resolve_range(range, src.len())?;
                Ok(Some(src[offset..offset + len].to_vec()))
            }
            Some(PeekOutcome::Discardable { id, data }) => {
                read_discardable_bounds(table, key, id, None, &data, range)
            }
        },
    }
}

pub(crate) async fn get_range_async<T, Q, B, Rg>(
    table: &T,
    key: &Q,
    range: Rg,
) -> Result<Option<Vec<u8>>, OutOfBounds>
where
    T: MapBackend<Q, B> + ?Sized,
    Q: Sync + ?Sized,
    B: Backend + 'static,
    Rg: RangeBounds<usize> + Send,
{
    match table.lookup_read(key) {
        ReadLookup::Miss => Ok(None),
        ReadLookup::Discardable { id, handle, data } => {
            read_discardable_bounds(table, key, id, Some(handle), &data, range)
        }
        ReadLookup::Active(active) => match active.peek_async().await {
            None => Ok(None),
            Some(PeekOutcome::Pinned(lease)) => {
                let src = lease.as_slice();
                let (offset, len) = resolve_range(range, src.len())?;
                Ok(Some(src[offset..offset + len].to_vec()))
            }
            Some(PeekOutcome::Discardable { id, data }) => {
                read_discardable_bounds(table, key, id, None, &data, range)
            }
        },
    }
}

pub(crate) fn get_sync<T, Q, B>(table: &T, key: &Q) -> Option<Vec<u8>>
where
    T: MapBackend<Q, B> + ?Sized,
    Q: ?Sized,
    B: Backend + 'static,
{
    match table.lookup_read(key) {
        ReadLookup::Miss => None,
        ReadLookup::Discardable { id, handle, data } => {
            read_discardable_all(table, key, id, Some(handle), &data)
        }
        ReadLookup::Active(active) => match active.peek_sync()? {
            PeekOutcome::Pinned(lease) => Some(lease.as_slice().to_vec()),
            PeekOutcome::Discardable { id, data } => {
                read_discardable_all(table, key, id, None, &data)
            }
        },
    }
}

pub(crate) async fn get_async<T, Q, B>(table: &T, key: &Q) -> Option<Vec<u8>>
where
    T: MapBackend<Q, B> + ?Sized,
    Q: Sync + ?Sized,
    B: Backend + 'static,
{
    match table.lookup_read(key) {
        ReadLookup::Miss => None,
        ReadLookup::Discardable { id, handle, data } => {
            read_discardable_all(table, key, id, Some(handle), &data)
        }
        ReadLookup::Active(active) => match active.peek_async().await? {
            PeekOutcome::Pinned(lease) => Some(lease.as_slice().to_vec()),
            PeekOutcome::Discardable { id, data } => {
                read_discardable_all(table, key, id, None, &data)
            }
        },
    }
}

pub(crate) fn get_into_sync<T, Q, B>(table: &T, key: &Q, dst: &mut Vec<u8>) -> bool
where
    T: MapBackend<Q, B> + ?Sized,
    Q: ?Sized,
    B: Backend + 'static,
{
    dst.clear();
    match table.lookup_read(key) {
        ReadLookup::Miss => false,
        ReadLookup::Discardable { id, handle, data } => {
            read_discardable_into(table, key, id, Some(handle), &data, dst)
        }
        ReadLookup::Active(active) => match active.peek_sync() {
            None => false,
            Some(PeekOutcome::Pinned(lease)) => {
                dst.extend_from_slice(lease.as_slice());
                true
            }
            Some(PeekOutcome::Discardable { id, data }) => {
                read_discardable_into(table, key, id, None, &data, dst)
            }
        },
    }
}

pub(crate) async fn get_into_async<T, Q, B>(table: &T, key: &Q, dst: &mut Vec<u8>) -> bool
where
    T: MapBackend<Q, B> + ?Sized,
    Q: Sync + ?Sized,
    B: Backend + 'static,
{
    dst.clear();
    match table.lookup_read(key) {
        ReadLookup::Miss => false,
        ReadLookup::Discardable { id, handle, data } => {
            read_discardable_into(table, key, id, Some(handle), &data, dst)
        }
        ReadLookup::Active(active) => match active.peek_async().await {
            None => false,
            Some(PeekOutcome::Pinned(lease)) => {
                dst.extend_from_slice(lease.as_slice());
                true
            }
            Some(PeekOutcome::Discardable { id, data }) => {
                read_discardable_into(table, key, id, None, &data, dst)
            }
        },
    }
}
