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

//! Mutex-metadata concurrent [`HashCache`] and [`BTreeCache`] implementations.
//!
//! Only brief metadata operations run under the internal `Mutex`; all data
//! generation, copying, sentinel scanning, OS advising/unmapping, user
//! callbacks, and waiting occur completely outside the lock.

#![forbid(unsafe_code)]

use std::borrow::Borrow;
use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::future::Future;
use std::hash::{BuildHasher, Hash};
use std::io;
use std::marker::PhantomData;
use std::ops::RangeBounds;
use std::sync::{Arc, Mutex, Weak};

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

/// Stored map value: either an in-flight/pinned entry or a sealed
/// discardable entry.
enum MapEntry<B: Backend, S> {
    Active {
        id: u64,
        entry: Arc<ActiveEntry<B, S>>,
    },
    Discardable {
        id: u64,
        data: Arc<B::Shared>,
        handle: Handle,
    },
}

impl<B: Backend, S> MapEntry<B, S> {
    fn id(&self) -> u64 {
        match self {
            Self::Active { id, .. } | Self::Discardable { id, .. } => *id,
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct Stats {
    entries: usize,
    logical_bytes: usize,
    mapped_bytes: usize,
}

impl Stats {
    fn add<S: SharedStorage>(&mut self, data: &S) {
        self.entries += 1;
        self.logical_bytes += data.len();
        self.mapped_bytes += data.mapped_len();
    }

    fn sub<S: SharedStorage>(&mut self, data: &S) {
        self.entries -= 1;
        self.logical_bytes -= data.len();
        self.mapped_bytes -= data.mapped_len();
    }

    fn clear(&mut self) {
        self.entries = 0;
        self.logical_bytes = 0;
        self.mapped_bytes = 0;
    }
}

/// Type-level map constructor so [`MapState`] can embed an inline
/// [`MapSealer`] inside [`ActiveEntry`] without boxing or trait bounds on
/// [`HashCache`] / [`BTreeCache`] struct definitions.
trait MapFamily<K> {
    type Map<V>;
}

struct HashFamily<S>(PhantomData<fn() -> S>);

impl<K, S> MapFamily<K> for HashFamily<S> {
    type Map<V> = HashMap<K, V, S>;
}

struct BTreeFamily;

impl<K> MapFamily<K> for BTreeFamily {
    type Map<V> = BTreeMap<K, V>;
}

/// Lookups in a `HashMap` or `BTreeMap` by `Q`: the key type of the map or a
/// borrowed form of it. The bounds on `Q` differ between the two maps, so
/// they live in the implementations.
trait KeyLookup<Q: ?Sized, B: Backend, Sealer> {
    fn get(&self, key: &Q) -> Option<&MapEntry<B, Sealer>>;
    fn remove(&mut self, key: &Q) -> Option<MapEntry<B, Sealer>>;
}

/// Internal map abstraction shared by `HashMap` and `BTreeMap` concurrent
/// caches.
trait KeyMap<K, B: Backend, Sealer>: KeyLookup<K, B, Sealer> + Send + 'static {
    fn insert(&mut self, key: K, value: MapEntry<B, Sealer>) -> Option<MapEntry<B, Sealer>>;
    fn drain_shared(&mut self) -> Vec<Arc<B::Shared>>;
    #[cfg(test)]
    fn visit_discardable(&self, f: &mut dyn FnMut(&Arc<B::Shared>));
}

impl<K, Q, S, B, Sealer> KeyLookup<Q, B, Sealer> for HashMap<K, MapEntry<B, Sealer>, S>
where
    K: Borrow<Q> + Eq + Hash,
    Q: Eq + Hash + ?Sized,
    S: BuildHasher,
    B: Backend,
{
    fn get(&self, key: &Q) -> Option<&MapEntry<B, Sealer>> {
        HashMap::get(self, key)
    }

    fn remove(&mut self, key: &Q) -> Option<MapEntry<B, Sealer>> {
        HashMap::remove(self, key)
    }
}

impl<K, S, B, Sealer> KeyMap<K, B, Sealer> for HashMap<K, MapEntry<B, Sealer>, S>
where
    K: Eq + Hash + Send + 'static,
    S: BuildHasher + Send + 'static,
    B: Backend + 'static,
    Sealer: Send + Sync + 'static,
{
    fn insert(&mut self, key: K, value: MapEntry<B, Sealer>) -> Option<MapEntry<B, Sealer>> {
        HashMap::insert(self, key, value)
    }

    fn drain_shared(&mut self) -> Vec<Arc<B::Shared>> {
        self.drain()
            .filter_map(|(_, entry)| match entry {
                MapEntry::Discardable { data, .. } => Some(data),
                MapEntry::Active { .. } => None,
            })
            .collect()
    }

    #[cfg(test)]
    fn visit_discardable(&self, f: &mut dyn FnMut(&Arc<B::Shared>)) {
        for entry in self.values() {
            if let MapEntry::Discardable { data, .. } = entry {
                f(data);
            }
        }
    }
}

impl<K, Q, B, Sealer> KeyLookup<Q, B, Sealer> for BTreeMap<K, MapEntry<B, Sealer>>
where
    K: Borrow<Q> + Ord,
    Q: Ord + ?Sized,
    B: Backend,
{
    fn get(&self, key: &Q) -> Option<&MapEntry<B, Sealer>> {
        BTreeMap::get(self, key)
    }

    fn remove(&mut self, key: &Q) -> Option<MapEntry<B, Sealer>> {
        BTreeMap::remove(self, key)
    }
}

impl<K, B, Sealer> KeyMap<K, B, Sealer> for BTreeMap<K, MapEntry<B, Sealer>>
where
    K: Ord + Send + 'static,
    B: Backend + 'static,
    Sealer: Send + Sync + 'static,
{
    fn insert(&mut self, key: K, value: MapEntry<B, Sealer>) -> Option<MapEntry<B, Sealer>> {
        BTreeMap::insert(self, key, value)
    }

    fn drain_shared(&mut self) -> Vec<Arc<B::Shared>> {
        let old = std::mem::take(self);
        old.into_values()
            .filter_map(|entry| match entry {
                MapEntry::Discardable { data, .. } => Some(data),
                MapEntry::Active { .. } => None,
            })
            .collect()
    }

    #[cfg(test)]
    fn visit_discardable(&self, f: &mut dyn FnMut(&Arc<B::Shared>)) {
        for entry in self.values() {
            if let MapEntry::Discardable { data, .. } = entry {
                f(data);
            }
        }
    }
}

struct MapSealer<F: MapFamily<K>, K, B: Backend> {
    state: Weak<Mutex<MapState<F, K, B>>>,
    key: K,
}

struct MapState<F: MapFamily<K>, K, B: Backend> {
    map: F::Map<MapEntry<B, MapSealer<F, K, B>>>,
    evictor: Evictor<(K, u64)>,
    stats: Stats,
    next_id: u64,
}

impl<F: MapFamily<K>, K, B: Backend> MapState<F, K, B> {
    fn new(map: F::Map<MapEntry<B, MapSealer<F, K, B>>>, policy: Policy) -> Self {
        Self {
            map,
            evictor: Evictor::new(policy),
            stats: Stats::default(),
            next_id: 1,
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    fn unlink_discardable(
        &mut self,
        entry: MapEntry<B, MapSealer<F, K, B>>,
    ) -> Option<Arc<B::Shared>> {
        match entry {
            MapEntry::Discardable { data, handle, .. } => {
                self.stats.sub(&*data);
                self.evictor.on_remove(handle);
                Some(data)
            }
            MapEntry::Active { .. } => None,
        }
    }
}

impl<F, K, B> MapState<F, K, B>
where
    F: MapFamily<K>,
    F::Map<MapEntry<B, MapSealer<F, K, B>>>: KeyMap<K, B, MapSealer<F, K, B>>,
    K: Clone + Send + Sync + 'static,
    B: Backend + 'static,
{
    fn evict_for(&mut self, cost: usize, to_drop: &mut Vec<Arc<B::Shared>>) {
        while self.evictor.needs_eviction(cost) {
            let Some((victim_key, victim_id)) = self.evictor.evict_one() else {
                break;
            };
            let matches = self
                .map
                .get(&victim_key)
                .is_some_and(|e| matches!(e, MapEntry::Discardable { id, .. } if *id == victim_id));
            if matches
                && let Some(MapEntry::Discardable { data, .. }) = self.map.remove(&victim_key)
            {
                self.stats.sub(&*data);
                to_drop.push(data);
            }
        }
    }

    #[cfg(test)]
    fn check_invariants(&self) {
        self.evictor.check_invariants();
        let mut count = 0usize;
        let mut logical = 0usize;
        let mut mapped = 0usize;
        self.map.visit_discardable(&mut |data| {
            count += 1;
            logical += data.len();
            mapped += data.mapped_len();
        });
        assert_eq!(self.stats.entries, count);
        assert_eq!(self.stats.logical_bytes, logical);
        assert_eq!(self.stats.mapped_bytes, mapped);
    }
}

impl<F, K, B> SealTarget<B> for MapSealer<F, K, B>
where
    F: MapFamily<K> + Send + Sync + 'static,
    F::Map<MapEntry<B, Self>>: KeyMap<K, B, Self>,
    K: Clone + Send + Sync + 'static,
    B: Backend + 'static,
{
    fn detach_active(&self, id: u64) {
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        let is_same = guard
            .map
            .get(&self.key)
            .is_some_and(|e| matches!(e, MapEntry::Active { id: cur, .. } if *cur == id));
        if is_same {
            let _ = guard.map.remove(&self.key);
        }
    }

    fn prepare_seal(&self, id: u64, cost: usize) -> bool {
        let Some(state) = self.state.upgrade() else {
            return false;
        };
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        let is_same = guard
            .map
            .get(&self.key)
            .is_some_and(|e| matches!(e, MapEntry::Active { id: cur, .. } if *cur == id));
        if !is_same {
            return false;
        }
        if !guard.evictor.can_fit(cost) {
            let _ = guard.map.remove(&self.key);
            return false;
        }
        true
    }

    fn install_sealed(&self, id: u64, shared: Arc<B::Shared>) -> bool {
        let Some(state) = self.state.upgrade() else {
            return false;
        };
        let mut to_drop = Vec::new();
        let installed = {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let is_same = guard
                .map
                .get(&self.key)
                .is_some_and(|e| matches!(e, MapEntry::Active { id: cur, .. } if *cur == id));
            if !is_same {
                false
            } else {
                let cost = entry_cost(shared.mapped_len());
                if !guard.evictor.can_fit(cost) {
                    let _ = guard.map.remove(&self.key);
                    false
                } else {
                    guard.evict_for(cost, &mut to_drop);
                    match guard
                        .evictor
                        .on_insert_with(cost, || (self.key.clone(), id))
                    {
                        Ok(handle) => {
                            guard.stats.add(&*shared);
                            let _ = guard.map.insert(
                                self.key.clone(),
                                MapEntry::Discardable {
                                    id,
                                    data: shared,
                                    handle,
                                },
                            );
                            true
                        }
                        Err(_) => {
                            let _ = guard.map.remove(&self.key);
                            false
                        }
                    }
                }
            }
        };
        // Drop any evicted mappings outside the metadata mutex.
        drop(to_drop);
        installed
    }
}

struct MapCore<F: MapFamily<K>, K, B: Backend> {
    state: Arc<Mutex<MapState<F, K, B>>>,
}

impl<F: MapFamily<K>, K, B: Backend> MapCore<F, K, B> {
    fn new(map: F::Map<MapEntry<B, MapSealer<F, K, B>>>, policy: Policy) -> Self {
        Self {
            state: Arc::new(Mutex::new(MapState::new(map, policy))),
        }
    }

    fn policy(&self) -> Policy {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .evictor
            .policy()
    }

    fn len(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stats
            .entries
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn logical_bytes(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stats
            .logical_bytes
    }

    fn mapped_bytes(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stats
            .mapped_bytes
    }
}

impl<F, K, B> MapCore<F, K, B>
where
    F: MapFamily<K>,
    F::Map<MapEntry<B, MapSealer<F, K, B>>>: KeyMap<K, B, MapSealer<F, K, B>>,
    K: Clone + Send + Sync + 'static,
    B: Backend + 'static,
{
    fn clear(&self) {
        let to_drop = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let dropped = guard.map.drain_shared();
            guard.evictor.clear();
            guard.stats.clear();
            dropped
        };
        // Unmap outside the metadata mutex.
        drop(to_drop);
    }

    fn insert_using(
        &self,
        key: K,
        len: usize,
        build: impl FnOnce() -> io::Result<B::Shared>,
    ) -> io::Result<bool> {
        let mapped_len = B::mapped_len_for(len)?;
        let cost = entry_cost(mapped_len);

        // Remove any existing entry first and check policy fit under a brief
        // lock; drop the removed mapping before allocating the replacement.
        let old_data = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let old = guard
                .map
                .remove(&key)
                .and_then(|e| guard.unlink_discardable(e));
            if !guard.evictor.can_fit(cost) {
                drop(guard);
                drop(old);
                return Ok(false);
            }
            old
        };
        drop(old_data);

        // Allocate, populate, scan sentinels, and advise outside all locks.
        let shared = Arc::new(build()?);

        // Install under a brief lock, collecting evicted/replaced entries to
        // drop after unlocking.
        let mut to_drop = Vec::new();
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = guard
                .map
                .remove(&key)
                .and_then(|e| guard.unlink_discardable(e))
            {
                to_drop.push(prev);
            }
            guard.evict_for(cost, &mut to_drop);
            let id = guard.alloc_id();
            let handle = guard.evictor.on_insert_with(cost, || (key.clone(), id))?;
            guard.stats.add(&*shared);
            let _ = guard.map.insert(
                key,
                MapEntry::Discardable {
                    id,
                    data: shared,
                    handle,
                },
            );
        }
        drop(to_drop);
        Ok(true)
    }

    fn insert_pinned(&self, key: K, buf: PinnedBuf<B>) -> io::Result<bool> {
        let cost = entry_cost(buf.mapped_len());
        let old_data = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let old = guard
                .map
                .remove(&key)
                .and_then(|e| guard.unlink_discardable(e));
            if !guard.evictor.can_fit(cost) {
                drop(guard);
                drop(old);
                drop(buf);
                return Ok(false);
            }
            old
        };
        drop(old_data);

        let shared = Arc::new(buf.into_inner().into_shared()?);

        let mut to_drop = Vec::new();
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = guard
                .map
                .remove(&key)
                .and_then(|e| guard.unlink_discardable(e))
            {
                to_drop.push(prev);
            }
            guard.evict_for(cost, &mut to_drop);
            let id = guard.alloc_id();
            let handle = guard.evictor.on_insert_with(cost, || (key.clone(), id))?;
            guard.stats.add(&*shared);
            let _ = guard.map.insert(
                key,
                MapEntry::Discardable {
                    id,
                    data: shared,
                    handle,
                },
            );
        }
        drop(to_drop);
        Ok(true)
    }
}

