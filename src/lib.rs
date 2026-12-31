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

//! OS-reclaimable byte-slice cache backed by `madvise(MADV_FREE)` and
//! operating-system equivalents.
//!
//! Cached byte slices live in discardable virtual memory that the kernel may
//! reclaim under memory pressure, while book-keeping structures live in normal
//! memory. Reads copy the requested subslice and verify that the backing pages
//! were not reclaimed. Use `insert` to copy an existing slice, or
//! [`HashCache::insert_with`] and [`BTreeCache::insert_with`] to write
//! directly into the mapping before it becomes reclaimable. Their
//! `try_insert_with` variants accept fallible initializers.
//!
//! Two cache containers are provided at the crate root using the platform
//! default backend:
//! * [`HashCache`], backed by [`std::collections::HashMap`];
//! * [`BTreeCache`], backed by [`std::collections::BTreeMap`].
//!
//! The optional `typed` feature adds `typed::HashCache` and
//! `typed::BTreeCache` for fixed-size values, slices, and slice-tailed structs.
//!
//! For multithreaded and async applications, [`concurrent`] provides
//! lock-free-data caches ([`concurrent::HashCache`], [`concurrent::BTreeCache`],
//! and optional `concurrent::DashCache` behind `--features dashmap`) and
//! sibling [`concurrent::SyncCache`] / [`concurrent::AsyncCache`] traits.
//!
//! Specific platform backends are also exported under OS submodules (such as
//! `linux::madvise`, `macos::{madvise, mach}`, and `windows::{mem_reset,
//! offer}`) so callers and benchmarks can select or compare implementations
//! directly.
//!
//! All `unsafe` OS calls are confined to the internal `sys` module; the cache
//! and eviction logic are `#![forbid(unsafe_code)]`.

mod cache;
pub mod concurrent;
mod evict;
mod sys;

#[cfg(feature = "typed")]
pub mod typed;

use std::collections::hash_map::RandomState;

pub use evict::{Limits, Policy};
pub use sys::{Backend, DefaultBackend, OutOfBounds};

/// Platform-default [`HashMap`](std::collections::HashMap)-backed cache.
pub type HashCache<K, S = RandomState> = cache::HashCache<K, S, DefaultBackend>;

/// Platform-default [`BTreeMap`](std::collections::BTreeMap)-backed cache.
pub type BTreeCache<K> = cache::BTreeCache<K, DefaultBackend>;

/// Backend-generic cache types for callers that parameterize over [`Backend`].
pub mod generic {
    pub use crate::cache::{BTreeCache, HashCache};
}

/// Linux / Android discardable-memory cache backends.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub mod linux {
    /// Linux `mmap` + `madvise(..., MADV_FREE)` sentinel-verified backend.
    pub mod madvise {
        use std::collections::hash_map::RandomState;

        /// Storage backend type for Linux `madvise(..., MADV_FREE)`.
        pub type Backend = crate::sys::Madvise;

        /// [`HashMap`](std::collections::HashMap)-backed cache using Linux
        /// `madvise(..., MADV_FREE)`.
        pub type HashCache<K, S = RandomState> = crate::cache::HashCache<K, S, Backend>;

        /// [`BTreeMap`](std::collections::BTreeMap)-backed cache using Linux
        /// `madvise(..., MADV_FREE)`.
        pub type BTreeCache<K> = crate::cache::BTreeCache<K, Backend>;
    }
}

/// macOS discardable-memory cache backends.
///
/// Both [`macos::madvise`] (`madvise(..., MADV_FREE_REUSABLE)`) and
/// [`macos::mach`] (`mach_vm_allocate` + `mach_vm_purgable_control`) are
/// always compiled and exported on macOS. By default [`macos::madvise`] backs
/// the crate-root [`crate::HashCache`] and [`crate::BTreeCache`] aliases;
/// enabling the `macos-mach` Cargo feature selects [`macos::mach`] instead.
#[cfg(target_os = "macos")]
pub mod macos {
    /// macOS `mmap` + `madvise(..., MADV_FREE_REUSABLE)` sentinel-verified
    /// backend.
    pub mod madvise {
        use std::collections::hash_map::RandomState;

        /// Storage backend type for macOS `madvise(..., MADV_FREE_REUSABLE)`.
        pub type Backend = crate::sys::Madvise;

        /// [`HashMap`](std::collections::HashMap)-backed cache using macOS
        /// `madvise(..., MADV_FREE_REUSABLE)`.
        pub type HashCache<K, S = RandomState> = crate::cache::HashCache<K, S, Backend>;

        /// [`BTreeMap`](std::collections::BTreeMap)-backed cache using macOS
        /// `madvise(..., MADV_FREE_REUSABLE)`.
        pub type BTreeCache<K> = crate::cache::BTreeCache<K, Backend>;
    }

    /// macOS Mach purgeable memory backend (`mach_vm_allocate` +
    /// `mach_vm_purgable_control`).
    pub mod mach {
        use std::collections::hash_map::RandomState;

        /// Storage backend type for macOS Mach purgeable memory.
        pub type Backend = crate::sys::Mach;

        /// [`HashMap`](std::collections::HashMap)-backed cache using macOS
        /// Mach purgeable memory.
        pub type HashCache<K, S = RandomState> = crate::cache::HashCache<K, S, Backend>;

