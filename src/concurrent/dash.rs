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

//! Sharded concurrent [`DashCache`] backed by [`dashmap::DashMap`].
//!
//! Under [`Policy::NoEviction`], `DashCache` acquires **zero global locks**:
//! lookups, hits, inserts, removals, and lazy OS-reclamation cleanup touch
//! only per-shard locks and atomic counters.
//!
//! Under bounded policies ([`Policy::Sieve`] and [`Policy::Lru`]), `DashCache`
//! enforces a strict lock hierarchy to prevent AB-BA deadlocks:
//! 1. **Level 1:** `evictor` mutex (global O(1) eviction queue only).
//! 2. **Level 2:** `DashMap` shard lock (never acquire `evictor` while holding
//!    any `DashMap` guard, and never hold two shard locks at once).
//! 3. **Level 3:** [`ActiveEntry`] mutex (always acquired alone).

#![forbid(unsafe_code)]

use std::borrow::Borrow;
use std::collections::hash_map::RandomState;
use std::fmt;
use std::future::Future;
use std::hash::{BuildHasher, Hash};
use std::io;
use std::ops::RangeBounds;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};

use dashmap::DashMap;
use dashmap::mapref::entry::Entry as DashMapEntry;

use super::flight::{
    AccessError, ActiveEntry, Allocator, CachedSlice, LookupOutcome, MapBackend, PinnedBuf,
    RangeError, ReadLookup, SealTarget, get_async, get_into_async, get_into_sync, get_range_async,
    get_range_into_async, get_range_into_sync, get_range_sync, get_sync, run_async,
    run_range_async, run_range_sync, run_sync,
};
use super::traits::{AsyncCache, ConcurrentCache, KeyedCache, SyncCache, asynchronous, blocking};
use crate::evict::{Evictor, Handle, Policy, entry_cost};
use crate::sys::sealed::{PinnedStorage, SharedStorage};
use crate::sys::{Backend, DefaultBackend, OutOfBounds};

enum DashEntry<K, S, B: Backend> {
    Active {
        id: u64,
        entry: Arc<ActiveEntry<B, DashSealer<K, S, B>>>,
    },
    Discardable {
        id: u64,
        data: Arc<B::Shared>,
        handle: Handle,
    },
    /// Transient sentinel swapped in during `DashMap::retain` right before
    /// returning `false` so `Arc<B::Shared>` drops outside all shard locks.
    Drained,
}

impl<K, S, B: Backend> DashEntry<K, S, B> {
    fn id(&self) -> u64 {
        match self {
            Self::Active { id, .. } | Self::Discardable { id, .. } => *id,
            Self::Drained => 0,
        }
    }
}

fn policy_can_fit(policy: Policy, cost: usize) -> bool {
    let limits = match policy {
        Policy::NoEviction => return true,
        Policy::Sieve(limits) | Policy::Lru(limits) => limits,
    };
    if limits.max_entries == Some(0) {
        return false;
    }
    if limits.max_bytes.is_some_and(|max| cost > max) {
        return false;
    }
    true
}

struct DashCore<K, S, B: Backend> {
    map: DashMap<K, DashEntry<K, S, B>, S>,
    evictor: Option<Mutex<Evictor<(K, u64)>>>,
    policy: Policy,
    next_id: AtomicU64,
    entries: AtomicUsize,
    logical_bytes: AtomicUsize,
    mapped_bytes: AtomicUsize,
}

impl<K, S, B: Backend> DashCore<K, S, B> {
    fn new(map: DashMap<K, DashEntry<K, S, B>, S>, policy: Policy) -> Self {
        let evictor = match policy {
            Policy::NoEviction => None,
            Policy::Sieve(_) | Policy::Lru(_) => Some(Mutex::new(Evictor::new(policy))),
        };
        Self {
            map,
            evictor,
            policy,
            next_id: AtomicU64::new(1),
            entries: AtomicUsize::new(0),
            logical_bytes: AtomicUsize::new(0),
            mapped_bytes: AtomicUsize::new(0),
        }
    }

    fn alloc_id(&self) -> u64 {
        loop {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            if id != 0 {
                return id;
            }
        }
    }

    fn stats_add(&self, data: &B::Shared) {
        self.entries.fetch_add(1, Ordering::Relaxed);
        self.logical_bytes.fetch_add(data.len(), Ordering::Relaxed);
        self.mapped_bytes
            .fetch_add(data.mapped_len(), Ordering::Relaxed);
    }

