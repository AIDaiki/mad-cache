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

//! Windows `OfferVirtualMemory` / `ReclaimVirtualMemory` discardable-memory
//! backend (Windows 8.1+ / Windows 10+).
//!
//! Unlike the sentinel-verified [`super::madvise`] (`VirtualAlloc(MEM_RESET)`)
//! backend, Windows tracks offered page state directly in the memory manager:
//! * On insert, committed `PAGE_READWRITE` pages are allocated via
//!   `VirtualAlloc`, populated by a copy or an initializer (no sentinel scan
//!   or metadata table), and offered with
//!   `OfferVirtualMemory(..., VmOfferPriorityNormal)`. While offered, pages
//!   are marked inaccessible and removed from the working set.
//! * On read, only the page-aligned subrange covering the requested subslice
//!   is reclaimed via `ReclaimVirtualMemory`. If Windows returns `ERROR_BUSY`
//!   (code 170, meaning one or more pages were discarded) or any non-zero
//!   error, the read latches `discarded` and reports a miss without copying.
//!   Otherwise the requested bytes are copied out and that exact page subrange
//!   is immediately re-offered.

use std::ffi::c_void;
use std::fmt;
use std::io;
use std::ptr::{self, NonNull};

#[cfg(test)]
use super::madvise::win_decommit_range;
use super::madvise::{os_alloc, os_free, runtime_page_size};

const ERROR_SUCCESS: u32 = 0;
/// `VmOfferPriorityNormal` (4) from `<memoryapi.h>`: avoids premature discard
/// ahead of lower-priority caches under mild memory pressure.
const VM_OFFER_PRIORITY_NORMAL: i32 = 4;

// SAFETY: Standard Win32 `kernel32.dll` functions (Windows 8.1+ / Windows 10+)
// with stable `"system"` ABI (matching `windows-sys` / `windows-link`).
#[allow(unsafe_code)]
#[cfg_attr(
    all(windows, target_arch = "x86"),
    link(
        name = "kernel32.dll",
        kind = "raw-dylib",
        modifiers = "+verbatim",
        import_name_type = "undecorated"
    )
)]
#[cfg_attr(
    all(windows, not(target_arch = "x86")),
    link(name = "kernel32.dll", kind = "raw-dylib", modifiers = "+verbatim")
)]
unsafe extern "system" {
    fn OfferVirtualMemory(virtual_address: *mut c_void, size: usize, priority: i32) -> u32;
    fn ReclaimVirtualMemory(virtual_address: *const c_void, size: usize) -> u32;
}

/// Converts a non-zero Win32 error code returned directly by
/// `OfferVirtualMemory` / `ReclaimVirtualMemory` into an `io::Error`.
fn win32_error(code: u32) -> io::Error {
    io::Error::from_raw_os_error(code as i32)
}

/// Committed `PAGE_READWRITE` Windows allocation that has not yet been offered
/// via `OfferVirtualMemory`, safe to borrow as `&[u8]` / `&mut [u8]`.
pub(crate) struct Pinned {
    /// Base pointer of the `VirtualAlloc` region, or dangling when
    /// `mapped_len == 0`.
    ptr: NonNull<u8>,
    /// Logical length of the slice.
    len: usize,
    /// Page-rounded committed length in bytes (or `0`).
    mapped_len: usize,
    /// Runtime OS page size in bytes.
    page_size: usize,
}

// SAFETY: `Pinned` uniquely owns its `VirtualAlloc` allocation and
// `VirtualFree(MEM_RELEASE)` may be invoked from any thread in the process.
#[allow(unsafe_code)]
unsafe impl Send for Pinned {}

// SAFETY: Shared references only read immutable metadata and committed
// non-offered pages; mutation requires `&mut self`, and offering the pages
// consumes `self` by value.
#[allow(unsafe_code)]
unsafe impl Sync for Pinned {}

impl fmt::Debug for Pinned {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WinOfferPinned")
            .field("len", &self.len)
            .field("mapped_len", &self.mapped_len)
            .field("page_size", &self.page_size)
            .finish()
    }
}

