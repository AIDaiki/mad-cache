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

//! Platform-specific discardable memory backends.
//!
//! All `unsafe` operating-system calls in `mad-cache` are confined to the
//! submodules beneath `src/sys/`. This module itself contains no `unsafe` code
//! and exposes only safe opaque backend types and the sealed [`Backend`]
//! marker trait to the rest of the crate.

use std::fmt;
use std::io;
#[cfg(any(target_os = "macos", windows))]
use std::sync::Mutex;

/// Minimum page size, and thus guaranteed alignment of non-empty mappings.
pub(crate) const MIN_PAGE_SIZE: usize = 4096;

#[cfg(target_os = "macos")]
pub(crate) mod mach;
#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
))]
pub(crate) mod madvise;
#[cfg(windows)]
pub(crate) mod win_offer;

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
)))]
compile_error!("mad-cache supports Linux, Android, macOS, and Windows (8.1+ / 10+)");

/// A requested range exceeds the cached slice. Units are bytes for byte
/// caches and trailing elements for typed caches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutOfBounds {
    /// Requested starting offset.
    pub offset: usize,
    /// Requested length.
    pub len: usize,
    /// Total length of the cached slice.
    pub slice_len: usize,
}

impl fmt::Display for OutOfBounds {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "requested range {}..+{len} exceeds cached slice length {}",
            self.offset,
            self.slice_len,
            len = self.len,
        )
    }
}

impl std::error::Error for OutOfBounds {}

pub(crate) mod sealed {
    use std::fmt;
    use std::io;

    use super::OutOfBounds;

    /// Non-discardable OS mapping owned during production and pinned reads
    /// before being sealed into [`Self::Shared`].
    #[allow(dead_code)] // Used by the concurrent cache module (step 3.4).
    pub trait PinnedStorage: Sized + Send + Sync + fmt::Debug {
        /// Shared discardable storage produced when sealing completes.
        type Shared: SharedStorage;

        /// Allocates a zero-initialized non-discardable OS mapping of `len`
        /// bytes.
        fn new(len: usize) -> io::Result<Self>;

        /// Allocates a non-discardable OS mapping initialized from `data`.
        fn from_slice(data: &[u8]) -> io::Result<Self>;

        /// Returns the logical byte length of the slice.
        fn len(&self) -> usize;

        /// Returns the OS-mapped byte size of the region.
        fn mapped_len(&self) -> usize;

        /// Borrows the non-discardable mapping as an immutable slice.
        fn as_slice(&self) -> &[u8];

        /// Borrows the non-discardable mapping as a mutable slice.
        fn as_mut_slice(&mut self) -> &mut [u8];

        /// Consumes this non-discardable mapping and transitions it into
        /// OS-reclaimable shared storage.
        fn into_shared(self) -> io::Result<Self::Shared>;
    }

    /// Discardable storage supporting concurrent `&self` reads.
    #[allow(dead_code)] // Used by the concurrent cache module (step 3.4).
    pub trait SharedStorage: Sized + Send + Sync + fmt::Debug {
        /// Returns the logical byte length of the cached slice.
        fn len(&self) -> usize;

        /// Returns the OS-mapped byte size of the discardable region.
        fn mapped_len(&self) -> usize;

        /// Copies `self[offset..offset + dst.len()]` into `dst` and verifies
        /// that the backing memory covering that range was not reclaimed.
        fn read_range_shared(&self, offset: usize, dst: &mut [u8]) -> Result<bool, OutOfBounds>;

        /// Copies the entire slice into a newly allocated `Vec<u8>`, returning
        /// `None` if backing memory was reclaimed.
        fn read_all_shared(&self) -> Option<Vec<u8>> {
            let mut out = vec![0u8; self.len()];
            if self.read_range_shared(0, &mut out).ok()? {
                Some(out)
            } else {
                None
            }
        }

        /// Forces the OS to immediately discard all backing pages of this
        /// entry for testing.
        #[cfg(test)]
        fn force_discard_shared(&self);
    }

