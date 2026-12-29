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

//! Safe eviction policies (`NoEviction`, `Sieve`, and `Lru`) and capacity
//! limits.

#![forbid(unsafe_code)]

use std::io;
use std::mem;

/// Fixed byte cost charged for an empty (`0`-byte) cached slice when enforcing
/// a [`Limits::max_bytes`] budget, preventing unbounded insertion of zero-byte
/// entries into a byte-only cache.
pub(crate) const EMPTY_ENTRY_OVERHEAD: usize = 128;

/// Returns the eviction byte cost of an entry with OS-mapped length
/// `mapped_len`.
///
/// Non-empty entries are charged their exact page-rounded `mapped_len` (at
/// least one OS page, >= 4 KiB). Empty entries (`mapped_len == 0`) are charged
/// [`EMPTY_ENTRY_OVERHEAD`].
pub(crate) const fn entry_cost(mapped_len: usize) -> usize {
    if mapped_len > EMPTY_ENTRY_OVERHEAD {
        mapped_len
    } else {
        EMPTY_ENTRY_OVERHEAD
    }
}

/// Capacity limits for bounded eviction policies.
///
/// Leaving a field `None` leaves that dimension unbounded. When both limits
/// are set, entries are evicted until neither limit would be exceeded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Limits {
    /// Maximum accounted bytes across cached entries.
    ///
    /// Non-empty entries are accounted at their OS page-rounded mapped size;
    /// empty (`0`-byte) entries are accounted at 128 bytes.
    pub max_bytes: Option<usize>,
    /// Maximum number of cached entries.
    ///
    /// Setting `max_entries` (even with `max_bytes: None`) bounds OS virtual
    /// memory area counts such as Linux's `vm.max_map_count`.
    pub max_entries: Option<usize>,
}

impl Limits {
    /// Limits the cache by accounted bytes only.
    pub const fn bytes(max_bytes: usize) -> Self {
        Self {
            max_bytes: Some(max_bytes),
            max_entries: None,
        }
    }

    /// Limits the cache by entry count only.
    pub const fn entries(max_entries: usize) -> Self {
        Self {
            max_bytes: None,
            max_entries: Some(max_entries),
        }
    }

    /// Limits the cache by both accounted bytes and entry count.
    pub const fn both(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            max_bytes: Some(max_bytes),
            max_entries: Some(max_entries),
        }
    }

    /// Leaves both bytes and entry count unbounded.
    pub const fn unbounded() -> Self {
        Self {
            max_bytes: None,
            max_entries: None,
        }
    }
}

/// Eviction policy governing when entries are proactively removed from a cache.
///
/// Regardless of policy, the operating system may reclaim discardable backing
/// pages under memory pressure; reclaimed entries are removed lazily when a
/// read detects the reclamation.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Policy {
    /// Never evict proactively.
    ///
    /// Entries leave the cache only when explicitly removed, overwritten, or
    /// lazily removed after OS page reclamation is detected on read.
    ///
    /// On Linux with default heuristic overcommit (`vm.overcommit_memory = 0`),
    /// inserting more data than physical RAM and swap combined works without
    /// swapping cached pages or corrupting data, because the kernel discards
    /// `MADV_FREE` frames cleanly. However, unbounded `NoEviction` is **not
    /// advised** for large or unbounded key streams: unreclaimed entries still
    /// hold kernel page tables (~2 MiB/GiB of `VmSize`), normal-memory sentinel
    /// tables (~0.5 MiB/GiB on 4 KiB pages), VMAs counted toward
    /// `vm.max_map_count`, and `Committed_AS` (which hits `ENOMEM` under
    /// `vm.overcommit_memory = 2`). Use [`Policy::Sieve`] or [`Policy::Lru`]
    /// with [`Limits::entries`] or [`Limits::both`] when the key set is not
    /// naturally bounded.
    NoEviction,
    /// SIEVE eviction (Zhang et al., NSDI '24) within the given [`Limits`].
    ///
    /// Provides amortized O(1) operations, a single-bit hit update, quick
    /// demotion of one-hit scans, and unified handling of variable-sized
    /// entries.
    Sieve(Limits),
    /// Least-recently-used (LRU) eviction within the given [`Limits`].
    ///
    /// Provides strict worst-case O(1) operations and deterministic recency
    /// order.
    Lru(Limits),
}

