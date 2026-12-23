// Copyright (C) 2026 Igor Pavlychev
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

//! Safe [`HashCache`] and [`BTreeCache`] wrappers over OS-reclaimable byte
//! slices and pluggable eviction policies.

#![forbid(unsafe_code)]

use std::borrow::Borrow;
use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::hash::{BuildHasher, Hash};
use std::io;
use std::ops::{Bound, RangeBounds};

use crate::evict::{Evictor, Handle, Policy, entry_cost};
use crate::sys::{Discardable, OutOfBounds};

/// Stored entry inside a cache map: discardable payload plus eviction handle.
#[derive(Debug)]
struct Entry {
    data: Discardable,
    handle: Handle,
}

/// Byte counters shared by [`HashCache`] and [`BTreeCache`].
#[derive(Debug, Default, Clone, Copy)]
struct Stats {
    logical_bytes: usize,
    mapped_bytes: usize,
}

impl Stats {
    fn add(&mut self, data: &Discardable) {
        self.logical_bytes += data.len();
        self.mapped_bytes += data.mapped_len();
    }

    fn sub(&mut self, data: &Discardable) {
        self.logical_bytes -= data.len();
        self.mapped_bytes -= data.mapped_len();
    }

    fn clear(&mut self) {
        self.logical_bytes = 0;
        self.mapped_bytes = 0;
    }
}

/// Resolves a Rust range against `slice_len` into `(offset, len)` using
/// checked arithmetic, never panicking on overflow or inverted bounds.
fn resolve_range<R: RangeBounds<usize>>(
    range: R,
    slice_len: usize,
) -> Result<(usize, usize), OutOfBounds> {
    let start = match range.start_bound() {
        Bound::Included(&s) => s,
        Bound::Excluded(&s) => match s.checked_add(1) {
            Some(next) => next,
            None => {
                return Err(OutOfBounds {
                    offset: usize::MAX,
                    len: 0,
                    slice_len,
                });
            }
        },
        Bound::Unbounded => 0,
    };
    let end = match range.end_bound() {
        Bound::Included(&e) => match e.checked_add(1) {
            Some(next) => next,
            None => {
                return Err(OutOfBounds {
                    offset: start,
                    len: usize::MAX,
                    slice_len,
                });
            }
        },
        Bound::Excluded(&e) => e,
        Bound::Unbounded => slice_len,
    };
    if start > end {
        return Err(OutOfBounds {
            offset: start,
            len: 0,
            slice_len,
        });
    }
    let len = end - start;
    if end > slice_len {
        return Err(OutOfBounds {
            offset: start,
            len,
            slice_len,
        });
    }
    Ok((start, len))
}

/// Unlinks `entry` from `evictor` and subtracts its byte counts from `stats`,
/// then drops its OS mapping.
fn drop_entry<K>(entry: Entry, evictor: &mut Evictor<K>, stats: &mut Stats) {
    stats.sub(&entry.data);
    evictor.on_remove(entry.handle);
    drop(entry.data);
}

/// An OS-reclaimable byte-slice cache backed by [`HashMap`].
///
/// Keys and book-keeping metadata live in ordinary memory while cached byte
/// slices live in discardable virtual memory (such as Linux
/// `madvise(MADV_FREE)`). Reads copy the requested bytes and verify that the
/// touched pages were not reclaimed by the OS; if reclamation is detected, the
/// entry is lazily removed and a miss is reported.
///
/// # Examples
///
/// ```
/// use mad_cache::{HashCache, Limits, Policy};
///
/// let mut cache = HashCache::new(Policy::Sieve(Limits::entries(64)));
/// cache.insert("greeting".to_string(), b"hello world").unwrap();
///
/// // Full-slice read via borrowed `&str` key:
/// assert_eq!(cache.get("greeting").as_deref(), Some(b"hello world".as_slice()));
///
/// // Subslice read into a caller-provided buffer:
/// let mut buf = [0u8; 5];
/// assert_eq!(cache.get_range_into("greeting", 6, &mut buf), Ok(true));
/// assert_eq!(&buf, b"world");
/// ```
pub struct HashCache<K, S = RandomState> {
    map: HashMap<K, Entry, S>,
    evictor: Evictor<K>,
    stats: Stats,
}

impl<K, S> fmt::Debug for HashCache<K, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HashCache")
            .field("policy", &self.evictor.policy())
            .field("len", &self.map.len())
            .field("logical_bytes", &self.stats.logical_bytes)
            .field("mapped_bytes", &self.stats.mapped_bytes)
            .finish()
    }
}