    fn stats_sub(&self, data: &B::Shared) {
        self.entries.fetch_sub(1, Ordering::Relaxed);
        self.logical_bytes.fetch_sub(data.len(), Ordering::Relaxed);
        self.mapped_bytes
            .fetch_sub(data.mapped_len(), Ordering::Relaxed);
    }
}

impl<K, S, B> DashCore<K, S, B>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    S: BuildHasher + Clone + Send + Sync + 'static,
    B: Backend + 'static,
{
    fn evict_for(
        &self,
        ev: &mut Evictor<(K, u64)>,
        cost: usize,
        to_drop: &mut Vec<Arc<B::Shared>>,
    ) {
        while ev.needs_eviction(cost) {
            let Some((victim_key, victim_id)) = ev.evict_one() else {
                break;
            };
            // Level 1 (`ev`) is already held; acquire Level 2 briefly via
            // `remove_if` so we never remove a newer replacement for the key.
            if let Some((_, DashEntry::Discardable { data, .. })) = self.map.remove_if(
                &victim_key,
                |_, v| matches!(v, DashEntry::Discardable { id, .. } if *id == victim_id),
            ) {
                self.stats_sub(&data);
                to_drop.push(data);
            }
        }
    }

    fn clear(&self) {
        let mut to_drop = Vec::new();
        // Acquire Level 1 (if bounded) before Level 2 (`retain`).
        let mut ev_guard = self
            .evictor
            .as_ref()
            .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
        if let Some(ref mut ev) = ev_guard {
            ev.clear();
        }
        self.map.retain(|_, v| {
            if let DashEntry::Discardable { data, .. } = std::mem::replace(v, DashEntry::Drained) {
                self.stats_sub(&data);
                to_drop.push(data);
            }
            false
        });
        drop(ev_guard);
        drop(to_drop);
    }

    fn remove_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let removed = {
            // Level 1 before Level 2.
            let mut ev_guard = self
                .evictor
                .as_ref()
                .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
            match self.map.remove(key) {
                Some((_, DashEntry::Discardable { data, handle, .. })) => {
                    self.stats_sub(&data);
                    if let Some(ref mut ev) = ev_guard {
                        ev.on_remove(handle);
                    }
                    Some(data)
                }
                _ => None,
            }
        };
        let had_sealed = removed.is_some();
        drop(removed);
        had_sealed
    }

    fn install_direct(&self, key: K, shared: Arc<B::Shared>, cost: usize) -> io::Result<()> {
        let mut to_drop = Vec::new();
        {
            // Level 1 before Level 2.
            let mut ev_guard = self
                .evictor
                .as_ref()
                .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));

            // Remove any racing entry installed while we were allocating.
            if let Some((_, DashEntry::Discardable { data, handle, .. })) = self.map.remove(&key) {
                self.stats_sub(&data);
                if let Some(ref mut ev) = ev_guard {
                    ev.on_remove(handle);
                }
                to_drop.push(data);
            }

            let id = self.alloc_id();
            let handle = if let Some(ref mut ev) = ev_guard {
                self.evict_for(ev, cost, &mut to_drop);
                ev.on_insert_with(cost, || (key.clone(), id))?
            } else {
                // `NoEviction` never tracks handles or clones keys.
                let mut dummy = Evictor::<(K, u64)>::new(Policy::NoEviction);
                dummy.on_insert_with(cost, || unreachable!())?
            };

            // Add stats before releasing the shard write lock so no concurrent
            // remover can observe and subtract the entry before it is counted.
            self.stats_add(&shared);
            let replaced = self.map.insert(
                key,
                DashEntry::Discardable {
                    id,
                    data: shared,
                    handle,
                },
            );
            if let Some(DashEntry::Discardable {
                data,
                handle: old_handle,
                ..
            }) = replaced
            {
                self.stats_sub(&data);
                if let Some(ref mut ev) = ev_guard {
                    ev.on_remove(old_handle);
                }
                to_drop.push(data);
            }
        }
        drop(to_drop);
        Ok(())
    }

    fn insert_using(
        &self,
        key: K,
        len: usize,
        build: impl FnOnce() -> io::Result<B::Shared>,
    ) -> io::Result<bool> {
        let mapped_len = B::mapped_len_for(len)?;
        let cost = entry_cost(mapped_len);

        // Remove any existing entry first and drop it outside locks before
        // allocating the replacement.
        let _ = self.remove_key(&key);
        if !policy_can_fit(self.policy, cost) {
            return Ok(false);
        }

        let shared = Arc::new(build()?);
        self.install_direct(key, shared, cost)?;
        Ok(true)
    }

    fn insert_pinned(&self, key: K, buf: PinnedBuf<B>) -> io::Result<bool> {
        let cost = entry_cost(buf.mapped_len());
        let _ = self.remove_key(&key);
        if !policy_can_fit(self.policy, cost) {
            drop(buf);
            return Ok(false);
        }

        let shared = Arc::new(buf.into_inner().into_shared()?);
        self.install_direct(key, shared, cost)?;
        Ok(true)
    }

    #[cfg(test)]
    fn check_invariants(&self) {
        let ev_guard = self
            .evictor
            .as_ref()
            .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
        if let Some(ref ev) = ev_guard {
            ev.check_invariants();
        }
        let mut count = 0usize;
        let mut logical = 0usize;
        let mut mapped = 0usize;
        for entry in self.map.iter() {
            if let DashEntry::Discardable { data, .. } = entry.value() {
                count += 1;
                logical += data.len();
                mapped += data.mapped_len();
            }
        }
        assert_eq!(self.entries.load(Ordering::Relaxed), count);
        assert_eq!(self.logical_bytes.load(Ordering::Relaxed), logical);
        assert_eq!(self.mapped_bytes.load(Ordering::Relaxed), mapped);
    }
}