impl<F, K, Q, B> MapBackend<Q, B> for MapCore<F, K, B>
where
    F: MapFamily<K> + Send + Sync + 'static,
    F::Map<MapEntry<B, MapSealer<F, K, B>>>:
        KeyMap<K, B, MapSealer<F, K, B>> + KeyLookup<Q, B, MapSealer<F, K, B>>,
    K: Clone + Send + Sync + 'static,
    Q: ToOwned<Owned = K> + ?Sized,
    B: Backend + 'static,
{
    type Sealer = MapSealer<F, K, B>;

    fn lookup_or_start(&self, key: &Q) -> LookupOutcome<B, Self::Sealer> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.map.get(key) {
            return match existing {
                MapEntry::Discardable { id, data, handle } => LookupOutcome::Discardable {
                    id: *id,
                    handle: *handle,
                    data: Arc::clone(data),
                },
                MapEntry::Active { entry, .. } => LookupOutcome::Active(Arc::clone(entry)),
            };
        }
        let id = guard.alloc_id();
        let key = key.to_owned();
        let sealer = MapSealer {
            state: Arc::downgrade(&self.state),
            key: key.clone(),
        };
        let (entry, producer_guard) = ActiveEntry::new(id, sealer);
        let _ = guard.map.insert(key, MapEntry::Active { id, entry });
        LookupOutcome::Produce(producer_guard)
    }

    fn lookup_read(&self, key: &Q) -> ReadLookup<B, Self::Sealer> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match guard.map.get(key) {
            None => ReadLookup::Miss,
            Some(MapEntry::Discardable { id, data, handle }) => ReadLookup::Discardable {
                id: *id,
                handle: *handle,
                data: Arc::clone(data),
            },
            Some(MapEntry::Active { entry, .. }) => ReadLookup::Active(Arc::clone(entry)),
        }
    }

    fn record_hit(&self, _key: &Q, id: u64, handle: Handle) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.evictor.on_hit_if(handle, |&(_, cur)| cur == id);
    }

    fn remove_reclaimed(&self, key: &Q, id: u64) {
        let removed = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let matches = guard.map.get(key).is_some_and(|e| e.id() == id);
            if matches {
                guard
                    .map
                    .remove(key)
                    .and_then(|e| guard.unlink_discardable(e))
            } else {
                None
            }
        };
        drop(removed);
    }
}

