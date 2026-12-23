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
//! per-OS submodules beneath this module (`linux`, and later `macos` and
//! `windows`). This module exposes only a safe interface to the rest of the
//! crate.

use std::fmt;
use std::io;

#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux;

#[cfg(any(target_os = "linux", target_os = "android"))]
use linux as imp;

#[cfg(not(any(target_os = "linux", target_os = "android")))]
compile_error!(
    "mad-cache currently implements only the Linux backend; macOS and Windows \
     backends are planned as separate platform modules"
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

/// A byte slice stored in OS-reclaimable virtual memory.
///
/// The operating system may discard backing pages under memory pressure.
/// Reads verify that the requested pages are still intact before reporting a
/// hit.
#[derive(Debug)]
pub(crate) struct Discardable(imp::Discardable);

#[allow(dead_code)] // Consumed by the cache layer added in subsequent CLs.
impl Discardable {
    /// Returns the OS-mapped byte length that a slice of `len` logical bytes
    /// would occupy (`0` for `len == 0`, otherwise rounded up to the OS page
    /// size), without performing any allocation.
    pub(crate) fn mapped_len_for(len: usize) -> io::Result<usize> {
        imp::Discardable::mapped_len_for(len)
    }

    /// Copies `data` into freshly allocated discardable memory and marks it
    /// reclaimable by the OS.
    ///
    /// Empty slices succeed without allocating any OS mapping.
    pub(crate) fn new(data: &[u8]) -> io::Result<Self> {
        imp::Discardable::new(data).map(Self)
    }

    /// Returns the logical byte length of the cached slice.
    pub(crate) fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns `true` if the cached slice is empty.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.len() == 0
    }

    /// Returns the OS-mapped byte size of the discardable region (page-rounded,
    /// or `0` for an empty slice).
    pub(crate) fn mapped_len(&self) -> usize {
        self.0.mapped_len()
    }

    /// Returns the auxiliary heap metadata size in normal memory (in bytes).
    pub(crate) fn meta_bytes(&self) -> usize {
        self.0.meta_bytes()
    }

    /// Copies `self[offset..offset + dst.len()]` into `dst` and verifies that
    /// the backing pages covering that range have not been reclaimed.
    ///
    /// Returns:
    /// * `Ok(true)` if the copy is valid;
    /// * `Ok(false)` if one or more backing pages were reclaimed (the contents
    ///   of `dst` are then unspecified);
    /// * `Err(OutOfBounds)` if `offset..offset + dst.len()` is out of range.
    pub(crate) fn read_range(
        &mut self,
        offset: usize,
        dst: &mut [u8],
    ) -> Result<bool, OutOfBounds> {
        let valid_end = offset
            .checked_add(dst.len())
            .is_some_and(|end| end <= self.0.len());
        if !valid_end {
            return Err(OutOfBounds {
                offset,
                len: dst.len(),
                slice_len: self.0.len(),
            });
        }
        Ok(self.0.read_range_checked(offset, dst))
    }

    /// Copies the entire slice into a freshly allocated `Vec<u8>`, returning
    /// `None` if any backing page was reclaimed.
    pub(crate) fn read_all(&mut self) -> Option<Vec<u8>> {
        let len = self.0.len();
        let mut out = vec![0u8; len];
        if self.0.read_range_checked(0, &mut out) {
            Some(out)
        } else {
            None
        }
    }

    /// Forces the OS to immediately discard all backing pages of this mapping.
    #[cfg(test)]
    pub(crate) fn force_discard(&mut self) {
        self.0.force_discard();
    }

    /// Forces the OS to immediately discard a single backing page.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_range_rejects_out_of_bounds_and_overflow() {
        let mut d = Discardable::new(&[1, 2, 3, 4]).unwrap();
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
        assert_eq!(Discardable::mapped_len_for(0).unwrap(), 0);
        let d = Discardable::new(&[1]).unwrap();
        let ps = d.page_size();
        assert_eq!(Discardable::mapped_len_for(1).unwrap(), ps);
        assert_eq!(Discardable::mapped_len_for(ps).unwrap(), ps);
        assert_eq!(Discardable::mapped_len_for(ps + 1).unwrap(), ps * 2);
        assert!(Discardable::mapped_len_for(usize::MAX).is_err());
    }

    #[test]
    fn read_all_returns_none_after_discard() {
        let mut d = Discardable::new(b"hello discardable world").unwrap();
        assert_eq!(
            d.read_all().as_deref(),
            Some(b"hello discardable world".as_slice())
        );
        d.force_discard();
        assert_eq!(d.read_all(), None);
    }
}