/// Sentinel index for empty links in [`SlotList`].
const NONE: u32 = u32::MAX;

/// Opaque handle identifying an entry inside an [`Evictor`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Handle(u32);

impl Handle {
    /// Placeholder handle used by [`Policy::NoEviction`].
    const DUMMY: Self = Self(NONE);
}

#[derive(Debug)]
enum Slot<K> {
    Occupied {
        key: K,
        cost: usize,
        prev: u32,
        next: u32,
        visited: bool,
    },
    Vacant {
        next_free: u32,
    },
}

/// Safe `u32`-indexed doubly-linked slab supporting O(1) front insertion,
/// front promotion, arbitrary removal, and slot reuse.
#[derive(Debug)]
struct SlotList<K> {
    slots: Vec<Slot<K>>,
    free_head: u32,
    head: u32,
    tail: u32,
    len: usize,
    accounted_bytes: u128,
}

impl<K> SlotList<K> {
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            free_head: NONE,
            head: NONE,
            tail: NONE,
            len: 0,
            accounted_bytes: 0,
        }
    }

    fn push_front(&mut self, key: K, cost: usize) -> io::Result<Handle> {
        let idx = if self.free_head != NONE {
            let idx = self.free_head;
            let next_free = match self.slots[idx as usize] {
                Slot::Vacant { next_free } => next_free,
                Slot::Occupied { .. } => unreachable!("freelist contains occupied slot"),
            };
            self.free_head = next_free;
            self.slots[idx as usize] = Slot::Occupied {
                key,
                cost,
                prev: NONE,
                next: self.head,
                visited: false,
            };
            idx
        } else {
            let Ok(idx) = u32::try_from(self.slots.len()) else {
                return Err(io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    "cache slot table reached maximum capacity",
                ));
            };
            if idx == NONE {
                return Err(io::Error::new(
                    io::ErrorKind::OutOfMemory,
                    "cache slot table reached maximum capacity",
                ));
            }
            self.slots.push(Slot::Occupied {
                key,
                cost,
                prev: NONE,
                next: self.head,
                visited: false,
            });
            idx
        };

        if self.head != NONE {
            self.set_prev(self.head, idx);
        } else {
            self.tail = idx;
        }
        self.head = idx;
        self.len += 1;
        self.accounted_bytes += cost as u128;
        Ok(Handle(idx))
    }

    fn move_to_front(&mut self, handle: Handle) {
        let idx = handle.0;
        if self.head == idx {
            return;
        }
        let (prev, next) = match self.slots[idx as usize] {
            Slot::Occupied { prev, next, .. } => (prev, next),
            Slot::Vacant { .. } => unreachable!("move_to_front called on vacant slot"),
        };
        debug_assert_ne!(prev, NONE);
        self.set_next(prev, next);
        if next != NONE {
            self.set_prev(next, prev);
        } else {
            self.tail = prev;
        }

        let old_head = self.head;
        self.set_prev(old_head, idx);
        match &mut self.slots[idx as usize] {
            Slot::Occupied { prev, next, .. } => {
                *prev = NONE;
                *next = old_head;
            }
            Slot::Vacant { .. } => unreachable!(),
        }
        self.head = idx;
    }

    fn remove(&mut self, handle: Handle) -> (K, usize) {
        let idx = handle.0;
        let old = mem::replace(
            &mut self.slots[idx as usize],
            Slot::Vacant {
                next_free: self.free_head,
            },
        );
        self.free_head = idx;

        let Slot::Occupied {
            key,
            cost,
            prev,
            next,
            ..
        } = old
        else {
            unreachable!("remove called on vacant slot");
        };

        if prev != NONE {
            self.set_next(prev, next);
        } else {
            self.head = next;
        }
        if next != NONE {
            self.set_prev(next, prev);
        } else {
            self.tail = prev;
        }

        self.len -= 1;
        self.accounted_bytes -= cost as u128;
        (key, cost)
    }

    fn prev(&self, idx: u32) -> u32 {
        match self.slots[idx as usize] {
            Slot::Occupied { prev, .. } => prev,
            Slot::Vacant { .. } => unreachable!("prev called on vacant slot"),
        }
    }

    fn set_prev(&mut self, idx: u32, new_prev: u32) {
        match &mut self.slots[idx as usize] {
            Slot::Occupied { prev, .. } => *prev = new_prev,
            Slot::Vacant { .. } => unreachable!("set_prev called on vacant slot"),
        }
    }

    fn set_next(&mut self, idx: u32, new_next: u32) {
        match &mut self.slots[idx as usize] {
            Slot::Occupied { next, .. } => *next = new_next,
            Slot::Vacant { .. } => unreachable!("set_next called on vacant slot"),
        }
    }

    fn set_visited(&mut self, idx: u32, value: bool) {
        match &mut self.slots[idx as usize] {
            Slot::Occupied { visited, .. } => *visited = value,
            Slot::Vacant { .. } => unreachable!("set_visited called on vacant slot"),
        }
    }

    fn clear(&mut self) {
        self.slots.clear();
        self.free_head = NONE;
        self.head = NONE;
        self.tail = NONE;
        self.len = 0;
        self.accounted_bytes = 0;
    }

    #[cfg(test)]
    fn check_invariants(&self) {
        if self.len == 0 {
            assert_eq!(self.head, NONE);
            assert_eq!(self.tail, NONE);
            assert_eq!(self.accounted_bytes, 0);
        } else {
            assert_ne!(self.head, NONE);
            assert_ne!(self.tail, NONE);
        }

        // Walk forward from head -> tail.
        let mut forward = Vec::with_capacity(self.len);
        let mut sum_bytes: u128 = 0;
        let mut cur = self.head;
        let mut expected_prev = NONE;
        while cur != NONE {
            assert!(forward.len() < self.slots.len(), "cycle in forward links");
            match self.slots[cur as usize] {
                Slot::Occupied {
                    cost, prev, next, ..
                } => {
                    assert_eq!(prev, expected_prev);
                    sum_bytes += cost as u128;
                    forward.push(cur);
                    expected_prev = cur;
                    cur = next;
                }
                Slot::Vacant { .. } => panic!("vacant slot reachable from head"),
            }
        }
        assert_eq!(expected_prev, self.tail);
        assert_eq!(forward.len(), self.len);
        assert_eq!(sum_bytes, self.accounted_bytes);

        // Walk backward from tail -> head.
        let mut backward = Vec::with_capacity(self.len);
        let mut cur = self.tail;
        let mut expected_next = NONE;
        while cur != NONE {
            assert!(backward.len() < self.slots.len(), "cycle in backward links");
            match self.slots[cur as usize] {
                Slot::Occupied { prev, next, .. } => {
                    assert_eq!(next, expected_next);
                    backward.push(cur);
                    expected_next = cur;
                    cur = prev;
                }
                Slot::Vacant { .. } => panic!("vacant slot reachable from tail"),
            }
        }
        assert_eq!(expected_next, self.head);
        backward.reverse();
        assert_eq!(forward, backward);

        // Walk freelist and verify every slot is accounted for once.
        let mut free_count = 0usize;
        let mut cur = self.free_head;
        while cur != NONE {
            assert!(free_count < self.slots.len(), "cycle in freelist");
            match self.slots[cur as usize] {
                Slot::Vacant { next_free } => {
                    free_count += 1;
                    cur = next_free;
                }
                Slot::Occupied { .. } => panic!("occupied slot reachable from freelist"),
            }
        }
        assert_eq!(self.len + free_count, self.slots.len());
    }
}