/// Concurrent, OS-reclaimable byte-slice cache backed by [`HashMap`].
///
/// Supports both synchronous threads ([`SyncCache`] / [`Self::blocking`]) and
/// asynchronous tasks ([`AsyncCache`] / [`Self::asynchronous`]) concurrently
/// on the same cache instance. Metadata operations acquire a brief internal
/// mutex; all data production, copying, sentinel scanning, OS advising,
/// unmapping, waiting, and user callbacks run outside the lock.
pub struct HashCache<K, S = RandomState, B: Backend = DefaultBackend> {
    core: MapCore<HashFamily<S>, K, B>,
}

impl<K, S, B: Backend> fmt::Debug for HashCache<K, S, B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("concurrent::HashCache")
            .field("policy", &guard.evictor.policy())
            .field("len", &guard.stats.entries)
            .field("logical_bytes", &guard.stats.logical_bytes)
            .field("mapped_bytes", &guard.stats.mapped_bytes)
            .finish()
    }
}

impl<K, B: Backend> HashCache<K, RandomState, B> {
    /// Creates an empty concurrent hash cache governed by `policy`.
    pub fn new(policy: Policy) -> Self {
        Self::with_hasher(policy, RandomState::new())
    }

    /// Creates an empty concurrent hash cache governed by `policy` with
    /// preallocated capacity for at least `capacity` entries.
    pub fn with_capacity(policy: Policy, capacity: usize) -> Self {
        Self::with_capacity_and_hasher(policy, capacity, RandomState::new())
    }
}