    /// Internal safe storage operations implemented by each discardable-memory
    /// backend.
    pub trait Storage: Sized + Send + Sync + fmt::Debug {
        /// Non-discardable staging mapping for two-phase initialization.
        type Pinned: PinnedStorage<Shared = Self::Shared>;

        /// Shared discardable storage supporting concurrent `&self` reads.
        type Shared: SharedStorage;

        /// Returns the OS-mapped byte length required for `len` logical bytes
        /// without performing any allocation.
        fn mapped_len_for(len: usize) -> io::Result<usize>;

        /// Copies `data` into freshly allocated discardable memory and marks it
        /// reclaimable by the OS.
        fn new(data: &[u8]) -> io::Result<Self>;

        /// Initializes exactly `len` zeroed bytes in the final mapping before
        /// allowing reclamation. No borrow of the mapping can escape `init`.
        fn new_with(len: usize, init: impl FnOnce(&mut [u8]) -> io::Result<()>)
        -> io::Result<Self>;

        /// Converts an owned discardable buffer into its shared concurrent
        /// form.
        #[allow(dead_code)] // Used by the concurrent cache module (step 3.4).
        fn into_shared(self) -> Self::Shared;

        /// Returns the logical byte length of the cached slice.
        fn len(&self) -> usize;

        /// Returns the OS-mapped byte size of the discardable region.
        fn mapped_len(&self) -> usize;

        /// Copies `self[offset..offset + dst.len()]` into `dst` and verifies
        /// that the backing memory covering that range was not reclaimed.
        fn read_range(&mut self, offset: usize, dst: &mut [u8]) -> Result<bool, OutOfBounds>;

        /// Copies the entire slice into a newly allocated `Vec<u8>`, returning
        /// `None` if backing memory was reclaimed.
        fn read_all(&mut self) -> Option<Vec<u8>>;

        /// Forces the OS to immediately discard all backing pages of this
        /// entry for testing.
        #[cfg(test)]
        fn force_discard(&mut self);
    }
}

/// Sealed marker trait implemented by `mad-cache`'s platform discardable-memory
/// backends.
///
/// This trait cannot be implemented outside this crate.
pub trait Backend: sealed::Storage {}

/// Shared range validation helper used by all backends.
fn check_range(offset: usize, len: usize, slice_len: usize) -> Result<(), OutOfBounds> {
    let valid_end = offset.checked_add(len).is_some_and(|end| end <= slice_len);
    if valid_end {
        Ok(())
    } else {
        Err(OutOfBounds {
            offset,
            len,
            slice_len,
        })
    }
}

/// Sentinel-verified discardable-memory backend.
///
/// Uses `madvise(..., MADV_FREE)` on Linux / Android,
/// `madvise(..., MADV_FREE_REUSABLE)` on macOS, and
/// `VirtualAlloc(..., MEM_RESET)` on Windows.
#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
))]
#[derive(Debug)]
pub struct Madvise(madvise::Discardable);

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
))]
#[derive(Debug)]
pub struct MadvisePinned(madvise::Pinned);

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
))]
impl sealed::PinnedStorage for MadvisePinned {
    type Shared = Madvise;

    fn new(len: usize) -> io::Result<Self> {
        madvise::Pinned::new(len).map(Self)
    }

    fn from_slice(data: &[u8]) -> io::Result<Self> {
        madvise::Pinned::from_slice(data).map(Self)
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn mapped_len(&self) -> usize {
        self.0.mapped_len()
    }

    fn as_slice(&self) -> &[u8] {
        self.0.as_slice()
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        self.0.as_mut_slice()
    }

    fn into_shared(self) -> io::Result<Madvise> {
        self.0.into_discardable().map(Madvise)
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
))]
impl Madvise {
    /// Forces the OS to immediately discard a single backing page for testing.
    #[cfg(test)]
    pub(crate) fn force_discard_page(&self, page_index: usize) {
        self.0.force_discard_page(page_index);
    }