        /// [`BTreeMap`](std::collections::BTreeMap)-backed cache using macOS
        /// Mach purgeable memory.
        pub type BTreeCache<K> = crate::cache::BTreeCache<K, Backend>;
    }
}

/// Windows discardable-memory cache backends (Windows 8.1+ / Windows 10+).
///
/// Both [`windows::mem_reset`] (`VirtualAlloc(..., MEM_RESET)`) and
/// [`windows::offer`] (`OfferVirtualMemory` / `ReclaimVirtualMemory`) are
/// always compiled and exported on Windows. By default [`windows::mem_reset`]
/// backs the crate-root [`crate::HashCache`] and [`crate::BTreeCache`]
/// aliases; enabling the `windows-offer` Cargo feature selects
/// [`windows::offer`] instead.
#[cfg(windows)]
pub mod windows {
    /// Windows `VirtualAlloc(..., MEM_RESET)` sentinel-verified backend.
    pub mod mem_reset {
        use std::collections::hash_map::RandomState;

        /// Storage backend type for Windows `VirtualAlloc(..., MEM_RESET)`.
        pub type Backend = crate::sys::Madvise;

        /// [`HashMap`](std::collections::HashMap)-backed cache using Windows
        /// `VirtualAlloc(..., MEM_RESET)`.
        pub type HashCache<K, S = RandomState> = crate::cache::HashCache<K, S, Backend>;

        /// [`BTreeMap`](std::collections::BTreeMap)-backed cache using Windows
        /// `VirtualAlloc(..., MEM_RESET)`.
        pub type BTreeCache<K> = crate::cache::BTreeCache<K, Backend>;
    }

    /// Windows `OfferVirtualMemory` / `ReclaimVirtualMemory` backend.
    pub mod offer {
        use std::collections::hash_map::RandomState;

        /// Storage backend type for Windows `OfferVirtualMemory` /
        /// `ReclaimVirtualMemory`.
        pub type Backend = crate::sys::WinOffer;

        /// [`HashMap`](std::collections::HashMap)-backed cache using Windows
        /// `OfferVirtualMemory` / `ReclaimVirtualMemory`.
        pub type HashCache<K, S = RandomState> = crate::cache::HashCache<K, S, Backend>;

        /// [`BTreeMap`](std::collections::BTreeMap)-backed cache using Windows
        /// `OfferVirtualMemory` / `ReclaimVirtualMemory`.
        pub type BTreeCache<K> = crate::cache::BTreeCache<K, Backend>;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_and_platform_aliases_infer_types() {
        let mut h = HashCache::new(Policy::NoEviction);
        h.insert("k", b"v").unwrap();
        assert_eq!(h.get("k").as_deref(), Some(b"v".as_slice()));

        let mut b = BTreeCache::new(Policy::NoEviction);
        b.insert(&1u32, b"v").unwrap();
        assert_eq!(b.get(&1).as_deref(), Some(b"v".as_slice()));

        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            let mut lh = linux::madvise::HashCache::new(Policy::NoEviction);
            lh.insert("k", b"v").unwrap();
            assert_eq!(lh.get("k").as_deref(), Some(b"v".as_slice()));

            let mut lb = linux::madvise::BTreeCache::new(Policy::NoEviction);
            lb.insert(&1u32, b"v").unwrap();
            assert_eq!(lb.get(&1).as_deref(), Some(b"v".as_slice()));
        }

        #[cfg(target_os = "macos")]
        {
            let mut mh = macos::madvise::HashCache::new(Policy::NoEviction);
            mh.insert("k", b"v").unwrap();
            assert_eq!(mh.get("k").as_deref(), Some(b"v".as_slice()));

            let mut mb = macos::madvise::BTreeCache::new(Policy::NoEviction);
            mb.insert(&1u32, b"v").unwrap();
            assert_eq!(mb.get(&1).as_deref(), Some(b"v".as_slice()));

            let mut ph = macos::mach::HashCache::new(Policy::NoEviction);
            ph.insert("k", b"v").unwrap();
            assert_eq!(ph.get("k").as_deref(), Some(b"v".as_slice()));

            let mut pb = macos::mach::BTreeCache::new(Policy::NoEviction);
            pb.insert(&1u32, b"v").unwrap();
            assert_eq!(pb.get(&1).as_deref(), Some(b"v".as_slice()));
        }

        #[cfg(windows)]
        {
            let mut rh = windows::mem_reset::HashCache::new(Policy::NoEviction);
            rh.insert("k", b"v").unwrap();
            assert_eq!(rh.get("k").as_deref(), Some(b"v".as_slice()));

            let mut rb = windows::mem_reset::BTreeCache::new(Policy::NoEviction);
            rb.insert(&1u32, b"v").unwrap();
            assert_eq!(rb.get(&1).as_deref(), Some(b"v".as_slice()));

            let mut oh = windows::offer::HashCache::new(Policy::NoEviction);
            oh.insert("k", b"v").unwrap();
            assert_eq!(oh.get("k").as_deref(), Some(b"v".as_slice()));

            let mut ob = windows::offer::BTreeCache::new(Policy::NoEviction);
            ob.insert(&1u32, b"v").unwrap();
            assert_eq!(ob.get(&1).as_deref(), Some(b"v".as_slice()));
        }
    }
}