impl<K, S, B: Backend> HashCache<K, S, B> {
    /// Creates an empty concurrent hash cache using `hash_builder`.
    pub fn with_hasher(policy: Policy, hash_builder: S) -> Self {
        Self {
            core: MapCore::new(HashMap::with_hasher(hash_builder), policy),
        }
    }

    /// Creates an empty concurrent hash cache with preallocated capacity and
    /// `hash_builder`.
    pub fn with_capacity_and_hasher(policy: Policy, capacity: usize, hash_builder: S) -> Self {
        Self {
            core: MapCore::new(
                HashMap::with_capacity_and_hasher(capacity, hash_builder),
                policy,
            ),
        }
    }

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
        self.core.policy()
    }

    /// Returns the number of sealed entries currently tracked in metadata.
    pub fn len(&self) -> usize {
        self.core.len()
    }

    /// Returns `true` if no sealed entries are currently tracked in metadata.
    pub fn is_empty(&self) -> bool {
        self.core.is_empty()
    }

    /// Returns the sum of logical byte lengths across tracked entries.
    pub fn logical_bytes(&self) -> usize {
        self.core.logical_bytes()
    }

    /// Returns the sum of OS-mapped discardable bytes across tracked entries.
    pub fn mapped_bytes(&self) -> usize {
        self.core.mapped_bytes()
    }

    /// Allocates a temporarily non-discardable [`PinnedBuf`] compatible with
    /// this cache's backend.
    pub fn alloc_buf(&self, len: usize) -> io::Result<PinnedBuf<B>> {
        PinnedBuf::new(len)
    }
}