struct DashSealer<K, S, B: Backend> {
    core: Weak<DashCore<K, S, B>>,
    key: K,
}

impl<K, S, B> SealTarget<B> for DashSealer<K, S, B>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    S: BuildHasher + Clone + Send + Sync + 'static,
    B: Backend + 'static,
{
    fn detach_active(&self, id: u64) {
        let Some(core) = self.core.upgrade() else {
            return;
        };
        let _ = core.map.remove_if(
            &self.key,
            |_, v| matches!(v, DashEntry::Active { id: cur, .. } if *cur == id),
        );
    }

    fn prepare_seal(&self, id: u64, cost: usize) -> bool {
        let Some(core) = self.core.upgrade() else {
            return false;
        };
        if !policy_can_fit(core.policy, cost) {
            let _ = core.map.remove_if(
                &self.key,
                |_, v| matches!(v, DashEntry::Active { id: cur, .. } if *cur == id),
            );
            return false;
        }
        core.map
            .get(&self.key)
            .is_some_and(|e| matches!(*e, DashEntry::Active { id: cur, .. } if cur == id))
    }

    fn install_sealed(&self, id: u64, shared: Arc<B::Shared>) -> bool {
        let Some(core) = self.core.upgrade() else {
            return false;
        };
        let cost = entry_cost(shared.mapped_len());
        if !policy_can_fit(core.policy, cost) {
            let _ = core.map.remove_if(
                &self.key,
                |_, v| matches!(v, DashEntry::Active { id: cur, .. } if *cur == id),
            );
            return false;
        }

        let mut to_drop = Vec::new();
        let installed = {
            // Level 1 before Level 2.
            let mut ev_guard = core
                .evictor
                .as_ref()
                .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));

            // Confirm our active entry is still current before evicting.
            let still_active = core
                .map
                .get(&self.key)
                .is_some_and(|e| matches!(*e, DashEntry::Active { id: cur, .. } if cur == id));
            if !still_active {
                false
            } else {
                if let Some(ref mut ev) = ev_guard {
                    core.evict_for(ev, cost, &mut to_drop);
                }

                // Now acquire Level 2 write lock on `self.key` and swap
                // `Active` -> `Discardable` atomically.
                match core.map.entry(self.key.clone()) {
                    DashMapEntry::Occupied(mut occ) if matches!(occ.get(), DashEntry::Active { id: cur, .. } if *cur == id) =>
                    {
                        let handle_res = if let Some(ref mut ev) = ev_guard {
                            ev.on_insert_with(cost, || (self.key.clone(), id))
                        } else {
                            let mut dummy = Evictor::<(K, u64)>::new(Policy::NoEviction);
                            dummy.on_insert_with(cost, || unreachable!())
                        };
                        match handle_res {
                            Ok(handle) => {
                                core.stats_add(&shared);
                                occ.insert(DashEntry::Discardable {
                                    id,
                                    data: shared,
                                    handle,
                                });
                                true
                            }
                            Err(_) => {
                                occ.remove();
                                false
                            }
                        }
                    }
                    _ => false,
                }
            }
        };
        drop(to_drop);
        installed
    }
}

struct DashTable<K, S, B: Backend> {
    core: Arc<DashCore<K, S, B>>,
}