/// Internal runtime-dispatched eviction state shared by `HashCache` and
/// `BTreeCache`.
#[derive(Debug)]
pub(crate) struct Evictor<K>(EvictorInner<K>);

#[derive(Debug)]
enum EvictorInner<K> {
    NoEviction,
    Sieve {
        limits: Limits,
        list: SlotList<K>,
        hand: u32,
    },
    Lru {
        limits: Limits,
        list: SlotList<K>,
    },
}

impl<K> Evictor<K> {
    /// Creates an evictor implementing `policy`.
    pub(crate) fn new(policy: Policy) -> Self {
        Self(match policy {
            Policy::NoEviction => EvictorInner::NoEviction,
            Policy::Sieve(limits) => EvictorInner::Sieve {
                limits,
                list: SlotList::new(),
                hand: NONE,
            },
            Policy::Lru(limits) => EvictorInner::Lru {
                limits,
                list: SlotList::new(),
            },
        })
    }

    /// Returns the configured [`Policy`].
    pub(crate) fn policy(&self) -> Policy {
        match &self.0 {
            EvictorInner::NoEviction => Policy::NoEviction,
            EvictorInner::Sieve { limits, .. } => Policy::Sieve(*limits),
            EvictorInner::Lru { limits, .. } => Policy::Lru(*limits),
        }
    }