impl<K, S, B> HashCache<K, S, B>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    S: BuildHasher + Send + Sync + 'static,
    B: Backend + 'static,
{
    /// Removes all entries and unmaps their discardable memory outside the
    /// metadata lock.
    pub fn clear(&self) {
        self.core.clear();
    }

    /// Returns `true` if `key` currently has a sealed entry in metadata.
    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let guard = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
        matches!(guard.map.get(key), Some(MapEntry::Discardable { .. }))
    }

    /// Returns the logical byte length of the sealed entry for `key`, if any.
    pub fn slice_len<Q>(&self, key: &Q) -> Option<usize>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let guard = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
        match guard.map.get(key) {
            Some(MapEntry::Discardable { data, .. }) => Some(data.len()),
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
        let removed = {
            let mut guard = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .map
                .remove(key)
                .and_then(|e| guard.unlink_discardable(e))
        };
        let had_sealed = removed.is_some();
        drop(removed);
        had_sealed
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
        self.core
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
        self.core.insert_pinned(key.to_owned(), buf)
    }

    #[cfg(test)]
    pub(crate) fn force_discard<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let data = {
            let guard = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
            match guard.map.get(key) {
                Some(MapEntry::Discardable { data, .. }) => Some(Arc::clone(data)),
                _ => None,
            }
        };
        if let Some(d) = data {
            d.force_discard_shared();
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    pub(crate) fn check_invariants(&self) {
        self.core
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .check_invariants();
    }

    #[cfg(test)]
    pub(crate) fn active_holders<Q>(&self, key: &Q) -> usize
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let active = {
            let guard = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
            match guard.map.get(key) {
                Some(MapEntry::Active { entry, .. }) => Some(Arc::clone(entry)),
                _ => None,
            }
        };
        active.map_or(0, |e| e.holders())
    }
}

#[cfg(test)]
impl<K, S> HashCache<K, S, crate::sys::Madvise>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    S: BuildHasher + Send + Sync + 'static,
{
    pub(crate) fn force_discard_page<Q>(&self, key: &Q, page_index: usize) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let data = {
            let guard = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
            match guard.map.get(key) {
                Some(MapEntry::Discardable { data, .. }) => Some(Arc::clone(data)),
                _ => None,
            }
        };
        if let Some(d) = data {
            d.force_discard_page(page_index);
            true
        } else {
            false
        }
    }
}