impl<K, Q, S, B> MapBackend<Q, B> for DashTable<K, S, B>
where
    K: Borrow<Q> + Eq + Hash + Clone + Send + Sync + 'static,
    Q: Eq + Hash + ToOwned<Owned = K> + ?Sized,
    S: BuildHasher + Clone + Send + Sync + 'static,
    B: Backend + 'static,
{
    type Sealer = DashSealer<K, S, B>;

    fn lookup_or_start(&self, key: &Q) -> LookupOutcome<B, Self::Sealer> {
        // Fast path: shared shard read lock, zero key clone!
        if let Some(existing) = self.core.map.get(key) {
            match existing.value() {
                DashEntry::Discardable { id, data, handle } => {
                    return LookupOutcome::Discardable {
                        id: *id,
                        handle: *handle,
                        data: Arc::clone(data),
                    };
                }
                DashEntry::Active { entry, .. } => {
                    return LookupOutcome::Active(Arc::clone(entry));
                }
                DashEntry::Drained => {}
            }
        }

        // Slow path: exclusive shard write lock to start a new flight.
        match self.core.map.entry(key.to_owned()) {
            DashMapEntry::Occupied(occ) => match occ.get() {
                DashEntry::Discardable { id, data, handle } => LookupOutcome::Discardable {
                    id: *id,
                    handle: *handle,
                    data: Arc::clone(data),
                },
                DashEntry::Active { entry, .. } => LookupOutcome::Active(Arc::clone(entry)),
                DashEntry::Drained => unreachable!("Drained is never observable outside clear"),
            },
            DashMapEntry::Vacant(vac) => {
                let id = self.core.alloc_id();
                let sealer = DashSealer {
                    core: Arc::downgrade(&self.core),
                    key: vac.key().clone(),
                };
                let (entry, producer_guard) = ActiveEntry::new(id, sealer);
                vac.insert(DashEntry::Active { id, entry });
                LookupOutcome::Produce(producer_guard)
            }
        }
    }

    fn lookup_read(&self, key: &Q) -> ReadLookup<B, Self::Sealer> {
        match self.core.map.get(key) {
            None => ReadLookup::Miss,
            Some(entry) => match entry.value() {
                DashEntry::Discardable { id, data, handle } => ReadLookup::Discardable {
                    id: *id,
                    handle: *handle,
                    data: Arc::clone(data),
                },
                DashEntry::Active { entry, .. } => ReadLookup::Active(Arc::clone(entry)),
                DashEntry::Drained => ReadLookup::Miss,
            },
        }
    }

    fn record_hit(&self, _key: &Q, id: u64, handle: Handle) {
        if let Some(ref ev_mutex) = self.core.evictor {
            let mut ev = ev_mutex.lock().unwrap_or_else(|e| e.into_inner());
            ev.on_hit_if(handle, |&(_, cur)| cur == id);
        }
    }

    fn remove_reclaimed(&self, key: &Q, id: u64) {
        let removed = {
            // Level 1 before Level 2.
            let mut ev_guard = self
                .core
                .evictor
                .as_ref()
                .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
            match self.core.map.remove_if(key, |_, v| v.id() == id) {
                Some((_, DashEntry::Discardable { data, handle, .. })) => {
                    self.core.stats_sub(&data);
                    if let Some(ref mut ev) = ev_guard {
                        ev.on_remove(handle);
                    }
                    Some(data)
                }
                _ => None,
            }
        };
        drop(removed);
    }
}

/// Sharded concurrent, OS-reclaimable byte-slice cache backed by
/// [`dashmap::DashMap`].
///
/// Requires the optional `dashmap` Cargo feature. Under [`Policy::NoEviction`],
/// all operations run without any global lock (using only `DashMap` shard
/// locks and atomic counters). Under [`Policy::Sieve`] and [`Policy::Lru`],
/// eviction coordinates via a strict lock hierarchy while keeping all data
/// production, copying, sentinel scanning, OS advising/unmapping, waiting, and
/// user callbacks completely outside all locks.
pub struct DashCache<K, S = RandomState, B: Backend = DefaultBackend> {
    table: DashTable<K, S, B>,
}

impl<K, S, B: Backend> fmt::Debug for DashCache<K, S, B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("concurrent::DashCache")
            .field("policy", &self.table.core.policy)
            .field("len", &self.table.core.entries.load(Ordering::Relaxed))
            .field(
                "logical_bytes",
                &self.table.core.logical_bytes.load(Ordering::Relaxed),
            )
            .field(
                "mapped_bytes",
                &self.table.core.mapped_bytes.load(Ordering::Relaxed),
            )
            .finish()
    }
}

impl<K: Eq + Hash, B: Backend> DashCache<K, RandomState, B> {
    /// Creates an empty sharded concurrent cache governed by `policy`.
    pub fn new(policy: Policy) -> Self {
        Self::with_hasher(policy, RandomState::new())
    }