impl<K> HashCache<K, RandomState> {
    /// Creates an empty cache governed by `policy`.
    pub fn new(policy: Policy) -> Self {
        Self::with_hasher(policy, RandomState::new())
    }

    /// Creates an empty cache governed by `policy` with preallocated map
    /// capacity for at least `capacity` entries.
    pub fn with_capacity(policy: Policy, capacity: usize) -> Self {
        Self::with_capacity_and_hasher(policy, capacity, RandomState::new())
    }
}

impl<K, S> HashCache<K, S> {
    /// Creates an empty cache governed by `policy` using the given
    /// `hash_builder`.
    pub fn with_hasher(policy: Policy, hash_builder: S) -> Self {
        Self {
            map: HashMap::with_hasher(hash_builder),
            evictor: Evictor::new(policy),
            stats: Stats::default(),
        }
    }

    /// Creates an empty cache governed by `policy` with preallocated map
    /// capacity and the given `hash_builder`.
    pub fn with_capacity_and_hasher(policy: Policy, capacity: usize, hash_builder: S) -> Self {
        Self {
            map: HashMap::with_capacity_and_hasher(capacity, hash_builder),
            evictor: Evictor::new(policy),
            stats: Stats::default(),
        }
    }

    /// Returns the active [`Policy`].
    pub fn policy(&self) -> Policy {
        self.evictor.policy()
    }

    /// Returns the number of entries currently tracked in metadata.
    ///
    /// Note that the OS may have already reclaimed backing pages of some
    /// entries; those entries are removed lazily when read.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Returns `true` if no entries are currently tracked in metadata.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Returns the sum of logical slice lengths across tracked entries.
    pub fn logical_bytes(&self) -> usize {
        self.stats.logical_bytes
    }

    /// Returns the sum of OS-mapped discardable bytes across tracked entries.
    pub fn mapped_bytes(&self) -> usize {
        self.stats.mapped_bytes
    }

    /// Removes all entries and unmaps their discardable memory.
    pub fn clear(&mut self) {
        self.map.clear();
        self.evictor.clear();
        self.stats.clear();
    }
}