impl<K, S, B> ConcurrentCache for HashCache<K, S, B>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    S: BuildHasher + Send + Sync + 'static,
    B: Backend + 'static,
{
    type Backend = B;

    fn policy(&self) -> Policy {
        HashCache::policy(self)
    }

    fn len(&self) -> usize {
        HashCache::len(self)
    }

    fn logical_bytes(&self) -> usize {
        HashCache::logical_bytes(self)
    }

    fn mapped_bytes(&self) -> usize {
        HashCache::mapped_bytes(self)
    }

    fn clear(&self) {
        HashCache::clear(self);
    }
}

impl<K, Q, S, B> KeyedCache<Q> for HashCache<K, S, B>
where
    K: Borrow<Q> + Eq + Hash + Clone + Send + Sync + 'static,
    Q: Eq + Hash + ToOwned<Owned = K> + ?Sized,
    S: BuildHasher + Send + Sync + 'static,
    B: Backend + 'static,
{
    fn contains_key(&self, key: &Q) -> bool {
        HashCache::contains_key(self, key)
    }

    fn slice_len(&self, key: &Q) -> Option<usize> {
        HashCache::slice_len(self, key)
    }

    fn remove(&self, key: &Q) -> bool {
        HashCache::remove(self, key)
    }

    fn insert(&self, key: &Q, data: &[u8]) -> io::Result<bool> {
        HashCache::insert(self, key, data)
    }

    fn insert_pinned(&self, key: &Q, buf: PinnedBuf<Self::Backend>) -> io::Result<bool> {
        HashCache::insert_pinned(self, key, buf)
    }
}

impl<K, Q, S, B> SyncCache<Q> for HashCache<K, S, B>
where
    K: Borrow<Q> + Eq + Hash + Clone + Send + Sync + 'static,
    Q: Eq + Hash + ToOwned<Owned = K> + ?Sized,
    S: BuildHasher + Send + Sync + 'static,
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
        run_sync(&self.core, key, produce, use_data, alloc_buf)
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
        run_range_sync(&self.core, key, offset, dst, produce)
    }

    fn get(&self, key: &Q) -> Option<Vec<u8>> {
        get_sync(&self.core, key)
    }

    fn get_into(&self, key: &Q, dst: &mut Vec<u8>) -> bool {
        get_into_sync(&self.core, key, dst)
    }

    fn get_range<Rg>(&self, key: &Q, range: Rg) -> Result<Option<Vec<u8>>, OutOfBounds>
    where
        Rg: RangeBounds<usize>,
    {
        get_range_sync(&self.core, key, range)
    }

    fn get_range_into(&self, key: &Q, offset: usize, dst: &mut [u8]) -> Result<bool, OutOfBounds> {
        get_range_into_sync(&self.core, key, offset, dst)
    }
}

impl<K, Q, S, B> AsyncCache<Q> for HashCache<K, S, B>
where
    K: Borrow<Q> + Eq + Hash + Clone + Send + Sync + 'static,
    Q: Eq + Hash + ToOwned<Owned = K> + Sync + ?Sized,
    S: BuildHasher + Send + Sync + 'static,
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
        run_async(&self.core, key, produce, use_data, alloc_buf)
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
        run_range_async(&self.core, key, offset, dst, produce)
    }

    fn get(&self, key: &Q) -> impl Future<Output = Option<Vec<u8>>> + Send {
        get_async(&self.core, key)
    }

    fn get_into(&self, key: &Q, dst: &mut Vec<u8>) -> impl Future<Output = bool> + Send {
        get_into_async(&self.core, key, dst)
    }

    fn get_range<Rg>(
        &self,
        key: &Q,
        range: Rg,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, OutOfBounds>> + Send
    where
        Rg: RangeBounds<usize> + Send,
    {
        get_range_async(&self.core, key, range)
    }

    fn get_range_into(
        &self,
        key: &Q,
        offset: usize,
        dst: &mut [u8],
    ) -> impl Future<Output = Result<bool, OutOfBounds>> + Send {
        get_range_into_async(&self.core, key, offset, dst)
    }
}

/// Concurrent, OS-reclaimable byte-slice cache backed by [`BTreeMap`].
///
/// Keys only need [`Ord`] (plus [`Clone`] + [`Send`] + [`Sync`]), with no
/// [`Hash`] requirement. Supports both [`SyncCache`] and [`AsyncCache`] on the
/// same instance while keeping all data movement and callbacks outside locks.
pub struct BTreeCache<K, B: Backend = DefaultBackend> {
    core: MapCore<BTreeFamily, K, B>,
}