    /// Returns the runtime OS page size used for this mapping.
    #[cfg(test)]
    pub(crate) fn page_size(&self) -> usize {
        self.0.page_size()
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
))]
impl sealed::SharedStorage for Madvise {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn mapped_len(&self) -> usize {
        self.0.mapped_len()
    }

    fn read_range_shared(&self, offset: usize, dst: &mut [u8]) -> Result<bool, OutOfBounds> {
        check_range(offset, dst.len(), self.0.len())?;
        Ok(self.0.read_range_checked(offset, dst))
    }

    #[cfg(test)]
    fn force_discard_shared(&self) {
        self.0.force_discard();
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
))]
impl sealed::Storage for Madvise {
    type Pinned = MadvisePinned;
    type Shared = Self;

    fn mapped_len_for(len: usize) -> io::Result<usize> {
        madvise::Discardable::mapped_len_for(len)
    }

    fn new(data: &[u8]) -> io::Result<Self> {
        madvise::Discardable::new(data).map(Self)
    }

    fn new_with(len: usize, init: impl FnOnce(&mut [u8]) -> io::Result<()>) -> io::Result<Self> {
        madvise::Discardable::new_with(len, init).map(Self)
    }

    fn into_shared(self) -> Self::Shared {
        self
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn mapped_len(&self) -> usize {
        self.0.mapped_len()
    }

    fn read_range(&mut self, offset: usize, dst: &mut [u8]) -> Result<bool, OutOfBounds> {
        check_range(offset, dst.len(), self.0.len())?;
        Ok(self.0.read_range_checked(offset, dst))
    }

    fn read_all(&mut self) -> Option<Vec<u8>> {
        let len = self.0.len();
        let mut out = vec![0u8; len];
        if self.0.read_range_checked(0, &mut out) {
            Some(out)
        } else {
            None
        }
    }

    #[cfg(test)]
    fn force_discard(&mut self) {
        self.0.force_discard();
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    windows
))]
impl Backend for Madvise {}

/// macOS Mach purgeable virtual-memory backend (`mach_vm_allocate` +
/// `mach_vm_purgable_control`).
#[cfg(target_os = "macos")]
#[derive(Debug)]
pub struct Mach(mach::Discardable);

#[cfg(target_os = "macos")]
impl Mach {
    /// Returns the runtime OS page size used for this mapping.
    #[cfg(test)]
    pub(crate) fn page_size(&self) -> usize {
        self.0.page_size()
    }
}

#[cfg(target_os = "macos")]
#[derive(Debug)]
pub struct MachPinned(mach::Pinned);

#[cfg(target_os = "macos")]
#[derive(Debug)]
pub struct SharedMach {
    inner: Mutex<Mach>,
    len: usize,
    mapped_len: usize,
}

#[cfg(target_os = "macos")]
impl SharedMach {
    fn new(mach: Mach) -> Self {
        let len = mach.0.len();
        let mapped_len = mach.0.mapped_len();
        Self {
            inner: Mutex::new(mach),
            len,
            mapped_len,
        }
    }
}

#[cfg(target_os = "macos")]
impl sealed::PinnedStorage for MachPinned {
    type Shared = SharedMach;

    fn new(len: usize) -> io::Result<Self> {
        mach::Pinned::new(len).map(Self)
    }

    fn from_slice(data: &[u8]) -> io::Result<Self> {
        mach::Pinned::from_slice(data).map(Self)
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn mapped_len(&self) -> usize {
        self.0.mapped_len()
    }

    fn as_slice(&self) -> &[u8] {
        self.0.as_slice()
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        self.0.as_mut_slice()
    }

    fn into_shared(self) -> io::Result<SharedMach> {
        self.0.into_discardable().map(Mach).map(SharedMach::new)
    }
}

#[cfg(target_os = "macos")]
impl sealed::SharedStorage for SharedMach {
    fn len(&self) -> usize {
        self.len
    }

    fn mapped_len(&self) -> usize {
        self.mapped_len
    }

    fn read_range_shared(&self, offset: usize, dst: &mut [u8]) -> Result<bool, OutOfBounds> {
        check_range(offset, dst.len(), self.len)?;
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Ok(guard.0.read_range_checked(offset, dst))
    }