impl<K, S> HashCache<K, S>
where
    K: Eq + Hash,
    S: BuildHasher,
{
    /// Returns `true` if `key` is currently present in cache metadata.
    ///
    /// This does not touch discardable pages, verify residency, or update
    /// eviction recency.
    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.map.contains_key(key)
    }

    /// Returns the logical byte length of the cached slice for `key` if
    /// present in metadata.
    ///
    /// This does not touch discardable pages, verify residency, or update
    /// eviction recency.
    pub fn slice_len<Q>(&self, key: &Q) -> Option<usize>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.map.get(key).map(|e| e.data.len())
    }

    /// Inserts `data` under `key`, replacing any existing entry for `key`.
    ///
    /// Returns:
    /// * `Ok(true)` if `data` was stored in the cache;
    /// * `Ok(false)` if `data` exceeds the configured policy limits (any
    ///   previous entry for `key` is still removed, and no unrelated entries
    ///   are evicted);
    /// * `Err(e)` if allocating or advising discardable OS memory failed (any
    ///   previous entry for `key` is removed and the cache remains consistent).
    ///
    /// Empty (`0`-byte) and single-byte slices are supported without panicking.
    pub fn insert(&mut self, key: K, data: &[u8]) -> io::Result<bool>
    where
        K: Clone,
    {
        // Always remove an existing entry first so stale bytes are never left
        // behind if the new slice is oversized or allocation fails, and so its
        // mapping is freed before allocating the replacement.
        if let Some(old) = self.map.remove(&key) {
            drop_entry(old, &mut self.evictor, &mut self.stats);
        }

        let mapped_len = Discardable::mapped_len_for(data.len())?;
        let cost = entry_cost(mapped_len);
        if !self.evictor.can_fit(cost) {
            return Ok(false);
        }

        // Evict and unmap victims before mapping the new slice so peak OS
        // memory and mapping count stay within limits.
        while self.evictor.needs_eviction(cost) {
            let Some(victim_key) = self.evictor.evict_one() else {
                break;
            };
            if let Some(victim) = self.map.remove(&victim_key) {
                self.stats.sub(&victim.data);
                drop(victim.data);
            }
        }

        let stored = Discardable::new(data)?;
        let handle = self.evictor.on_insert_with(cost, || key.clone())?;
        self.stats.add(&stored);
        self.map.insert(
            key,
            Entry {
                data: stored,
                handle,
            },
        );
        Ok(true)
    }

    /// Copies `slice[offset..offset + dst.len()]` for `key` into `dst` and
    /// verifies that every backing page touched by that range is still intact.
    ///
    /// Returns:
    /// * `Ok(true)` on a verified cache hit (`dst` holds valid bytes);
    /// * `Ok(false)` if `key` is absent or if OS page reclamation was detected
    ///   (in which case the dead entry is lazily removed and the contents of
    ///   `dst` are unspecified);
    /// * `Err(OutOfBounds)` if `key` is present but `offset..offset + dst.len()`
    ///   exceeds the cached slice length (leaving the cache unchanged).
    pub fn get_range_into<Q>(
        &mut self,
        key: &Q,
        offset: usize,
        dst: &mut [u8],
    ) -> Result<bool, OutOfBounds>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let Some(entry) = self.map.get_mut(key) else {
            return Ok(false);
        };
        let intact = entry.data.read_range(offset, dst)?;
        if intact {
            self.evictor.on_hit(entry.handle);
            Ok(true)
        } else {
            if let Some(dead) = self.map.remove(key) {
                drop_entry(dead, &mut self.evictor, &mut self.stats);
            }
            Ok(false)
        }
    }

    /// Copies the requested `range` of the cached slice for `key` into a newly
    /// allocated `Vec<u8>`.
    ///
    /// Returns `Ok(Some(bytes))` on a verified hit, `Ok(None)` on miss or
    /// detected OS reclamation, or `Err(OutOfBounds)` if `range` is invalid or
    /// exceeds the cached slice length.
    pub fn get_range<Q, R>(&mut self, key: &Q, range: R) -> Result<Option<Vec<u8>>, OutOfBounds>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
        R: RangeBounds<usize>,
    {
        let Some(entry) = self.map.get_mut(key) else {
            return Ok(None);
        };
        let (offset, len) = resolve_range(range, entry.data.len())?;
        let mut out = vec![0u8; len];
        let intact = entry.data.read_range(offset, &mut out)?;
        if intact {
            self.evictor.on_hit(entry.handle);
            Ok(Some(out))
        } else {
            if let Some(dead) = self.map.remove(key) {
                drop_entry(dead, &mut self.evictor, &mut self.stats);
            }
            Ok(None)
        }
    }

    /// Copies the entire cached slice for `key` into a newly allocated `Vec<u8>`.
    ///
    /// Returns `None` if `key` is absent or if OS reclamation was detected (in
    /// which case the dead entry is lazily removed).
    pub fn get<Q>(&mut self, key: &Q) -> Option<Vec<u8>>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let entry = self.map.get_mut(key)?;
        if let Some(bytes) = entry.data.read_all() {
            self.evictor.on_hit(entry.handle);
            Some(bytes)
        } else {
            if let Some(dead) = self.map.remove(key) {
                drop_entry(dead, &mut self.evictor, &mut self.stats);
            }
            None
        }
    }

    /// Copies the entire cached slice for `key` into `dst`, reusing `dst`'s
    /// capacity.
    ///
    /// On a verified hit, `dst` is overwritten with the cached bytes and
    /// `true` is returned. On miss or detected OS reclamation, `dst` is
    /// cleared and `false` is returned.
    pub fn get_into<Q>(&mut self, key: &Q, dst: &mut Vec<u8>) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        dst.clear();
        let Some(entry) = self.map.get_mut(key) else {
            return false;
        };
        let len = entry.data.len();
        dst.resize(len, 0);
        let intact = entry
            .data
            .read_range(0, dst)
            .expect("0..entry.len() is always in bounds");
        if intact {
            self.evictor.on_hit(entry.handle);
            true
        } else {
            dst.clear();
            if let Some(dead) = self.map.remove(key) {
                drop_entry(dead, &mut self.evictor, &mut self.stats);
            }
            false
        }
    }

    /// Explicitly removes `key` from the cache, returning `true` if it was
    /// present.
    pub fn remove<Q>(&mut self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        if let Some(old) = self.map.remove(key) {
            drop_entry(old, &mut self.evictor, &mut self.stats);
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    fn force_discard<Q>(&mut self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        if let Some(entry) = self.map.get_mut(key) {
            entry.data.force_discard();
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    fn force_discard_page<Q>(&mut self, key: &Q, page_index: usize) -> bool
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        if let Some(entry) = self.map.get_mut(key) {
            entry.data.force_discard_page(page_index);
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    fn check_invariants(&self) {
        self.evictor.check_invariants();
        let logical: usize = self.map.values().map(|e| e.data.len()).sum();
        let mapped: usize = self.map.values().map(|e| e.data.mapped_len()).sum();
        assert_eq!(self.stats.logical_bytes, logical);
        assert_eq!(self.stats.mapped_bytes, mapped);
    }
}

/// An OS-reclaimable byte-slice cache backed by [`BTreeMap`].
///
/// Keys only need to implement [`Ord`] (plus [`Clone`] on [`insert`](Self::insert)),
/// with no [`Hash`] requirement. Book-keeping metadata lives in ordinary memory
/// while cached byte slices live in discardable virtual memory.
///
/// # Examples
///
/// ```
/// use mad_cache::{BTreeCache, Limits, Policy};
///
/// let mut cache = BTreeCache::new(Policy::Lru(Limits::entries(32)));
/// cache.insert(1u64, b"abcdef").unwrap();
/// assert_eq!(cache.get_range(&1, 2..5), Ok(Some(b"cde".to_vec())));
/// ```
pub struct BTreeCache<K> {
    map: BTreeMap<K, Entry>,
    evictor: Evictor<K>,
    stats: Stats,
}

impl<K> fmt::Debug for BTreeCache<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BTreeCache")
            .field("policy", &self.evictor.policy())
            .field("len", &self.map.len())
            .field("logical_bytes", &self.stats.logical_bytes)
            .field("mapped_bytes", &self.stats.mapped_bytes)
            .finish()
    }
}

impl<K> BTreeCache<K> {
    /// Creates an empty cache governed by `policy`.
    pub fn new(policy: Policy) -> Self {
        Self {
            map: BTreeMap::new(),
            evictor: Evictor::new(policy),
            stats: Stats::default(),
        }
    }

    /// Returns the active [`Policy`].
    pub fn policy(&self) -> Policy {
        self.evictor.policy()
    }

    /// Returns the number of entries currently tracked in metadata.
    ///
    /// Note that the OS may have already reclaimed backing pages of some
    /// entries; those entries are removed lazily when read.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Returns `true` if no entries are currently tracked in metadata.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Returns the sum of logical slice lengths across tracked entries.
    pub fn logical_bytes(&self) -> usize {
        self.stats.logical_bytes
    }

    /// Returns the sum of OS-mapped discardable bytes across tracked entries.
    pub fn mapped_bytes(&self) -> usize {
        self.stats.mapped_bytes
    }

    /// Removes all entries and unmaps their discardable memory.
    pub fn clear(&mut self) {
        self.map.clear();
        self.evictor.clear();
        self.stats.clear();
    }
}

impl<K: Ord> BTreeCache<K> {
    /// Returns `true` if `key` is currently present in cache metadata.
    ///
    /// This does not touch discardable pages, verify residency, or update
    /// eviction recency.
    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.map.contains_key(key)
    }

    /// Returns the logical byte length of the cached slice for `key` if
    /// present in metadata.
    ///
    /// This does not touch discardable pages, verify residency, or update
    /// eviction recency.
    pub fn slice_len<Q>(&self, key: &Q) -> Option<usize>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.map.get(key).map(|e| e.data.len())
    }

    /// Inserts `data` under `key`, replacing any existing entry for `key`.
    ///
    /// Returns:
    /// * `Ok(true)` if `data` was stored in the cache;
    /// * `Ok(false)` if `data` exceeds the configured policy limits (any
    ///   previous entry for `key` is still removed, and no unrelated entries
    ///   are evicted);
    /// * `Err(e)` if allocating or advising discardable OS memory failed (any
    ///   previous entry for `key` is removed and the cache remains consistent).
    ///
    /// Empty (`0`-byte) and single-byte slices are supported without panicking.
    pub fn insert(&mut self, key: K, data: &[u8]) -> io::Result<bool>
    where
        K: Clone,
    {
        if let Some(old) = self.map.remove(&key) {
            drop_entry(old, &mut self.evictor, &mut self.stats);
        }

        let mapped_len = Discardable::mapped_len_for(data.len())?;
        let cost = entry_cost(mapped_len);
        if !self.evictor.can_fit(cost) {
            return Ok(false);
        }

        while self.evictor.needs_eviction(cost) {
            let Some(victim_key) = self.evictor.evict_one() else {
                break;
            };
            if let Some(victim) = self.map.remove(&victim_key) {
                self.stats.sub(&victim.data);
                drop(victim.data);
            }
        }

        let stored = Discardable::new(data)?;
        let handle = self.evictor.on_insert_with(cost, || key.clone())?;
        self.stats.add(&stored);
        self.map.insert(
            key,
            Entry {
                data: stored,
                handle,
            },
        );
        Ok(true)
    }

    /// Copies `slice[offset..offset + dst.len()]` for `key` into `dst` and
    /// verifies that every backing page touched by that range is still intact.
    ///
    /// Returns:
    /// * `Ok(true)` on a verified cache hit (`dst` holds valid bytes);
    /// * `Ok(false)` if `key` is absent or if OS page reclamation was detected
    ///   (in which case the dead entry is lazily removed and the contents of
    ///   `dst` are unspecified);
    /// * `Err(OutOfBounds)` if `key` is present but `offset..offset + dst.len()`
    ///   exceeds the cached slice length (leaving the cache unchanged).
    pub fn get_range_into<Q>(
        &mut self,
        key: &Q,
        offset: usize,
        dst: &mut [u8],
    ) -> Result<bool, OutOfBounds>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        let Some(entry) = self.map.get_mut(key) else {
            return Ok(false);
        };
        let intact = entry.data.read_range(offset, dst)?;
        if intact {
            self.evictor.on_hit(entry.handle);
            Ok(true)
        } else {
            if let Some(dead) = self.map.remove(key) {
                drop_entry(dead, &mut self.evictor, &mut self.stats);
            }
            Ok(false)
        }
    }

    /// Copies the requested `range` of the cached slice for `key` into a newly
    /// allocated `Vec<u8>`.
    ///
    /// Returns `Ok(Some(bytes))` on a verified hit, `Ok(None)` on miss or
    /// detected OS reclamation, or `Err(OutOfBounds)` if `range` is invalid or
    /// exceeds the cached slice length.
    pub fn get_range<Q, R>(&mut self, key: &Q, range: R) -> Result<Option<Vec<u8>>, OutOfBounds>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
        R: RangeBounds<usize>,
    {
        let Some(entry) = self.map.get_mut(key) else {
            return Ok(None);
        };
        let (offset, len) = resolve_range(range, entry.data.len())?;
        let mut out = vec![0u8; len];
        let intact = entry.data.read_range(offset, &mut out)?;
        if intact {
            self.evictor.on_hit(entry.handle);
            Ok(Some(out))
        } else {
            if let Some(dead) = self.map.remove(key) {
                drop_entry(dead, &mut self.evictor, &mut self.stats);
            }
            Ok(None)
        }
    }

    /// Copies the entire cached slice for `key` into a newly allocated `Vec<u8>`.
    ///
    /// Returns `None` if `key` is absent or if OS reclamation was detected (in
    /// which case the dead entry is lazily removed).
    pub fn get<Q>(&mut self, key: &Q) -> Option<Vec<u8>>
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        let entry = self.map.get_mut(key)?;
        if let Some(bytes) = entry.data.read_all() {
            self.evictor.on_hit(entry.handle);
            Some(bytes)
        } else {
            if let Some(dead) = self.map.remove(key) {
                drop_entry(dead, &mut self.evictor, &mut self.stats);
            }
            None
        }
    }

    /// Copies the entire cached slice for `key` into `dst`, reusing `dst`'s
    /// capacity.
    ///
    /// On a verified hit, `dst` is overwritten with the cached bytes and
    /// `true` is returned. On miss or detected OS reclamation, `dst` is
    /// cleared and `false` is returned.
    pub fn get_into<Q>(&mut self, key: &Q, dst: &mut Vec<u8>) -> bool
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        dst.clear();
        let Some(entry) = self.map.get_mut(key) else {
            return false;
        };
        let len = entry.data.len();
        dst.resize(len, 0);
        let intact = entry
            .data
            .read_range(0, dst)
            .expect("0..entry.len() is always in bounds");
        if intact {
            self.evictor.on_hit(entry.handle);
            true
        } else {
            dst.clear();
            if let Some(dead) = self.map.remove(key) {
                drop_entry(dead, &mut self.evictor, &mut self.stats);
            }
            false
        }
    }

    /// Explicitly removes `key` from the cache, returning `true` if it was
    /// present.
    pub fn remove<Q>(&mut self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        if let Some(old) = self.map.remove(key) {
            drop_entry(old, &mut self.evictor, &mut self.stats);
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    fn force_discard<Q>(&mut self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        if let Some(entry) = self.map.get_mut(key) {
            entry.data.force_discard();
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    fn force_discard_page<Q>(&mut self, key: &Q, page_index: usize) -> bool
    where
        K: Borrow<Q>,
        Q: Ord + ?Sized,
    {
        if let Some(entry) = self.map.get_mut(key) {
            entry.data.force_discard_page(page_index);
            true
        } else {
            false
        }
    }

    #[cfg(test)]
    fn check_invariants(&self) {
        self.evictor.check_invariants();
        let logical: usize = self.map.values().map(|e| e.data.len()).sum();
        let mapped: usize = self.map.values().map(|e| e.data.mapped_len()).sum();
        assert_eq!(self.stats.logical_bytes, logical);
        assert_eq!(self.stats.mapped_bytes, mapped);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evict::Limits;
    use std::collections::hash_map::DefaultHasher;
    use std::hash::BuildHasherDefault;

    #[test]
    fn caches_are_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<HashCache<String>>();
        assert_send_sync::<BTreeCache<String>>();
    }

    #[test]
    fn resolve_range_handles_all_bounds_without_panicking() {
        assert_eq!(resolve_range(.., 0), Ok((0, 0)));
        assert_eq!(resolve_range(0..0, 0), Ok((0, 0)));
        assert!(resolve_range(..=0, 0).is_err());
        assert_eq!(resolve_range(..=3, 4), Ok((0, 4)));
        assert_eq!(resolve_range(1..=2, 4), Ok((1, 2)));
        assert_eq!(
            resolve_range((Bound::Excluded(0), Bound::Excluded(3)), 4),
            Ok((1, 2))
        );
        assert!(resolve_range((Bound::Included(3), Bound::Excluded(1)), 4).is_err());
        assert!(resolve_range(..=usize::MAX, 10).is_err());
        assert!(resolve_range((Bound::Excluded(usize::MAX), Bound::Unbounded), 10).is_err());
    }

    #[test]
    fn hash_cache_zero_and_one_byte_slices_and_borrow_lookup() {
        let mut cache = HashCache::new(Policy::NoEviction);
        assert!(cache.is_empty());
        assert!(cache.insert("empty".to_string(), &[]).unwrap());
        assert!(cache.insert("one".to_string(), &[0x7f]).unwrap());
        assert!(cache.insert("one_zero".to_string(), &[0u8]).unwrap());
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.logical_bytes(), 2);
        assert_eq!(cache.slice_len("empty"), Some(0));
        assert_eq!(cache.slice_len("one"), Some(1));

        assert_eq!(cache.get("empty").as_deref(), Some(&[][..]));
        assert_eq!(cache.get("one").as_deref(), Some(&[0x7f][..]));
        assert_eq!(cache.get("one_zero").as_deref(), Some(&[0u8][..]));

        let mut buf = [0u8; 0];
        assert_eq!(cache.get_range_into("empty", 0, &mut buf), Ok(true));
        assert!(cache.get_range_into("empty", 1, &mut buf).is_err());

        // Simulated OS reclamation removes non-zero 1-byte entry lazily, while
        // empty and all-zero entries remain intact.
        assert!(cache.force_discard("empty"));
        assert!(cache.force_discard("one"));
        assert!(cache.force_discard("one_zero"));

        assert_eq!(cache.get("empty").as_deref(), Some(&[][..]));
        assert_eq!(cache.get("one"), None);
        assert!(!cache.contains_key("one"));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get("one_zero").as_deref(), Some(&[0u8][..]));
        cache.check_invariants();
    }

    #[test]
    fn btree_cache_ord_only_key_and_subslice_discard() {
        // Key type implementing Ord + Clone, intentionally NOT Hash.
        #[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
        struct OrdKey(u32);

        let ps = Discardable::mapped_len_for(1).unwrap();
        let mut payload = vec![0u8; ps * 3];
        payload[..ps].fill(0xaa);
        // Page 1 is all zeros.
        payload[ps * 2..].fill(0xcc);

        let mut cache = BTreeCache::new(Policy::NoEviction);
        assert!(cache.insert(OrdKey(7), &payload).unwrap());
        assert_eq!(cache.mapped_bytes(), ps * 3);

        // Discard page 2 only: reading page 0 and page 1 still hits!
        assert!(cache.force_discard_page(&OrdKey(7), 2));
        let mut dst = vec![0u8; ps];
        assert_eq!(cache.get_range_into(&OrdKey(7), 0, &mut dst), Ok(true));
        assert!(dst.iter().all(|&b| b == 0xaa));
        assert_eq!(cache.get_range_into(&OrdKey(7), ps, &mut dst), Ok(true));
        assert!(dst.iter().all(|&b| b == 0));

        // Reading anything touching page 2 detects reclamation and lazily
        // removes the entry.
        assert_eq!(
            cache.get_range_into(&OrdKey(7), ps * 2 - 4, &mut dst[..8]),
            Ok(false)
        );
        assert!(!cache.contains_key(&OrdKey(7)));
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.logical_bytes(), 0);
        assert_eq!(cache.mapped_bytes(), 0);
        cache.check_invariants();
    }

    #[test]
    fn overwrite_and_oversized_overwrite_never_leave_stale_data() {
        let ps = Discardable::mapped_len_for(1).unwrap();
        let mut cache = HashCache::new(Policy::Lru(Limits::bytes(ps * 2)));

        assert!(cache.insert(1u32, &vec![0x11; ps]).unwrap());
        assert!(cache.insert(2u32, &vec![0x22; ps]).unwrap());
        assert_eq!(cache.len(), 2);

        // Overwrite key 1 with a differently sized slice that fits.
        assert!(cache.insert(1u32, &vec![0x33; ps * 2]).unwrap());
        assert_eq!(cache.len(), 1);
        assert!(!cache.contains_key(&2));
        assert_eq!(cache.get(&1).unwrap(), vec![0x33; ps * 2]);
        cache.check_invariants();

        // Overwrite key 1 with an oversized slice: must remove stale key 1
        // without caching the oversized value.
        assert!(!cache.insert(1u32, &vec![0x44; ps * 3]).unwrap());
        assert!(!cache.contains_key(&1));
        assert!(cache.is_empty());
        assert_eq!(cache.logical_bytes(), 0);
        assert_eq!(cache.mapped_bytes(), 0);
        cache.check_invariants();
    }

    #[test]
    fn oversized_new_key_does_not_evict_existing_entries() {
        let ps = Discardable::mapped_len_for(1).unwrap();
        let mut cache = BTreeCache::new(Policy::Sieve(Limits::bytes(ps)));
        assert!(cache.insert(1u32, &[1u8; 16]).unwrap());
        assert!(!cache.insert(2u32, &vec![2u8; ps + 1]).unwrap());
        assert!(cache.contains_key(&1));
        assert_eq!(cache.get(&1).as_deref(), Some(&[1u8; 16][..]));
        cache.check_invariants();
    }

    #[test]
    fn get_into_reuses_vec_and_clears_on_miss_or_discard() {
        let mut cache = HashCache::with_hasher(
            Policy::Sieve(Limits::entries(4)),
            BuildHasherDefault::<DefaultHasher>::default(),
        );
        cache.insert("k", b"payload-data").unwrap();

        let mut buf = Vec::with_capacity(64);
        assert!(cache.get_into("k", &mut buf));
        assert_eq!(&buf, b"payload-data");
        assert!(buf.capacity() >= 64);

        // Missing key clears buf and returns false.
        assert!(!cache.get_into("missing", &mut buf));
        assert!(buf.is_empty());

        // Discarded key clears buf, removes entry, and returns false.
        assert!(cache.force_discard("k"));
        buf.extend_from_slice(b"junk");
        assert!(!cache.get_into("k", &mut buf));
        assert!(buf.is_empty());
        assert!(cache.is_empty());
        cache.check_invariants();
    }

    #[test]
    fn sieve_and_lru_interact_cleanly_with_lazy_os_reclamation() {
        for policy in [
            Policy::Sieve(Limits::entries(3)),
            Policy::Lru(Limits::entries(3)),
        ] {
            let mut h = HashCache::new(policy);
            let mut b = BTreeCache::new(policy);

            for k in 0..3u32 {
                let data = vec![(k + 1) as u8; 32];
                h.insert(k, &data).unwrap();
                b.insert(k, &data).unwrap();
            }
            // Hit 0 so it is visited / MRU.
            assert!(h.get(&0).is_some());
            assert!(b.get(&0).is_some());

            // Simulate OS reclaiming key 2 out-of-order.
            assert!(h.force_discard(&2));
            assert!(b.force_discard(&2));
            assert_eq!(h.get(&2), None);
            assert_eq!(b.get(&2), None);
            assert_eq!(h.len(), 2);
            assert_eq!(b.len(), 2);

            // Inserting key 3 now fits without evicting 0 or 1!
            h.insert(3, &[4u8; 32]).unwrap();
            b.insert(3, &[4u8; 32]).unwrap();
            assert_eq!(h.len(), 3);
            assert_eq!(b.len(), 3);
            assert!(h.contains_key(&0) && h.contains_key(&1) && h.contains_key(&3));
            assert!(b.contains_key(&0) && b.contains_key(&1) && b.contains_key(&3));

            // Inserting key 4 evicts key 1 (unvisited / LRU), retaining 0.
            h.insert(4, &[5u8; 32]).unwrap();
            b.insert(4, &[5u8; 32]).unwrap();
            assert!(h.contains_key(&0));
            assert!(!h.contains_key(&1));
            assert!(b.contains_key(&0));
            assert!(!b.contains_key(&1));

            h.check_invariants();
            b.check_invariants();
        }
    }

    #[test]
    fn zero_byte_entries_are_bounded_under_byte_limit() {
        // 128 bytes per empty entry -> max 3 empty entries in a 384-byte budget.
        let mut cache = HashCache::new(Policy::Lru(Limits::bytes(384)));
        for k in 0..10u32 {
            assert!(cache.insert(k, &[]).unwrap());
        }
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.logical_bytes(), 0);
        assert_eq!(cache.mapped_bytes(), 0);
        assert!(cache.contains_key(&7) && cache.contains_key(&8) && cache.contains_key(&9));
        cache.check_invariants();
    }

    #[test]
    fn out_of_bounds_subslice_leaves_entry_intact() {
        let mut cache = BTreeCache::new(Policy::NoEviction);
        cache.insert(1u32, b"abcd").unwrap();
        let mut buf = [0u8; 4];
        assert!(cache.get_range_into(&1, 2, &mut buf).is_err());
        assert!(cache.get_range(&1, 0..5).is_err());
        assert_eq!(cache.get(&1).as_deref(), Some(b"abcd".as_slice()));
        cache.check_invariants();
    }

    #[test]
    fn hash_cache_partial_page_discard_and_get_range() {
        let ps = Discardable::mapped_len_for(1).unwrap();
        let mut payload = vec![0u8; ps * 2 + 10];
        payload[..ps].fill(0x55);
        payload[ps..ps * 2].fill(0x66);
        payload[ps * 2..].fill(0x77);

        let mut cache = HashCache::new(Policy::NoEviction);
        assert_eq!(cache.policy(), Policy::NoEviction);
        assert!(cache.insert("blob", &payload).unwrap());
        assert!(cache.force_discard_page("blob", 1));

        // Page 0 and page 2 still read cleanly via get_range.
        assert_eq!(cache.get_range("blob", 0..16), Ok(Some(vec![0x55; 16])));
        assert_eq!(cache.get_range("blob", ps * 2..), Ok(Some(vec![0x77; 10])));
        // Touching discarded page 1 detects reclamation and removes the key.
        assert_eq!(cache.get_range("blob", ps..ps + 8), Ok(None));
        assert!(!cache.contains_key("blob"));
        assert_eq!(cache.slice_len("blob"), None);
        cache.check_invariants();
    }

    #[test]
    fn explicit_remove_and_clear_update_all_counters() {
        let mut h = HashCache::with_capacity(Policy::Sieve(Limits::entries(8)), 8);
        let mut b = BTreeCache::new(Policy::Sieve(Limits::entries(8)));
        assert_eq!(h.policy(), Policy::Sieve(Limits::entries(8)));
        assert_eq!(b.policy(), Policy::Sieve(Limits::entries(8)));
        assert!(format!("{h:?}").contains("HashCache"));
        assert!(format!("{b:?}").contains("BTreeCache"));

        h.insert(1u32, &[1u8; 100]).unwrap();
        h.insert(2u32, &[2u8; 200]).unwrap();
        b.insert(1u32, &[1u8; 100]).unwrap();
        b.insert(2u32, &[2u8; 200]).unwrap();
        assert_eq!(b.slice_len(&2), Some(200));

        let mut vec = Vec::new();
        assert!(b.get_into(&2, &mut vec));
        assert_eq!(vec, vec![2u8; 200]);

        assert!(h.remove(&1));
        assert!(!h.remove(&1));
        assert!(b.remove(&1));
        assert!(!b.remove(&1));
        assert_eq!(h.len(), 1);
        assert_eq!(b.len(), 1);
        assert_eq!(h.logical_bytes(), 200);
        assert_eq!(b.logical_bytes(), 200);
        h.check_invariants();
        b.check_invariants();

        h.clear();
        b.clear();
        assert!(h.is_empty());
        assert!(b.is_empty());
        assert_eq!(h.logical_bytes(), 0);
        assert_eq!(b.logical_bytes(), 0);
        assert_eq!(h.mapped_bytes(), 0);
        assert_eq!(b.mapped_bytes(), 0);
        h.check_invariants();
        b.check_invariants();
    }
}