impl<K, B: Backend> fmt::Debug for BTreeCache<K, B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("concurrent::BTreeCache")
            .field("policy", &guard.evictor.policy())
            .field("len", &guard.stats.entries)
            .field("logical_bytes", &guard.stats.logical_bytes)
            .field("mapped_bytes", &guard.stats.mapped_bytes)
            .finish()
    }
}

impl<K, B: Backend> BTreeCache<K, B> {
    /// Creates an empty concurrent ordered cache governed by `policy`.
    pub fn new(policy: Policy) -> Self {
        Self {
            core: MapCore::new(BTreeMap::new(), policy),
        }
    }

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
        self.core.policy()
    }

    /// Returns the number of sealed entries currently tracked in metadata.
    pub fn len(&self) -> usize {
        self.core.len()
    }

    /// Returns `true` if no sealed entries are currently tracked in metadata.
    pub fn is_empty(&self) -> bool {
        self.core.is_empty()
    }

    /// Returns the sum of logical byte lengths across tracked entries.
    pub fn logical_bytes(&self) -> usize {
        self.core.logical_bytes()
    }

    /// Returns the sum of OS-mapped discardable bytes across tracked entries.
    pub fn mapped_bytes(&self) -> usize {
        self.core.mapped_bytes()
    }

    /// Allocates a temporarily non-discardable [`PinnedBuf`] compatible with
    /// this cache's backend.
    pub fn alloc_buf(&self, len: usize) -> io::Result<PinnedBuf<B>> {
        PinnedBuf::new(len)
    }
}

impl<K, B> BTreeCache<K, B>
where
    K: Ord + Clone + Send + Sync + 'static,
    B: Backend + 'static,
{
    /// Removes all entries and unmaps their discardable memory outside the
    /// metadata lock.
    pub fn clear(&self) {
        self.core.clear();
    }

    /// Returns `true` if `key` currently has a sealed entry in metadata.
    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        let guard = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
        matches!(guard.map.get(key), Some(MapEntry::Discardable { .. }))
    }

    /// Returns the logical byte length of the sealed entry for `key`, if any.
    pub fn slice_len<Q>(&self, key: &Q) -> Option<usize>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        let guard = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
        match guard.map.get(key) {
            Some(MapEntry::Discardable { data, .. }) => Some(data.len()),
            _ => None,
        }
    }

    /// Removes `key` from the cache (and detaches any in-flight production),
    /// returning `true` if a sealed entry was removed.
    pub fn remove<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        let removed = {
            let mut guard = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .map
                .remove(key)
                .and_then(|e| guard.unlink_discardable(e))
        };
        let had_sealed = removed.is_some();
        drop(removed);
        had_sealed
    }

    /// Copies `data` into discardable memory under `key`, replacing any
    /// existing entry.
    ///
    /// The key is borrowed, and the cache stores its own copy of it.
    pub fn insert<Q>(&self, key: &Q, data: &[u8]) -> io::Result<bool>
    where
        K: Borrow<Q>,
        Q: Ord + ToOwned<Owned = K> + ?Sized,
    {
        let key = key.to_owned();
        self.core
            .insert_using(key, data.len(), || B::new(data).map(B::into_shared))
    }

    /// Seals `buf` into discardable memory and installs it under `key`,
    /// replacing any existing entry.
    ///
    /// The key is borrowed, and the cache stores its own copy of it.
    pub fn insert_pinned<Q>(&self, key: &Q, buf: PinnedBuf<B>) -> io::Result<bool>
    where
        K: Borrow<Q>,
        Q: Ord + ToOwned<Owned = K> + ?Sized,
    {
        self.core.insert_pinned(key.to_owned(), buf)
    }

    #[cfg(test)]
    pub(crate) fn force_discard<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        let data = {
            let guard = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
            match guard.map.get(key) {
                Some(MapEntry::Discardable { data, .. }) => Some(Arc::clone(data)),
                _ => None,
            }
        };
        if let Some(d) = data {
            d.force_discard_shared();
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    pub(crate) fn check_invariants(&self) {
        self.core
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .check_invariants();
    }
}

impl<K, B> ConcurrentCache for BTreeCache<K, B>
where
    K: Ord + Clone + Send + Sync + 'static,
    B: Backend + 'static,
{
    type Backend = B;

    fn policy(&self) -> Policy {
        BTreeCache::policy(self)
    }

    fn len(&self) -> usize {
        BTreeCache::len(self)
    }

    fn logical_bytes(&self) -> usize {
        BTreeCache::logical_bytes(self)
    }

    fn mapped_bytes(&self) -> usize {
        BTreeCache::mapped_bytes(self)
    }

    fn clear(&self) {
        BTreeCache::clear(self);
    }
}