    #[cfg(test)]
    fn force_discard_shared(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.0.force_discard();
    }
}

#[cfg(target_os = "macos")]
impl sealed::Storage for Mach {
    type Pinned = MachPinned;
    type Shared = SharedMach;

    fn mapped_len_for(len: usize) -> io::Result<usize> {
        mach::Discardable::mapped_len_for(len)
    }

    fn new(data: &[u8]) -> io::Result<Self> {
        mach::Discardable::new(data).map(Self)
    }

    fn new_with(len: usize, init: impl FnOnce(&mut [u8]) -> io::Result<()>) -> io::Result<Self> {
        mach::Discardable::new_with(len, init).map(Self)
    }

    fn into_shared(self) -> Self::Shared {
        SharedMach::new(self)
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn mapped_len(&self) -> usize {
        self.0.mapped_len()
    }

    fn read_range(&mut self, offset: usize, dst: &mut [u8]) -> Result<bool, OutOfBounds> {
        check_range(offset, dst.len(), self.0.len())?;
        Ok(self.0.read_range_checked(offset, dst))
    }

    fn read_all(&mut self) -> Option<Vec<u8>> {
        let len = self.0.len();
        let mut out = vec![0u8; len];
        if self.0.read_range_checked(0, &mut out) {
            Some(out)
        } else {
            None
        }
    }

    #[cfg(test)]
    fn force_discard(&mut self) {
        self.0.force_discard();
    }
}

#[cfg(target_os = "macos")]
impl Backend for Mach {}

/// Windows `OfferVirtualMemory` / `ReclaimVirtualMemory` discardable-memory
/// backend (Windows 8.1+ / Windows 10+).
#[cfg(windows)]
#[derive(Debug)]
pub struct WinOffer(win_offer::Discardable);

#[cfg(windows)]
impl WinOffer {
    /// Returns the runtime OS page size used for this mapping.
    #[cfg(test)]
    pub(crate) fn page_size(&self) -> usize {
        self.0.page_size()
    }
}

#[cfg(windows)]
#[derive(Debug)]
pub struct WinOfferPinned(win_offer::Pinned);

#[cfg(windows)]
#[derive(Debug)]
pub struct SharedWinOffer {
    inner: Mutex<WinOffer>,
    len: usize,
    mapped_len: usize,
}

#[cfg(windows)]
impl SharedWinOffer {
    fn new(offer: WinOffer) -> Self {
        let len = offer.0.len();
        let mapped_len = offer.0.mapped_len();
        Self {
            inner: Mutex::new(offer),
            len,
            mapped_len,
        }
    }
}

#[cfg(windows)]
impl sealed::PinnedStorage for WinOfferPinned {
    type Shared = SharedWinOffer;

    fn new(len: usize) -> io::Result<Self> {
        win_offer::Pinned::new(len).map(Self)
    }

    fn from_slice(data: &[u8]) -> io::Result<Self> {
        win_offer::Pinned::from_slice(data).map(Self)
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn mapped_len(&self) -> usize {
        self.0.mapped_len()
    }

    fn as_slice(&self) -> &[u8] {
        self.0.as_slice()
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        self.0.as_mut_slice()
    }

    fn into_shared(self) -> io::Result<SharedWinOffer> {
        self.0
            .into_discardable()
            .map(WinOffer)
            .map(SharedWinOffer::new)
    }
}

#[cfg(windows)]
impl sealed::SharedStorage for SharedWinOffer {
    fn len(&self) -> usize {
        self.len
    }

    fn mapped_len(&self) -> usize {
        self.mapped_len
    }

    fn read_range_shared(&self, offset: usize, dst: &mut [u8]) -> Result<bool, OutOfBounds> {
        check_range(offset, dst.len(), self.len)?;
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Ok(guard.0.read_range_checked(offset, dst))
    }