    /// Creates an empty sharded concurrent cache governed by `policy` with
    /// preallocated capacity for at least `capacity` entries.
    pub fn with_capacity(policy: Policy, capacity: usize) -> Self {
        Self::with_capacity_and_hasher(policy, capacity, RandomState::new())
    }
}

impl<K: Eq + Hash, S: BuildHasher + Clone, B: Backend> DashCache<K, S, B> {
    /// Creates an empty sharded concurrent cache using `hash_builder`.
    pub fn with_hasher(policy: Policy, hash_builder: S) -> Self {
        Self {
            table: DashTable {
                core: Arc::new(DashCore::new(DashMap::with_hasher(hash_builder), policy)),
            },
        }
    }

    /// Creates an empty sharded concurrent cache with preallocated capacity
    /// and `hash_builder`.
    pub fn with_capacity_and_hasher(policy: Policy, capacity: usize, hash_builder: S) -> Self {
        Self {
            table: DashTable {
                core: Arc::new(DashCore::new(
                    DashMap::with_capacity_and_hasher(capacity, hash_builder),
                    policy,
                )),
            },
        }
    }

    /// Creates an empty sharded concurrent cache with explicit capacity,
    /// `hash_builder`, and power-of-two `shard_amount`.
    pub fn with_capacity_and_hasher_and_shard_amount(
        policy: Policy,
        capacity: usize,
        hash_builder: S,
        shard_amount: usize,
    ) -> Self {
        Self {
            table: DashTable {
                core: Arc::new(DashCore::new(
                    DashMap::with_capacity_and_hasher_and_shard_amount(
                        capacity,
                        hash_builder,
                        shard_amount,
                    ),
                    policy,
                )),
            },
        }
    }
}

impl<K, S, B: Backend> DashCache<K, S, B> {
    /// Returns a zero-cost synchronous view implementing only [`SyncCache`].
    pub fn blocking(&self) -> blocking::View<'_, Self> {
        blocking::View(self)
    }

    /// Returns a zero-cost asynchronous view implementing only [`AsyncCache`].
    pub fn asynchronous(&self) -> asynchronous::View<'_, Self> {
        asynchronous::View(self)
    }

    /// Returns the active [`Policy`].
    pub fn policy(&self) -> Policy {
        self.table.core.policy
    }

    /// Returns the number of sealed entries currently tracked in metadata.
    pub fn len(&self) -> usize {
        self.table.core.entries.load(Ordering::Relaxed)
    }

    /// Returns `true` if no sealed entries are currently tracked in metadata.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the sum of logical byte lengths across tracked entries.
    pub fn logical_bytes(&self) -> usize {
        self.table.core.logical_bytes.load(Ordering::Relaxed)
    }

    /// Returns the sum of OS-mapped discardable bytes across tracked entries.
    pub fn mapped_bytes(&self) -> usize {
        self.table.core.mapped_bytes.load(Ordering::Relaxed)
    }

    /// Allocates a temporarily non-discardable [`PinnedBuf`] compatible with
    /// this cache's backend.
    pub fn alloc_buf(&self, len: usize) -> io::Result<PinnedBuf<B>> {
        PinnedBuf::new(len)
    }
}

impl<K, S, B> DashCache<K, S, B>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    S: BuildHasher + Clone + Send + Sync + 'static,
    B: Backend + 'static,
{
    /// Removes all entries and unmaps their discardable memory outside all
    /// locks.
    pub fn clear(&self) {
        self.table.core.clear();
    }

    /// Returns `true` if `key` currently has a sealed entry in metadata.
    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.table
            .core
            .map
            .get(key)
            .is_some_and(|e| matches!(*e, DashEntry::Discardable { .. }))
    }

    /// Returns the logical byte length of the sealed entry for `key`, if any.
    pub fn slice_len<Q>(&self, key: &Q) -> Option<usize>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let entry = self.table.core.map.get(key)?;
        match entry.value() {
            DashEntry::Discardable { data, .. } => Some(data.len()),
            _ => None,
        }
    }

    /// Removes `key` from the cache (and detaches any in-flight production),
    /// returning `true` if a sealed entry was removed.
    pub fn remove<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.table.core.remove_key(key)
    }

    /// Copies `data` into discardable memory under `key`, replacing any
    /// existing entry.
    ///
    /// The key is borrowed, and the cache stores its own copy of it.
    pub fn insert<Q>(&self, key: &Q, data: &[u8]) -> io::Result<bool>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ToOwned<Owned = K> + ?Sized,
    {
        let key = key.to_owned();
        self.table
            .core
            .insert_using(key, data.len(), || B::new(data).map(B::into_shared))
    }

    /// Seals `buf` into discardable memory and installs it under `key`,
    /// replacing any existing entry.
    ///
    /// The key is borrowed, and the cache stores its own copy of it.
    pub fn insert_pinned<Q>(&self, key: &Q, buf: PinnedBuf<B>) -> io::Result<bool>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ToOwned<Owned = K> + ?Sized,
    {
        self.table.core.insert_pinned(key.to_owned(), buf)
    }

    #[cfg(test)]
    pub(crate) fn force_discard<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let data = self.table.core.map.get(key).and_then(|e| match e.value() {
            DashEntry::Discardable { data, .. } => Some(Arc::clone(data)),
            _ => None,
        });
        if let Some(d) = data {
            d.force_discard_shared();
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    pub(crate) fn check_invariants(&self) {
        self.table.core.check_invariants();
    }
}

