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

//! Platform-specific discardable memory backends.
//!
//! All `unsafe` operating-system calls in `mad-cache` are confined to the
//! submodules beneath `src/sys/`. This module itself contains no `unsafe` code
//! and exposes only safe opaque backend types and the sealed [`Backend`]
//! marker trait to the rest of the crate.

use std::fmt;
use std::io;

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) mod madvise;

#[cfg(not(any(target_os = "linux", target_os = "android")))]
compile_error!(
    "mad-cache currently supports Linux; macOS and Windows backends are \
     implemented in separate commits"
);

/// Error returned when a requested subslice range exceeds the length of a
/// cached slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutOfBounds {
    /// Requested starting byte offset.
    pub offset: usize,
    /// Requested byte length.
    pub len: usize,
    /// Total byte length of the cached slice.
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

/// Sentinel-verified `madvise` discardable-memory backend.
///
/// Uses `madvise(..., MADV_FREE)` on Linux / Android (and
/// `madvise(..., MADV_FREE_REUSABLE)` on macOS).
#[cfg(any(target_os = "linux", target_os = "android"))]
#[derive(Debug)]
pub struct Madvise(madvise::Discardable);

#[cfg(any(target_os = "linux", target_os = "android"))]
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

#[cfg(any(target_os = "linux", target_os = "android"))]
impl sealed::Storage for Madvise {
    fn mapped_len_for(len: usize) -> io::Result<usize> {
        madvise::Discardable::mapped_len_for(len)
    }

    fn new(data: &[u8]) -> io::Result<Self> {
        madvise::Discardable::new(data).map(Self)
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

#[cfg(any(target_os = "linux", target_os = "android"))]
impl Backend for Madvise {}

/// Platform-default discardable-memory backend.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub type DefaultBackend = Madvise;

#[cfg(test)]
mod tests {
    use super::sealed::Storage;
    use super::*;

    #[test]
    fn read_range_rejects_out_of_bounds_and_overflow() {
        let mut d = Madvise::new(&[1, 2, 3, 4]).unwrap();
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
    }

    #[test]
    fn mapped_len_for_matches_actual_mapping() {
        assert_eq!(Madvise::mapped_len_for(0).unwrap(), 0);
        let d = Madvise::new(&[1]).unwrap();
        let ps = d.page_size();
        assert_eq!(Madvise::mapped_len_for(1).unwrap(), ps);
        assert_eq!(Madvise::mapped_len_for(ps).unwrap(), ps);
        assert_eq!(Madvise::mapped_len_for(ps + 1).unwrap(), ps * 2);
        assert!(Madvise::mapped_len_for(usize::MAX).is_err());
    }

    #[test]
    fn read_all_returns_none_after_discard() {
        let mut d = Madvise::new(b"hello discardable world").unwrap();
        assert_eq!(
            d.read_all().as_deref(),
            Some(b"hello discardable world".as_slice())
        );
        d.force_discard();
        assert_eq!(d.read_all(), None);
    }
}