impl<K, Q, B> KeyedCache<Q> for BTreeCache<K, B>
where
    K: Borrow<Q> + Ord + Clone + Send + Sync + 'static,
    Q: Ord + ToOwned<Owned = K> + ?Sized,
    B: Backend + 'static,
{
    fn contains_key(&self, key: &Q) -> bool {
        BTreeCache::contains_key(self, key)
    }

    fn slice_len(&self, key: &Q) -> Option<usize> {
        BTreeCache::slice_len(self, key)
    }

    fn remove(&self, key: &Q) -> bool {
        BTreeCache::remove(self, key)
    }

    fn insert(&self, key: &Q, data: &[u8]) -> io::Result<bool> {
        BTreeCache::insert(self, key, data)
    }

    fn insert_pinned(&self, key: &Q, buf: PinnedBuf<Self::Backend>) -> io::Result<bool> {
        BTreeCache::insert_pinned(self, key, buf)
    }
}

impl<K, Q, B> SyncCache<Q> for BTreeCache<K, B>
where
    K: Borrow<Q> + Ord + Clone + Send + Sync + 'static,
    Q: Ord + ToOwned<Owned = K> + ?Sized,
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
        run_sync(&self.core, key, produce, use_data, alloc_buf)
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
        run_range_sync(&self.core, key, offset, dst, produce)
    }

    fn get(&self, key: &Q) -> Option<Vec<u8>> {
        get_sync(&self.core, key)
    }

    fn get_into(&self, key: &Q, dst: &mut Vec<u8>) -> bool {
        get_into_sync(&self.core, key, dst)
    }

    fn get_range<Rg>(&self, key: &Q, range: Rg) -> Result<Option<Vec<u8>>, OutOfBounds>
    where
        Rg: RangeBounds<usize>,
    {
        get_range_sync(&self.core, key, range)
    }

    fn get_range_into(&self, key: &Q, offset: usize, dst: &mut [u8]) -> Result<bool, OutOfBounds> {
        get_range_into_sync(&self.core, key, offset, dst)
    }
}

impl<K, Q, B> AsyncCache<Q> for BTreeCache<K, B>
where
    K: Borrow<Q> + Ord + Clone + Send + Sync + 'static,
    Q: Ord + ToOwned<Owned = K> + Sync + ?Sized,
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
        run_async(&self.core, key, produce, use_data, alloc_buf)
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
        run_range_async(&self.core, key, offset, dst, produce)
    }

    fn get(&self, key: &Q) -> impl Future<Output = Option<Vec<u8>>> + Send {
        get_async(&self.core, key)
    }

    fn get_into(&self, key: &Q, dst: &mut Vec<u8>) -> impl Future<Output = bool> + Send {
        get_into_async(&self.core, key, dst)
    }

    fn get_range<Rg>(
        &self,
        key: &Q,
        range: Rg,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, OutOfBounds>> + Send
    where
        Rg: RangeBounds<usize> + Send,
    {
        get_range_async(&self.core, key, range)
    }

    fn get_range_into(
        &self,
        key: &Q,
        offset: usize,
        dst: &mut [u8],
    ) -> impl Future<Output = Result<bool, OutOfBounds>> + Send {
        get_range_into_async(&self.core, key, offset, dst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Limits;

    #[test]
    fn engine_looks_keys_up_by_a_borrowed_form() {
        // The single-flight engine is asked for `String` keys by `&str`.
        fn exercise<T: MapBackend<str, DefaultBackend>>(table: &T) {
            let mut dst = [0u8; 3];
            let produced: Result<(), RangeError<io::Error>> =
                run_range_sync(table, "name", 1, &mut dst, |alloc| {
                    alloc.from_slice(b"abcde")
                });
            produced.unwrap();
            assert_eq!(&dst, b"bcd");
            assert_eq!(get_sync(table, "name").as_deref(), Some(&b"abcde"[..]));
            assert_eq!(get_sync(table, "other"), None);
        }

        let hash = HashCache::<String>::new(Policy::NoEviction);
        exercise(&hash.core);
        assert_eq!(hash.slice_len("name"), Some(5));
        assert!(hash.force_discard("name"));
        assert_eq!(get_sync(&hash.core, "name"), None);
        assert!(hash.is_empty());
        hash.check_invariants();

        // The ordered map needs `Ord` of the borrowed form, not `Hash`.
        let tree = BTreeCache::<String>::new(Policy::Lru(Limits::entries(2)));
        exercise(&tree.core);
        assert_eq!(tree.slice_len("name"), Some(5));
        tree.check_invariants();
    }
}