impl<K, S, B> ConcurrentCache for DashCache<K, S, B>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    S: BuildHasher + Clone + Send + Sync + 'static,
    B: Backend + 'static,
{
    type Backend = B;

    fn policy(&self) -> Policy {
        DashCache::policy(self)
    }

    fn len(&self) -> usize {
        DashCache::len(self)
    }

    fn logical_bytes(&self) -> usize {
        DashCache::logical_bytes(self)
    }

    fn mapped_bytes(&self) -> usize {
        DashCache::mapped_bytes(self)
    }

    fn clear(&self) {
        DashCache::clear(self);
    }
}

impl<K, Q, S, B> KeyedCache<Q> for DashCache<K, S, B>
where
    K: Borrow<Q> + Eq + Hash + Clone + Send + Sync + 'static,
    Q: Eq + Hash + ToOwned<Owned = K> + ?Sized,
    S: BuildHasher + Clone + Send + Sync + 'static,
    B: Backend + 'static,
{
    fn contains_key(&self, key: &Q) -> bool {
        DashCache::contains_key(self, key)
    }

    fn slice_len(&self, key: &Q) -> Option<usize> {
        DashCache::slice_len(self, key)
    }

    fn remove(&self, key: &Q) -> bool {
        DashCache::remove(self, key)
    }

    fn insert(&self, key: &Q, data: &[u8]) -> io::Result<bool> {
        DashCache::insert(self, key, data)
    }

    fn insert_pinned(&self, key: &Q, buf: PinnedBuf<Self::Backend>) -> io::Result<bool> {
        DashCache::insert_pinned(self, key, buf)
    }
}

impl<K, Q, S, B> SyncCache<Q> for DashCache<K, S, B>
where
    K: Borrow<Q> + Eq + Hash + Clone + Send + Sync + 'static,
    Q: Eq + Hash + ToOwned<Owned = K> + ?Sized,
    S: BuildHasher + Clone + Send + Sync + 'static,
    B: Backend + 'static,
{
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
        run_sync(&self.table, key, produce, use_data, alloc_buf)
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
        run_range_sync(&self.table, key, offset, dst, produce)
    }

    fn get(&self, key: &Q) -> Option<Vec<u8>> {
        get_sync(&self.table, key)
    }

    fn get_into(&self, key: &Q, dst: &mut Vec<u8>) -> bool {
        get_into_sync(&self.table, key, dst)
    }

    fn get_range<Rg>(&self, key: &Q, range: Rg) -> Result<Option<Vec<u8>>, OutOfBounds>
    where
        Rg: RangeBounds<usize>,
    {
        get_range_sync(&self.table, key, range)
    }

    fn get_range_into(&self, key: &Q, offset: usize, dst: &mut [u8]) -> Result<bool, OutOfBounds> {
        get_range_into_sync(&self.table, key, offset, dst)
    }
}

impl<K, Q, S, B> AsyncCache<Q> for DashCache<K, S, B>
where
    K: Borrow<Q> + Eq + Hash + Clone + Send + Sync + 'static,
    Q: Eq + Hash + ToOwned<Owned = K> + Sync + ?Sized,
    S: BuildHasher + Clone + Send + Sync + 'static,
    B: Backend + 'static,
{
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
        run_async(&self.table, key, produce, use_data, alloc_buf)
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
        run_range_async(&self.table, key, offset, dst, produce)
    }

    fn get(&self, key: &Q) -> impl Future<Output = Option<Vec<u8>>> + Send {
        get_async(&self.table, key)
    }

    fn get_into(&self, key: &Q, dst: &mut Vec<u8>) -> impl Future<Output = bool> + Send {
        get_into_async(&self.table, key, dst)
    }

    fn get_range<Rg>(
        &self,
        key: &Q,
        range: Rg,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, OutOfBounds>> + Send
    where
        Rg: RangeBounds<usize> + Send,
    {
        get_range_async(&self.table, key, range)
    }

    fn get_range_into(
        &self,
        key: &Q,
        offset: usize,
        dst: &mut [u8],
    ) -> impl Future<Output = Result<bool, OutOfBounds>> + Send {
        get_range_into_async(&self.table, key, offset, dst)
    }
}