    #[cfg(test)]
    fn force_discard_shared(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.0.force_discard();
    }
}

#[cfg(windows)]
impl sealed::Storage for WinOffer {
    type Pinned = WinOfferPinned;
    type Shared = SharedWinOffer;

    fn mapped_len_for(len: usize) -> io::Result<usize> {
        win_offer::Discardable::mapped_len_for(len)
    }

    fn new(data: &[u8]) -> io::Result<Self> {
        win_offer::Discardable::new(data).map(Self)
    }

    fn new_with(len: usize, init: impl FnOnce(&mut [u8]) -> io::Result<()>) -> io::Result<Self> {
        win_offer::Discardable::new_with(len, init).map(Self)
    }

    fn into_shared(self) -> Self::Shared {
        SharedWinOffer::new(self)
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn mapped_len(&self) -> usize {
        self.0.mapped_len()
    }

    fn read_range(&mut self, offset: usize, dst: &mut [u8]) -> Result<bool, OutOfBounds> {
        check_range(offset, dst.len(), self.0.len())?;
        Ok(self.0.read_range_checked(offset, dst))
    }

    fn read_all(&mut self) -> Option<Vec<u8>> {
        let len = self.0.len();
        let mut out = vec![0u8; len];
        if self.0.read_range_checked(0, &mut out) {
            Some(out)
        } else {
            None
        }
    }

    #[cfg(test)]
    fn force_discard(&mut self) {
        self.0.force_discard();
    }
}

#[cfg(windows)]
impl Backend for WinOffer {}

/// Platform-default discardable-memory backend.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub type DefaultBackend = Madvise;

/// Platform-default discardable-memory backend on macOS (selected by the
/// `macos-mach` feature flag).
#[cfg(all(target_os = "macos", feature = "macos-mach"))]
pub type DefaultBackend = Mach;

/// Platform-default discardable-memory backend on macOS when `macos-mach` is
/// disabled.
#[cfg(all(target_os = "macos", not(feature = "macos-mach")))]
pub type DefaultBackend = Madvise;

/// Platform-default discardable-memory backend on Windows (selected by the
/// `windows-offer` feature flag).
#[cfg(all(windows, feature = "windows-offer"))]
pub type DefaultBackend = WinOffer;

/// Platform-default discardable-memory backend on Windows when `windows-offer`
/// is disabled.
#[cfg(all(windows, not(feature = "windows-offer")))]
pub type DefaultBackend = Madvise;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::sealed::{PinnedStorage, SharedStorage, Storage};
    use super::*;