impl Pinned {
    /// Allocates fresh zero-initialized committed pages of `len` bytes.
    pub(crate) fn new(len: usize) -> io::Result<Self> {
        let page_size = runtime_page_size()?;
        let mapped_len = Discardable::mapped_len_for(len)?;
        if mapped_len == 0 {
            return Ok(Self {
                ptr: NonNull::dangling(),
                len: 0,
                mapped_len: 0,
                page_size,
            });
        }
        Ok(Self {
            ptr: os_alloc(mapped_len)?,
            len,
            mapped_len,
            page_size,
        })
    }

    /// Allocates committed pages initialized from `data`.
    pub(crate) fn from_slice(data: &[u8]) -> io::Result<Self> {
        let mut pinned = Self::new(data.len())?;
        pinned.as_mut_slice().copy_from_slice(data);
        Ok(pinned)
    }

    /// Returns the logical byte length of the slice.
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Returns the OS-mapped byte length of the `VirtualAlloc` commitment.
    pub(crate) fn mapped_len(&self) -> usize {
        self.mapped_len
    }

    /// Borrows the non-offered allocation as an immutable byte slice.
    pub(crate) fn as_slice(&self) -> &[u8] {
        if self.len == 0 {
            return &[];
        }
        // SAFETY: `self` owns a live, zero-filled, non-offered `PAGE_READWRITE`
        // allocation with `self.len <= self.mapped_len <= isize::MAX`.
        #[allow(unsafe_code)]
        unsafe {
            std::slice::from_raw_parts(self.ptr.as_ptr(), self.len)
        }
    }

    /// Borrows the non-offered allocation as a mutable byte slice.
    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        if self.len == 0 {
            return &mut [];
        }
        // SAFETY: `self` exclusively owns a live, zero-filled, non-offered
        // `PAGE_READWRITE` allocation with `self.len <= self.mapped_len <=
        // isize::MAX`.
        #[allow(unsafe_code)]
        unsafe {
            std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len)
        }
    }

    /// Offers the allocation to Windows via `OfferVirtualMemory`.
    pub(crate) fn into_discardable(mut self) -> io::Result<Discardable> {
        let ptr = self.ptr;
        let len = self.len;
        let mapped_len = self.mapped_len;
        let page_size = self.page_size;
        // Transfer ownership before `OfferVirtualMemory` so `Discardable`'s
        // `Drop` frees the mapping on error and `Pinned::drop` is a no-op.
        self.mapped_len = 0;
        let buf = Discardable {
            ptr,
            len,
            mapped_len,
            page_size,
            discarded: false,
        };
        if mapped_len != 0 {
            // SAFETY: `buf.ptr` is page-aligned and valid for `buf.mapped_len`
            // bytes (a multiple of `page_size`) of committed `PAGE_READWRITE`
            // memory owned by `buf`.
            #[allow(unsafe_code)]
            let rc = unsafe {
                OfferVirtualMemory(
                    buf.ptr.as_ptr().cast(),
                    buf.mapped_len,
                    VM_OFFER_PRIORITY_NORMAL,
                )
            };
            if rc != ERROR_SUCCESS {
                return Err(win32_error(rc));
            }
        }
        Ok(buf)
    }
}

impl Drop for Pinned {
    fn drop(&mut self) {
        if self.mapped_len != 0 {
            os_free(self.ptr, self.mapped_len);
        }
    }
}

/// Windows `OfferVirtualMemory` / `ReclaimVirtualMemory` discardable byte
/// buffer.
pub(crate) struct Discardable {
    /// Base pointer of the `VirtualAlloc` region, or dangling when
    /// `mapped_len == 0`.
    ptr: NonNull<u8>,
    /// Logical length of the stored byte slice.
    len: usize,
    /// Page-rounded committed length in bytes (or `0`).
    mapped_len: usize,
    /// Runtime OS page size in bytes.
    page_size: usize,
    /// Latched once `ReclaimVirtualMemory` reports `ERROR_BUSY` (discarded) or
    /// an offer/reclaim error, preventing repeated reads from observing
    /// undefined bytes.
    discarded: bool,
}

