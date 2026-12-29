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

    /// Internal safe storage operations implemented by each discardable-memory
    /// backend.
    pub trait Storage: Sized + Send + Sync + fmt::Debug {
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
impl Madvise {
    /// Forces the OS to immediately discard a single backing page for testing.
    #[cfg(test)]
    pub(crate) fn force_discard_page(&mut self, page_index: usize) {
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
impl sealed::Storage for Madvise {
    fn mapped_len_for(len: usize) -> io::Result<usize> {
        madvise::Discardable::mapped_len_for(len)
    }

    fn new(data: &[u8]) -> io::Result<Self> {
        madvise::Discardable::new(data).map(Self)
    }

    fn new_with(len: usize, init: impl FnOnce(&mut [u8]) -> io::Result<()>) -> io::Result<Self> {
        madvise::Discardable::new_with(len, init).map(Self)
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
impl sealed::Storage for Mach {
    fn mapped_len_for(len: usize) -> io::Result<usize> {
        mach::Discardable::mapped_len_for(len)
    }

    fn new(data: &[u8]) -> io::Result<Self> {
        mach::Discardable::new(data).map(Self)
    }

    fn new_with(len: usize, init: impl FnOnce(&mut [u8]) -> io::Result<()>) -> io::Result<Self> {
        mach::Discardable::new_with(len, init).map(Self)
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
impl sealed::Storage for WinOffer {
    fn mapped_len_for(len: usize) -> io::Result<usize> {
        win_offer::Discardable::mapped_len_for(len)
    }

    fn new(data: &[u8]) -> io::Result<Self> {
        win_offer::Discardable::new(data).map(Self)
    }

    fn new_with(len: usize, init: impl FnOnce(&mut [u8]) -> io::Result<()>) -> io::Result<Self> {
        win_offer::Discardable::new_with(len, init).map(Self)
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
    use super::sealed::Storage;
    use super::*;

    fn run_storage_contract<B: Storage>(page_size_of: fn(&B) -> usize) {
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