    /// Returns whether a single entry of byte cost `cost` can ever fit under
    /// the configured limits.
    pub(crate) fn can_fit(&self, cost: usize) -> bool {
        let limits = match &self.0 {
            EvictorInner::NoEviction => return true,
            EvictorInner::Sieve { limits, .. } | EvictorInner::Lru { limits, .. } => limits,
        };
        if limits.max_entries == Some(0) {
            return false;
        }
        if limits.max_bytes.is_some_and(|max| cost > max) {
            return false;
        }
        true
    }

    /// Returns `true` if adding one entry of byte cost `cost` would exceed the
    /// configured limits and at least one existing entry is available to evict.
    pub(crate) fn needs_eviction(&self, cost: usize) -> bool {
        let (limits, list) = match &self.0 {
            EvictorInner::NoEviction => return false,
            EvictorInner::Sieve { limits, list, .. } | EvictorInner::Lru { limits, list } => {
                (limits, list)
            }
        };
        if list.len == 0 {
            return false;
        }
        if limits.max_entries.is_some_and(|max| list.len >= max) {
            return true;
        }
        if limits
            .max_bytes
            .is_some_and(|max| list.accounted_bytes + (cost as u128) > (max as u128))
        {
            return true;
        }
        false
    }

    /// Evicts one victim according to the active policy and returns its key.
    pub(crate) fn evict_one(&mut self) -> Option<K> {
        match &mut self.0 {
            EvictorInner::NoEviction => None,
            EvictorInner::Lru { list, .. } => {
                if list.tail == NONE {
                    return None;
                }
                let (key, _) = list.remove(Handle(list.tail));
                Some(key)
            }
            EvictorInner::Sieve { list, hand, .. } => {
                if list.len == 0 {
                    return None;
                }
                let mut cursor = if *hand == NONE { list.tail } else { *hand };
                loop {
                    debug_assert_ne!(cursor, NONE);
                    let (visited, prev) = match list.slots[cursor as usize] {
                        Slot::Occupied { visited, prev, .. } => (visited, prev),
                        Slot::Vacant { .. } => {
                            unreachable!("SIEVE hand pointed at vacant slot")
                        }
                    };
                    if visited {
                        list.set_visited(cursor, false);
                        cursor = if prev == NONE { list.tail } else { prev };
                    } else {
                        *hand = prev;
                        let (key, _) = list.remove(Handle(cursor));
                        return Some(key);
                    }
                }
            }
        }
    }