// SAFETY: `Discardable` uniquely owns its `VirtualAlloc` allocation and
// `VirtualFree(MEM_RELEASE)` may be invoked from any thread in the process.
#[allow(unsafe_code)]
unsafe impl Send for Discardable {}

// SAFETY: Shared references only read immutable metadata; all reads require
// `&mut self`, preventing unsynchronized reclaim/offer transitions.
#[allow(unsafe_code)]
unsafe impl Sync for Discardable {}

impl fmt::Debug for Discardable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WinOfferDiscardable")
            .field("len", &self.len)
            .field("mapped_len", &self.mapped_len)
            .field("page_size", &self.page_size)
            .field("discarded", &self.discarded)
            .finish()
    }
}

impl Discardable {
    /// Returns the page-aligned allocation size required for `len` bytes.
    pub(crate) fn mapped_len_for(len: usize) -> io::Result<usize> {
        let page_size = runtime_page_size()?;
        if len == 0 {
            return Ok(0);
        }
        let mapped_len = len.checked_next_multiple_of(page_size).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "slice length overflows page alignment",
            )
        })?;
        if mapped_len > isize::MAX as usize {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "mapped slice length exceeds isize::MAX",
            ));
        }
        Ok(mapped_len)
    }

    /// Allocates committed `PAGE_READWRITE` pages holding `data` and offers
    /// them to Windows via `OfferVirtualMemory`.
    pub(crate) fn new(data: &[u8]) -> io::Result<Self> {
        Self::new_with(data.len(), |dst| {
            dst.copy_from_slice(data);
            Ok(())
        })
    }

    /// Initializes freshly committed pages before offering them to Windows.
    pub(crate) fn new_with(
        len: usize,
        init: impl FnOnce(&mut [u8]) -> io::Result<()>,
    ) -> io::Result<Self> {
        let mut pinned = Pinned::new(len)?;
        init(pinned.as_mut_slice())?;
        pinned.into_discardable()
    }

    /// Returns the logical byte length of the stored slice.
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Returns the OS-mapped byte length of the `VirtualAlloc` commitment.
    pub(crate) fn mapped_len(&self) -> usize {
        self.mapped_len
    }

    /// Reclaims only the page-aligned subrange covering
    /// `offset..offset + dst.len()`, verifies Windows returned `ERROR_SUCCESS`
    /// (not `ERROR_BUSY`), copies the requested subslice into `dst`, and
    /// immediately re-offers those pages. Caller must have verified
    /// `offset + dst.len() <= self.len`.
    pub(crate) fn read_range_checked(&mut self, offset: usize, dst: &mut [u8]) -> bool {
        debug_assert!(offset.checked_add(dst.len()).is_some_and(|e| e <= self.len));
        if self.mapped_len == 0 {
            return true;
        }
        if self.discarded {
            return false;
        }
        if dst.is_empty() {
            return true;
        }

        let end = offset + dst.len();
        let page_start = (offset / self.page_size) * self.page_size;
        let page_end = ((end - 1) / self.page_size + 1) * self.page_size;
        let range_len = page_end - page_start;
        debug_assert!(page_end <= self.mapped_len);

        // SAFETY: `self.ptr + page_start` is page-aligned, `range_len` is a
        // non-zero multiple of `self.page_size`, and `page_end <=
        // self.mapped_len` within a live `VirtualAlloc` region owned by `self`.
        #[allow(unsafe_code)]
        let sub_ptr = unsafe { self.ptr.as_ptr().add(page_start) };

        // SAFETY: `sub_ptr..sub_ptr + range_len` is a page-aligned offered
        // subrange owned by `self`.
        #[allow(unsafe_code)]
        let rc = unsafe { ReclaimVirtualMemory(sub_ptr.cast(), range_len) };
        if rc != ERROR_SUCCESS {
            // `ERROR_BUSY` (170) indicates the OS discarded one or more pages
            // in the subrange; any other error also makes the entry unusable.
            self.discarded = true;
            return false;
        }

        // SAFETY: `sub_ptr..sub_ptr + range_len` was just reclaimed intact as
        // `PAGE_READWRITE`, `page_start <= offset` and `end <= page_end`, and
        // `dst` does not overlap `self.ptr`.
        #[allow(unsafe_code)]
        unsafe {
            ptr::copy_nonoverlapping(self.ptr.as_ptr().add(offset), dst.as_mut_ptr(), dst.len());
        }

        // SAFETY: `sub_ptr..sub_ptr + range_len` is still owned by `self` and
        // committed `PAGE_READWRITE`.
        #[allow(unsafe_code)]
        let rc = unsafe { OfferVirtualMemory(sub_ptr.cast(), range_len, VM_OFFER_PRIORITY_NORMAL) };
        if rc != ERROR_SUCCESS {
            // Copy succeeded while reclaimed; latch discarded so future reads
            // evict rather than leaking stuck non-offered pages.
            self.discarded = true;
        }
        true
    }

    /// Forces all backing pages to be decommitted for testing so the next
    /// `ReclaimVirtualMemory` reports failure.
    #[cfg(test)]
    pub(crate) fn force_discard(&mut self) {
        if self.mapped_len == 0 {
            return;
        }
        win_decommit_range(self.ptr, 0, self.mapped_len);
    }

    /// Forces a single backing page to be decommitted for testing.
    #[cfg(test)]
    pub(crate) fn force_discard_page(&mut self, page_index: usize) {
        let num_pages = self.mapped_len / self.page_size;
        assert!(page_index < num_pages);
        win_decommit_range(self.ptr, page_index * self.page_size, self.page_size);
    }

    /// Returns the runtime OS page size used for this mapping.
    #[cfg(test)]
    pub(crate) fn page_size(&self) -> usize {
        self.page_size
    }
}