#[cfg(test)]
mod tests {
    use std::hash::{BuildHasherDefault, DefaultHasher};
    use std::sync::Arc;
    use std::thread;

    use super::*;
    use crate::Limits;

    #[test]
    fn dash_cache_single_shard_recursion_does_not_deadlock() {
        // Force ALL keys onto 2 shards with a tiny deterministic hasher so
        // recursive lookups reliably hit the exact same DashMap shard!
        let cache = DashCache::<u32, BuildHasherDefault<DefaultHasher>>::
            with_capacity_and_hasher_and_shard_amount(
                Policy::Sieve(Limits::entries(16)),
                8,
                BuildHasherDefault::default(),
                2,
            );

        let val = cache
            .blocking()
            .get_or_try_insert(
                &0,
                |alloc| {
                    let parent = cache.blocking().get_or_try_insert(
                        &1,
                        |alloc| {
                            let root = cache.blocking().get_or_try_insert(
                                &2,
                                |alloc| alloc.from_slice(b"root-data"),
                                |s| Ok::<_, io::Error>(s.to_vec()),
                            )?;
                            alloc.from_slice(&root)
                        },
                        |s| Ok::<_, io::Error>(s.to_vec()),
                    )?;
                    alloc.from_slice(&parent)
                },
                |s| Ok::<_, io::Error>(s.to_vec()),
            )
            .unwrap();
        assert_eq!(val, b"root-data");
        assert_eq!(cache.len(), 3);
        cache.check_invariants();
    }

    #[test]
    fn dash_cache_stress_eviction_reclamation_and_parallel_reads() {
        for policy in [
            Policy::NoEviction,
            Policy::Sieve(Limits::entries(8)),
            Policy::Lru(Limits::entries(8)),
        ] {
            let cache = Arc::new(DashCache::<u32>::new(policy));
            thread::scope(|s| {
                for tid in 0..6u32 {
                    let c = Arc::clone(&cache);
                    s.spawn(move || {
                        for iter in 0..40u32 {
                            let key = (tid * 7 + iter) % 16;
                            let expected = vec![(key as u8).wrapping_add(1); 128];
                            let got = c
                                .blocking()
                                .get_or_insert(
                                    &key,
                                    |alloc| alloc.from_slice(&expected),
                                    |slice| slice.to_vec(),
                                )
                                .unwrap();
                            assert_eq!(got, expected);

                            if iter % 11 == 0 {
                                let _ = c.force_discard(&key);
                            }
                            if iter % 13 == 0 {
                                let _ = c.blocking().get(&key);
                            }
                            if iter % 17 == 0 {
                                let _ = c.remove(&key);
                            }
                        }
                    });
                }
            });
            cache.check_invariants();
            cache.clear();
            assert!(cache.is_empty());
            assert_eq!(cache.logical_bytes(), 0);
            assert_eq!(cache.mapped_bytes(), 0);
            cache.check_invariants();
        }
    }

    #[test]
    fn dash_cache_supports_async_trait_and_views() {
        let cache = Arc::new(DashCache::<String>::new(Policy::Lru(Limits::entries(4))));
        let slice = crate::concurrent::tests::block_on(
            cache
                .asynchronous()
                .get_or_try_fetch(&"k".to_string(), |alloc| async move {
                    alloc.from_slice(b"dash-async")
                }),
        )
        .unwrap();
        assert_eq!(&*slice, b"dash-async");
        drop(slice);

        assert!((*cache).contains_key("k"));
        assert!(cache.contains_key(&"k".to_string()));
        assert_eq!((*cache).slice_len("k"), Some(10));
        assert_eq!(cache.slice_len(&"k".to_string()), Some(10));
        assert!(cache.force_discard("k"));
        assert_eq!(
            crate::concurrent::tests::block_on(cache.asynchronous().get("k")),
            None
        );
        assert!(cache.is_empty());
        cache.check_invariants();
    }