    /// Registers a newly inserted entry. `make_key` is only invoked by bounded
    /// policies that track keys internally; `NoEviction` skips cloning.
    pub(crate) fn on_insert_with(
        &mut self,
        cost: usize,
        make_key: impl FnOnce() -> K,
    ) -> io::Result<Handle> {
        match &mut self.0 {
            EvictorInner::NoEviction => Ok(Handle::DUMMY),
            EvictorInner::Sieve { list, .. } | EvictorInner::Lru { list, .. } => {
                list.push_front(make_key(), cost)
            }
        }
    }

    /// Records a cache hit on the entry identified by `handle`.
    pub(crate) fn on_hit(&mut self, handle: Handle) {
        match &mut self.0 {
            EvictorInner::NoEviction => {}
            EvictorInner::Sieve { list, .. } => list.set_visited(handle.0, true),
            EvictorInner::Lru { list, .. } => list.move_to_front(handle),
        }
    }

    /// Records a cache hit on `handle` only if `handle` currently refers to an
    /// occupied slot whose stored key satisfies `pred`.
    ///
    /// Returns `true` if the hit was recorded (or under `Policy::NoEviction`),
    /// and `false` if the slot was removed, cleared, or recycled for a
    /// different entry.
    #[allow(dead_code)] // Used by concurrent caches (step 3.4 / 3.6).
    pub(crate) fn on_hit_if(&mut self, handle: Handle, pred: impl FnOnce(&K) -> bool) -> bool {
        match &mut self.0 {
            EvictorInner::NoEviction => true,
            EvictorInner::Sieve { list, .. } => {
                let Some(Slot::Occupied { key, visited, .. }) =
                    list.slots.get_mut(handle.0 as usize)
                else {
                    return false;
                };
                if pred(key) {
                    *visited = true;
                    true
                } else {
                    false
                }
            }
            EvictorInner::Lru { list, .. } => {
                let Some(Slot::Occupied { key, .. }) = list.slots.get(handle.0 as usize) else {
                    return false;
                };
                if pred(key) {
                    list.move_to_front(handle);
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Unlinks an entry removed explicitly or detected as OS-reclaimed.
    pub(crate) fn on_remove(&mut self, handle: Handle) {
        match &mut self.0 {
            EvictorInner::NoEviction => {}
            EvictorInner::Sieve { list, hand, .. } => {
                if *hand == handle.0 {
                    *hand = list.prev(handle.0);
                }
                let _ = list.remove(handle);
            }
            EvictorInner::Lru { list, .. } => {
                let _ = list.remove(handle);
            }
        }
    }

    /// Drops all tracked entries.
    pub(crate) fn clear(&mut self) {
        match &mut self.0 {
            EvictorInner::NoEviction => {}
            EvictorInner::Sieve { list, hand, .. } => {
                list.clear();
                *hand = NONE;
            }
            EvictorInner::Lru { list, .. } => list.clear(),
        }
    }

    /// Verifies all internal data-structure invariants (tests only).
    #[cfg(test)]
    pub(crate) fn check_invariants(&self) {
        match &self.0 {
            EvictorInner::NoEviction => {}
            EvictorInner::Lru { list, .. } => list.check_invariants(),
            EvictorInner::Sieve { list, hand, .. } => {
                list.check_invariants();
                if *hand != NONE {
                    assert!(
                        matches!(list.slots[*hand as usize], Slot::Occupied { .. }),
                        "SIEVE hand points to vacant slot"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, VecDeque};

    #[test]
    fn no_eviction_never_evicts_and_skips_key_clone() {
        let mut ev: Evictor<u32> = Evictor::new(Policy::NoEviction);
        assert_eq!(ev.policy(), Policy::NoEviction);
        assert!(ev.can_fit(usize::MAX));
        assert!(!ev.needs_eviction(usize::MAX));
        assert_eq!(ev.evict_one(), None);

        let h = ev
            .on_insert_with(4096, || panic!("NoEviction must not clone keys"))
            .unwrap();
        ev.on_hit(h);
        ev.on_remove(h);
        ev.clear();
        ev.check_invariants();
    }

    #[test]
    fn limits_reject_oversized_and_zero_entry_budget() {
        let zero_entries: Evictor<u32> = Evictor::new(Policy::Lru(Limits::entries(0)));
        assert!(!zero_entries.can_fit(EMPTY_ENTRY_OVERHEAD));

        let byte_limited: Evictor<u32> = Evictor::new(Policy::Sieve(Limits::bytes(8192)));
        assert!(byte_limited.can_fit(8192));
        assert!(!byte_limited.can_fit(8193));
        assert!(byte_limited.can_fit(entry_cost(0)));
    }

    #[test]
    fn lru_eviction_order_and_hit_promotion() {
        let mut ev = Evictor::new(Policy::Lru(Limits::entries(3)));
        let h1 = ev.on_insert_with(4096, || 1u32).unwrap();
        let h2 = ev.on_insert_with(4096, || 2u32).unwrap();
        let h3 = ev.on_insert_with(4096, || 3u32).unwrap();
        ev.check_invariants();

        // Hit 1 so recency order becomes [1, 3, 2].
        ev.on_hit(h1);
        ev.check_invariants();
        assert!(ev.needs_eviction(4096));
        assert_eq!(ev.evict_one(), Some(2));
        ev.check_invariants();

        // Removing middle/head entries works cleanly.
        ev.on_remove(h3);
        ev.check_invariants();
        assert_eq!(ev.evict_one(), Some(1));
        assert_eq!(ev.evict_one(), None);
        let _ = h2;
    }

    #[test]
    fn sieve_quick_demotion_retains_visited_old_entry() {
        let mut ev = Evictor::new(Policy::Sieve(Limits::entries(3)));
        let ha = ev.on_insert_with(4096, || 'a').unwrap();
        let _hb = ev.on_insert_with(4096, || 'b').unwrap();
        let _hc = ev.on_insert_with(4096, || 'c').unwrap();

        // Mark 'a' visited: list head->tail is [c(0), b(0), a(1)].
        ev.on_hit(ha);

        // Insert 'd': hand sweeps 'a' (clears visited), evicts 'b', hand='c'.
        assert_eq!(ev.evict_one(), Some('b'));
        let _hd = ev.on_insert_with(4096, || 'd').unwrap();
        ev.check_invariants();

        // Insert 'e': hand is at 'c' (unvisited), evicts 'c', hand='d'.
        assert_eq!(ev.evict_one(), Some('c'));
        let _he = ev.on_insert_with(4096, || 'e').unwrap();
        ev.check_invariants();

        // Insert 'f': hand is at 'd' (newly inserted one-hit wonder!), evicts 'd'!
        // 'a' survives despite being the oldest entry.
        assert_eq!(ev.evict_one(), Some('d'));
        let _hf = ev.on_insert_with(4096, || 'f').unwrap();
        ev.check_invariants();
    }

    #[test]
    fn sieve_out_of_order_removal_advances_hand_safely() {
        let mut ev = Evictor::new(Policy::Sieve(Limits::entries(3)));
        let ha = ev.on_insert_with(4096, || 'a').unwrap();
        let _hb = ev.on_insert_with(4096, || 'b').unwrap();
        let hc = ev.on_insert_with(4096, || 'c').unwrap();

        ev.on_hit(ha);
        // Evicting 'b' leaves hand pointing directly at 'c' (which is head).
        assert_eq!(ev.evict_one(), Some('b'));
        ev.check_invariants();

        // Out-of-order remove 'c' while hand == 'c' (head -> prev == NONE).
        ev.on_remove(hc);
        ev.check_invariants();

        // Next eviction wraps cleanly to tail ('a') without panicking.
        assert_eq!(ev.evict_one(), Some('a'));
        assert_eq!(ev.evict_one(), None);
        ev.check_invariants();
    }

    #[test]
    fn sieve_all_visited_still_terminates_and_evicts() {
        let mut ev = Evictor::new(Policy::Sieve(Limits::entries(1)));
        let ha = ev.on_insert_with(4096, || 'a').unwrap();
        ev.on_hit(ha);
        assert_eq!(ev.evict_one(), Some('a'));
        ev.check_invariants();
    }

    #[test]
    fn variable_size_byte_budget_evicts_multiple_victims() {
        let mut ev = Evictor::new(Policy::Lru(Limits::bytes(16384)));
        for k in 0..4u32 {
            ev.on_insert_with(4096, || k).unwrap();
        }
        // New 12288-byte entry needs 3 victims evicted (leaving 4096 + 12288 = 16384).
        let mut evicted = Vec::new();
        while ev.needs_eviction(12288) {
            evicted.push(ev.evict_one().unwrap());
        }
        assert_eq!(evicted, vec![0, 1, 2]);
        ev.on_insert_with(12288, || 99u32).unwrap();
        ev.check_invariants();
        assert!(!ev.needs_eviction(0));
    }

    #[test]
    fn randomized_lru_matches_reference_model() {
        // Deterministic LCG PRNG for reproducible fuzzing.
        let mut seed: u64 = 0x5eed_cafe_1234_5678;
        let mut next_u32 = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 32) as u32
        };

        let max_bytes = 32 * 4096;
        let max_entries = 12;
        let mut ev = Evictor::new(Policy::Lru(Limits::both(max_bytes, max_entries)));
        let mut handles: HashMap<u32, (Handle, usize)> = HashMap::new();
        // Reference: front = MRU, back = LRU.
        let mut order: VecDeque<(u32, usize)> = VecDeque::new();
        let mut ref_bytes: usize = 0;

        for _ in 0..2000 {
            let op = next_u32() % 10;
            let key = next_u32() % 30;
            if op < 5 {
                // Insert / overwrite with variable cost (0..=8 pages).
                let pages = (next_u32() % 9) as usize;
                let cost = entry_cost(pages * 4096);
                if let Some((h, old_cost)) = handles.remove(&key) {
                    ev.on_remove(h);
                    let pos = order.iter().position(|&(k, _)| k == key).unwrap();
                    order.remove(pos);
                    ref_bytes -= old_cost;
                }
                if ev.can_fit(cost) {
                    while ev.needs_eviction(cost) {
                        let victim = ev.evict_one().unwrap();
                        let (_, v_cost) = handles.remove(&victim).unwrap();
                        let (ref_victim, ref_v_cost) = order.pop_back().unwrap();
                        assert_eq!(victim, ref_victim);
                        assert_eq!(v_cost, ref_v_cost);
                        ref_bytes -= ref_v_cost;
                    }
                    let h = ev.on_insert_with(cost, || key).unwrap();
                    handles.insert(key, (h, cost));
                    order.push_front((key, cost));
                    ref_bytes += cost;
                }
            } else if op < 8 {
                // Hit
                if let Some(&(h, cost)) = handles.get(&key) {
                    ev.on_hit(h);
                    let pos = order.iter().position(|&(k, _)| k == key).unwrap();
                    order.remove(pos);
                    order.push_front((key, cost));
                }
            } else {
                // Arbitrary remove (simulating explicit remove or OS reclamation)
                if let Some((h, old_cost)) = handles.remove(&key) {
                    ev.on_remove(h);
                    let pos = order.iter().position(|&(k, _)| k == key).unwrap();
                    order.remove(pos);
                    ref_bytes -= old_cost;
                }
            }

            ev.check_invariants();
            assert!(order.len() <= max_entries);
            assert!(ref_bytes <= max_bytes);
            assert_eq!(handles.len(), order.len());
        }
    }

    #[test]
    fn randomized_sieve_preserves_invariants_and_limits() {
        let mut seed: u64 = 0xdead_beef_9876_5432;
        let mut next_u32 = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 32) as u32
        };

        let max_bytes = 24 * 4096;
        let max_entries = 10;
        let mut ev = Evictor::new(Policy::Sieve(Limits::both(max_bytes, max_entries)));
        let mut handles: HashMap<u32, (Handle, usize)> = HashMap::new();
        let mut total_bytes: usize = 0;

        for _ in 0..2000 {
            let op = next_u32() % 10;
            let key = next_u32() % 25;
            if op < 5 {
                let pages = (next_u32() % 7) as usize;
                let cost = entry_cost(pages * 4096);
                if let Some((h, old_cost)) = handles.remove(&key) {
                    ev.on_remove(h);
                    total_bytes -= old_cost;
                }
                if ev.can_fit(cost) {
                    while ev.needs_eviction(cost) {
                        let victim = ev.evict_one().unwrap();
                        let (_, v_cost) = handles.remove(&victim).unwrap();
                        total_bytes -= v_cost;
                    }
                    let h = ev.on_insert_with(cost, || key).unwrap();
                    handles.insert(key, (h, cost));
                    total_bytes += cost;
                }
            } else if op < 8 {
                if let Some(&(h, _)) = handles.get(&key) {
                    ev.on_hit(h);
                }
            } else if op < 9 {
                if let Some((h, old_cost)) = handles.remove(&key) {
                    ev.on_remove(h);
                    total_bytes -= old_cost;
                }
            } else {
                ev.clear();
                handles.clear();
                total_bytes = 0;
            }

            ev.check_invariants();
            assert!(handles.len() <= max_entries);
            assert!(total_bytes <= max_bytes);
        }
    }

    #[test]
    fn on_hit_if_guards_against_vacant_cleared_and_recycled_slots() {
        // NoEviction returns true without invoking the predicate.
        let mut no_ev: Evictor<(u32, u64)> = Evictor::new(Policy::NoEviction);
        let dummy = no_ev
            .on_insert_with(4096, || panic!("NoEviction must not clone"))
            .unwrap();
        assert!(no_ev.on_hit_if(dummy, |_| panic!("NoEviction must not inspect key")));

        for policy in [
            Policy::Lru(Limits::entries(2)),
            Policy::Sieve(Limits::entries(2)),
        ] {
            let mut ev: Evictor<(u32, u64)> = Evictor::new(policy);
            let h1 = ev.on_insert_with(4096, || (1, 100)).unwrap();
            let h2 = ev.on_insert_with(4096, || (2, 200)).unwrap();

            // Matching generation succeeds and protects entry 1 from eviction.
            assert!(ev.on_hit_if(h1, |&(_, id)| id == 100));
            // Mismatched generation is ignored.
            assert!(!ev.on_hit_if(h2, |&(_, id)| id == 999));

            // Entry 2 is evicted while entry 1 survives.
            assert_eq!(ev.evict_one(), Some((2, 200)));
            // Vacant slot returns false safely.
            assert!(!ev.on_hit_if(h2, |_| true));

            // Reusing h2's slot for a new generation rejects stale id 200.
            let h3 = ev.on_insert_with(4096, || (3, 300)).unwrap();
            assert_eq!(h3, h2);
            assert!(!ev.on_hit_if(h2, |&(_, id)| id == 200));
            assert!(ev.on_hit_if(h2, |&(_, id)| id == 300));

            // Cleared evictor returns false without panicking.
            ev.clear();
            assert!(!ev.on_hit_if(h1, |_| true));
            assert!(!ev.on_hit_if(Handle::DUMMY, |_| true));
            ev.check_invariants();
        }
    }
}