impl Drop for Discardable {
    fn drop(&mut self) {
        if self.mapped_len != 0 {
            os_free(self.ptr, self.mapped_len);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_slice_does_not_allocate_or_panic() {
        let mut d = Discardable::new(&[]).unwrap();
        assert_eq!(d.len(), 0);
        assert_eq!(d.mapped_len(), 0);
        let mut dst = [];
        assert!(d.read_range_checked(0, &mut dst));
        d.force_discard();
        assert!(d.read_range_checked(0, &mut dst));
    }

    #[test]
    fn one_byte_slice_roundtrip_and_discard() {
        let mut d = Discardable::new(&[0x5a]).unwrap();
        assert_eq!(d.len(), 1);
        assert_eq!(d.mapped_len(), d.page_size());
        let mut dst = [0u8; 1];
        assert!(d.read_range_checked(0, &mut dst));
        assert_eq!(dst, [0x5a]);

        d.force_discard();
        assert!(!d.read_range_checked(0, &mut dst));
        // Repeated read after discard stays false (latched).
        assert!(!d.read_range_checked(0, &mut dst));
    }

    #[test]
    fn multi_page_subslice_and_partial_page_discard() {
        let ps = runtime_page_size().unwrap();
        let data: Vec<u8> = (0..ps * 3 + 17).map(|i| ((i * 13) % 251) as u8).collect();
        let mut d = Discardable::new(&data).unwrap();
        assert_eq!(d.len(), data.len());
        assert_eq!(d.mapped_len(), ps * 4);

        let mut full = vec![0u8; data.len()];
        assert!(d.read_range_checked(0, &mut full));
        assert_eq!(full, data);

        // Subslice crossing page 0 -> page 1 boundary.
        let mut mid = vec![0u8; 257];
        assert!(d.read_range_checked(ps - 10, &mut mid));
        assert_eq!(mid, data[ps - 10..ps - 10 + 257]);

        // Discard only page 2: reads strictly on page 0 or page 3 still hit,
        // while touching page 2 detects discard and latches.
        d.force_discard_page(2);
        let mut p0 = vec![0u8; ps];
        assert!(d.read_range_checked(0, &mut p0));
        assert_eq!(p0, data[..ps]);

        let mut p3 = vec![0u8; 17];
        assert!(d.read_range_checked(ps * 3, &mut p3));
        assert_eq!(p3, data[ps * 3..]);

        let mut byte = [0u8; 1];
        assert!(!d.read_range_checked(ps * 2, &mut byte));
        assert!(!d.read_range_checked(0, &mut byte));
    }
}