    #[test]
    fn dash_engine_looks_keys_up_by_a_borrowed_form() {
        // The single-flight engine is asked for `String` keys by `&str`. A
        // miss makes one owned key for the shard and clones it for the
        // sealer.
        let cache = DashCache::<String>::new(Policy::Sieve(Limits::entries(4)));
        let mut dst = [0u8; 3];
        let produced: Result<(), RangeError<io::Error>> =
            run_range_sync(&cache.table, "name", 1, &mut dst, |alloc| {
                alloc.from_slice(b"abcde")
            });
        produced.unwrap();
        assert_eq!(&dst, b"bcd");
        assert_eq!(
            get_sync(&cache.table, "name").as_deref(),
            Some(&b"abcde"[..])
        );
        assert_eq!(get_sync(&cache.table, "other"), None);
        assert_eq!(cache.slice_len("name"), Some(5));

        assert!(cache.force_discard("name"));
        assert_eq!(get_sync(&cache.table, "name"), None);
        assert!(cache.is_empty());
        cache.check_invariants();
    }

    #[test]
    fn dash_cache_inserts_borrow_the_key_in_any_borrowed_form() {
        // The inherent methods take any borrowed form of the key, and so do
        // the trait methods, which an `Arc` and the views resolve to.
        let cache = Arc::new(DashCache::<String>::new(Policy::Lru(Limits::entries(4))));
        let key = String::from("by-ref");
        assert!((*cache).insert("direct", b"dash-direct").unwrap());
        assert!(cache.insert(&key, b"dash-by-ref").unwrap());
        let pinned = PinnedBuf::from_slice(b"dash-pinned").unwrap();
        assert!(cache.insert_pinned("pinned", pinned).unwrap());
        assert!(
            cache
                .blocking()
                .try_insert_with("by-ref", |alloc| alloc.from_slice(b"dash-replaced"))
                .unwrap()
        );

        assert_eq!((*cache).slice_len("direct"), Some(11));
        assert_eq!(cache.slice_len("pinned"), Some(11));
        assert_eq!(
            cache.blocking().get(&key).as_deref(),
            Some(b"dash-replaced".as_slice())
        );
        assert_eq!(cache.len(), 3);
        cache.check_invariants();
    }

    #[test]
    fn dash_cache_implements_the_sibling_traits_for_borrowed_key_forms() {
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

        let cache = DashCache::<String>::new(Policy::Sieve(Limits::entries(4)));
        assert_eq!(load(&cache, "sync").unwrap(), b"sync");
        let loaded = crate::concurrent::tests::block_on(load_async(&cache, "async"));
        assert_eq!(loaded.unwrap(), b"async");

        // The views take a `&String` and a `&str` alike.
        let owned = String::from("sync");
        let (sync, asynchronous) = (cache.blocking(), cache.asynchronous());
        assert_eq!(sync.get(&owned).as_deref(), Some(&b"sync"[..]));
        assert_eq!(sync.get("async").as_deref(), Some(&b"async"[..]));
        let mut part = [0u8; 2];
        let read = asynchronous.get_range_into("async", 3, &mut part);
        assert_eq!(crate::concurrent::tests::block_on(read), Ok(true));
        assert_eq!(&part, b"nc");
        assert!(sync.remove("sync") && sync.remove(&String::from("async")));
        assert!(cache.is_empty());
        cache.check_invariants();
    }

    #[test]
    fn dash_cache_range_reads_produce_once_and_recover_from_reclamation() {
        let cache = DashCache::<String>::new(Policy::Sieve(Limits::entries(4)));
        let key = String::from("solid");
        let payload: Vec<u8> = (0..10_000usize).map(|i| (i % 251) as u8).collect();
        let mut dst = [0u8; 8];

        cache
            .blocking()
            .get_range_into_or_insert(&key, 9_000, &mut dst, |alloc| alloc.from_slice(&payload))
            .unwrap();
        assert_eq!(dst, payload[9_000..9_008]);
        crate::concurrent::tests::block_on(cache.asynchronous().get_range_into_or_insert(
            &key,
            100,
            &mut dst,
            |_| async move { unreachable!("cached") },
        ))
        .unwrap();
        assert_eq!(dst, payload[100..108]);

        // The read notices reclaimed memory and produces the slice again.
        assert!(cache.force_discard("solid"));
        let mut produced = false;
        cache
            .blocking()
            .get_range_into_or_insert(&key, 5_000, &mut dst, |alloc| {
                produced = true;
                alloc.from_slice(&payload)
            })
            .unwrap();
        assert!(produced);
        assert_eq!(dst, payload[5_000..5_008]);
        assert_eq!(cache.len(), 1);
        cache.check_invariants();
    }
}