    fn run_pinned_and_shared_contract<B: Storage>() {
        // Empty pinned buffer allocates nothing and seals cleanly.
        let mut empty = B::Pinned::new(0).unwrap();
        assert_eq!(empty.len(), 0);
        assert_eq!(empty.mapped_len(), 0);
        assert!(empty.as_slice().is_empty());
        assert!(empty.as_mut_slice().is_empty());
        let empty_shared = empty.into_shared().unwrap();
        assert_eq!(empty_shared.read_all_shared().as_deref(), Some(&[][..]));

        // Dropping a pinned mapping without sealing frees it cleanly.
        let mut dropped = B::Pinned::new(16).unwrap();
        dropped.as_mut_slice().fill(0xab);
        assert_eq!(dropped.as_slice(), &[0xab; 16]);
        drop(dropped);

        // Multi-page pinned buffer can be read concurrently across threads
        // before sealing, and then read concurrently after sealing.
        let ps = B::mapped_len_for(1).unwrap();
        let len = ps * 3 + 19;
        let expected: Vec<u8> = (0..len).map(|i| ((i * 29 + 1) % 251) as u8).collect();
        let mut pinned = B::Pinned::new(len).unwrap();
        assert_eq!(pinned.len(), len);
        assert_eq!(pinned.mapped_len(), ps * 4);
        assert!(pinned.as_slice().iter().all(|&b| b == 0));
        pinned.as_mut_slice().copy_from_slice(&expected);

        let pinned_arc = Arc::new(pinned);
        std::thread::scope(|s| {
            for _ in 0..4 {
                let p = Arc::clone(&pinned_arc);
                let exp = &expected;
                s.spawn(move || {
                    assert_eq!(p.as_slice(), exp.as_slice());
                });
            }
        });
        let pinned = Arc::try_unwrap(pinned_arc).expect("sole pinned owner");
        let shared = Arc::new(pinned.into_shared().unwrap());
        assert_eq!(shared.len(), len);
        assert_eq!(shared.mapped_len(), ps * 4);

        std::thread::scope(|s| {
            for tid in 0..4usize {
                let sh = Arc::clone(&shared);
                let exp = &expected;
                s.spawn(move || {
                    assert_eq!(sh.read_all_shared().as_deref(), Some(exp.as_slice()));
                    let off = tid * (ps / 2) + 5;
                    let mut sub = vec![0u8; 64];
                    assert_eq!(sh.read_range_shared(off, &mut sub), Ok(true));
                    assert_eq!(sub, exp[off..off + 64]);
                });
            }
        });

        // Out-of-bounds read returns Err without discarding.
        let mut buf = [0u8; 4];
        assert!(shared.read_range_shared(len - 2, &mut buf).is_err());

        // Forced discard is detected via shared read.
        shared.force_discard_shared();
        assert_eq!(shared.read_all_shared(), None);

        // `from_slice` handles all-zero and non-zero pages cleanly.
        let mut sparse = vec![0u8; ps * 3];
        sparse[ps * 2 + 7] = 0x5c;
        let from_sl = B::Pinned::from_slice(&sparse).unwrap();
        assert_eq!(from_sl.as_slice(), sparse.as_slice());
        let sh2 = from_sl.into_shared().unwrap();
        assert_eq!(sh2.read_all_shared().as_deref(), Some(sparse.as_slice()));

        // `into_shared` converts directly created discardable storage too.
        let direct = B::new(b"direct").unwrap().into_shared();
        assert_eq!(
            direct.read_all_shared().as_deref(),
            Some(b"direct".as_slice())
        );
    }

    fn run_storage_contract<B: Storage>(page_size_of: fn(&B) -> usize) {
        run_pinned_and_shared_contract::<B>();
        let mut d = B::new(&[1, 2, 3, 4]).unwrap();
        let mut buf = [0u8; 2];

        assert_eq!(
            d.read_range(3, &mut buf),
            Err(OutOfBounds {
                offset: 3,
                len: 2,
                slice_len: 4,
            })
        );
        assert_eq!(
            d.read_range(usize::MAX, &mut buf),
            Err(OutOfBounds {
                offset: usize::MAX,
                len: 2,
                slice_len: 4,
            })
        );
        // Empty read at exact end is valid; past end is out of bounds.
        assert_eq!(d.read_range(4, &mut []), Ok(true));
        assert_eq!(
            d.read_range(5, &mut []),
            Err(OutOfBounds {
                offset: 5,
                len: 0,
                slice_len: 4,
            })
        );

        assert_eq!(B::mapped_len_for(0).unwrap(), 0);
        let one = B::new(&[1]).unwrap();
        let ps = page_size_of(&one);
        assert_eq!(B::mapped_len_for(1).unwrap(), ps);
        assert_eq!(B::mapped_len_for(ps).unwrap(), ps);
        assert_eq!(B::mapped_len_for(ps + 1).unwrap(), ps * 2);
        assert!(B::mapped_len_for(usize::MAX).is_err());

        let mut d = B::new(b"hello discardable world").unwrap();
        assert_eq!(
            d.read_all().as_deref(),
            Some(b"hello discardable world".as_slice())
        );
        d.force_discard();
        assert_eq!(d.read_all(), None);
    }

    #[test]
    fn madvise_storage_contract() {
        run_storage_contract::<Madvise>(Madvise::page_size);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn mach_storage_contract() {
        run_storage_contract::<Mach>(Mach::page_size);
    }

    #[cfg(windows)]
    #[test]
    fn win_offer_storage_contract() {
        run_storage_contract::<WinOffer>(WinOffer::page_size);
    }
}
