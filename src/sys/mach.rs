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

//! macOS Mach purgeable memory backend (`mach_vm_allocate` with
//! `VM_FLAGS_PURGABLE` and `mach_vm_purgable_control`).
//!
//! Unlike the sentinel-verified [`super::madvise`] backend, Mach tracks
//! purgeability directly at the VM-object level:
//! * On insert, a purgeable VM object is allocated (starting non-volatile),
//!   populated by a copy or an initializer, and marked `VM_PURGABLE_VOLATILE`
//!   with no per-page sentinel scan or sentinel metadata table.
//! * On read, the object is atomically switched back to
//!   `VM_PURGABLE_NONVOLATILE`. If XNU reports the prior state was
//!   `VM_PURGABLE_EMPTY`, the read reports a miss immediately without copying.
//!   Otherwise the pages are pinned non-volatile while the requested subslice
//!   is copied out, then returned to `VM_PURGABLE_VOLATILE`.

use std::ffi::{c_int, c_uint};
use std::fmt;
use std::io;
use std::ptr::{self, NonNull};

use super::madvise::runtime_page_size;

type MachPort = c_uint;
type KernReturn = c_int;
type VmPurgable = c_int;
type MachVmAddress = u64;
type MachVmSize = u64;

// Constants from macOS SDK `<mach/kern_return.h>`, `<mach/vm_statistics.h>`,
// and `<mach/vm_purgable.h>`. Declared locally so we avoid deprecated `libc`
// Mach bindings and require no extra dependencies.
const KERN_SUCCESS: KernReturn = 0;
const KERN_NO_SPACE: KernReturn = 3;
const KERN_RESOURCE_SHORTAGE: KernReturn = 6;

const VM_FLAGS_ANYWHERE: c_int = 0x0001;
const VM_FLAGS_PURGABLE: c_int = 0x0002;

const VM_PURGABLE_SET_STATE: VmPurgable = 0;
const VM_PURGABLE_STATE_MASK: c_int = 3;
const VM_PURGABLE_NONVOLATILE: c_int = 0;
const VM_PURGABLE_VOLATILE: c_int = 1;
const VM_PURGABLE_EMPTY: c_int = 2;
/// Highest volatile group (`VM_VOLATILE_GROUP_7` = `7 << 8`): per Apple's
/// `<mach/vm_purgable.h>`, every client is entitled to group 7 so its objects
/// are not purged ahead of standard system caches in lower groups.
const VM_VOLATILE_GROUP_7: c_int = 7 << 8;
const VOLATILE_STATE: c_int = VM_PURGABLE_VOLATILE | VM_VOLATILE_GROUP_7;

// SAFETY: These symbols are standard macOS `libSystem` / `libsystem_kernel`
// Mach VM interfaces with stable C ABI defined in `<mach/mach_init.h>` and
// `<mach/mach_vm.h>`.
#[allow(unsafe_code)]
unsafe extern "C" {
    static mach_task_self_: MachPort;

    fn mach_vm_allocate(
        target: MachPort,
        address: *mut MachVmAddress,
        size: MachVmSize,
        flags: c_int,
    ) -> KernReturn;

    fn mach_vm_deallocate(target: MachPort, address: MachVmAddress, size: MachVmSize)
    -> KernReturn;

    fn mach_vm_purgable_control(
        target_task: MachPort,
        address: MachVmAddress,
        control: VmPurgable,
        state: *mut c_int,
    ) -> KernReturn;
}

/// Returns the current task's Mach port (`mach_task_self()`).
#[inline]
fn current_task() -> MachPort {
    // SAFETY: `mach_task_self_` is initialized by `libSystem` before `main`
    // and remains valid for the lifetime of the process.
    #[allow(unsafe_code)]
    unsafe {
        mach_task_self_
    }
}

/// Converts a non-zero Mach `kern_return_t` into an `io::Error`.
fn mach_error(op: &str, kr: KernReturn) -> io::Error {
    let kind = match kr {
        KERN_NO_SPACE | KERN_RESOURCE_SHORTAGE => io::ErrorKind::OutOfMemory,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, format!("{op} failed with kern_return_t {kr}"))
}

/// Non-discardable Mach VM allocation (`VM_PURGABLE_NONVOLATILE`) that can be
/// safely borrowed as `&[u8]` / `&mut [u8]` before becoming volatile.
pub(crate) struct Pinned {
    /// Base pointer of the Mach VM object, or dangling when `mapped_len == 0`.
    ptr: NonNull<u8>,
    /// Logical length of the slice.
    len: usize,
    /// Page-rounded length of the Mach allocation in bytes (or `0`).
    mapped_len: usize,
}

// SAFETY: `Pinned` uniquely owns its Mach VM allocation and
// `mach_vm_deallocate` may be called from any thread in the same task.
#[allow(unsafe_code)]
unsafe impl Send for Pinned {}

// SAFETY: Shared references only read immutable metadata and non-volatile
// pages; mutation requires `&mut self`, and marking the mapping volatile
// consumes `self` by value.
#[allow(unsafe_code)]
unsafe impl Sync for Pinned {}

impl fmt::Debug for Pinned {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MachPinned")
            .field("len", &self.len)
            .field("mapped_len", &self.mapped_len)
            .finish()
    }
}

impl Pinned {
    /// Allocates a fresh zero-initialized non-volatile Mach VM object of `len`
    /// bytes.
    pub(crate) fn new(len: usize) -> io::Result<Self> {
        let mapped_len = Discardable::mapped_len_for(len)?;
        if mapped_len == 0 {
            return Ok(Self {
                ptr: NonNull::dangling(),
                len: 0,
                mapped_len: 0,
            });
        }

        let task = current_task();
        let mut address: MachVmAddress = 0;
        // SAFETY: `mapped_len` is non-zero and page-aligned; `&mut address` is
        // valid and `VM_FLAGS_ANYWHERE | VM_FLAGS_PURGABLE` allocates a fresh
        // non-volatile purgeable VM object owned by this task.
        #[allow(unsafe_code)]
        let kr = unsafe {
            mach_vm_allocate(
                task,
                &mut address,
                mapped_len as MachVmSize,
                VM_FLAGS_ANYWHERE | VM_FLAGS_PURGABLE,
            )
        };
        if kr != KERN_SUCCESS {
            return Err(mach_error("mach_vm_allocate", kr));
        }

        let ptr = usize::try_from(address)
            .ok()
            .and_then(|addr| NonNull::new(addr as *mut u8));
        let Some(ptr) = ptr else {
            // SAFETY: `address` and `mapped_len` came from the successful
            // `mach_vm_allocate` call immediately above.
            #[allow(unsafe_code)]
            unsafe {
                let _ = mach_vm_deallocate(task, address, mapped_len as MachVmSize);
            }
            return Err(io::Error::other(
                "mach_vm_allocate returned an unrepresentable or null address",
            ));
        };

        Ok(Self {
            ptr,
            len,
            mapped_len,
        })
    }

    /// Allocates a non-volatile Mach VM object initialized from `data`.
    pub(crate) fn from_slice(data: &[u8]) -> io::Result<Self> {
        let mut pinned = Self::new(data.len())?;
        pinned.as_mut_slice().copy_from_slice(data);
        Ok(pinned)
    }

    /// Returns the logical byte length of the slice.
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Returns the OS-mapped byte length of the Mach allocation.
    pub(crate) fn mapped_len(&self) -> usize {
        self.mapped_len
    }

    /// Borrows the non-volatile allocation as an immutable byte slice.
    pub(crate) fn as_slice(&self) -> &[u8] {
        if self.len == 0 {
            return &[];
        }
        // SAFETY: `self` owns a live, zero-filled, non-volatile Mach
        // allocation with `self.len <= self.mapped_len <= isize::MAX`.
        #[allow(unsafe_code)]
        unsafe {
            std::slice::from_raw_parts(self.ptr.as_ptr(), self.len)
        }
    }

    /// Borrows the non-volatile allocation as a mutable byte slice.
    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        if self.len == 0 {
            return &mut [];
        }
        // SAFETY: `self` exclusively owns a live, zero-filled, non-volatile
        // Mach allocation with `self.len <= self.mapped_len <= isize::MAX`.
        #[allow(unsafe_code)]
        unsafe {
            std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len)
        }
    }

    /// Transitions the Mach object to `VM_PURGABLE_VOLATILE`.
    pub(crate) fn into_discardable(mut self) -> io::Result<Discardable> {
        let ptr = self.ptr;
        let len = self.len;
        let mapped_len = self.mapped_len;
        // Transfer ownership before marking volatile so `Discardable`'s `Drop`
        // frees the mapping on error and `Pinned::drop` is a no-op.
        self.mapped_len = 0;
        let buf = Discardable {
            ptr,
            len,
            mapped_len,
            purged: false,
        };
        if mapped_len != 0 {
            let task = current_task();
            let address = buf.ptr.as_ptr() as usize as MachVmAddress;
            let mut state = VOLATILE_STATE;
            // SAFETY: `address` is the base of the live purgeable VM object
            // owned by `buf`, and `&mut state` is a valid writable pointer.
            #[allow(unsafe_code)]
            let kr = unsafe {
                mach_vm_purgable_control(task, address, VM_PURGABLE_SET_STATE, &mut state)
            };
            if kr != KERN_SUCCESS {
                return Err(mach_error("mach_vm_purgable_control(VOLATILE)", kr));
            }
        }
        Ok(buf)
    }
}

impl Drop for Pinned {
    fn drop(&mut self) {
        if self.mapped_len != 0 {
            let task = current_task();
            let address = self.ptr.as_ptr() as usize as MachVmAddress;
            // SAFETY: `address` and `self.mapped_len` came from a successful
            // `mach_vm_allocate` in `Pinned::new`, and `Drop` runs at most
            // once.
            #[allow(unsafe_code)]
            unsafe {
                let _ = mach_vm_deallocate(task, address, self.mapped_len as MachVmSize);
            }
        }
    }
}

/// macOS Mach purgeable virtual-memory byte buffer.
pub(crate) struct Discardable {
    /// Base pointer of the Mach VM object, or dangling when `mapped_len == 0`.
    ptr: NonNull<u8>,
    /// Logical length of the stored byte slice.
    len: usize,
    /// Page-rounded length of the Mach allocation in bytes (or `0`).
    mapped_len: usize,
    /// Latched once XNU reports `VM_PURGABLE_EMPTY` (or a control error),
    /// ensuring repeated reads on the same object never observe stale zeroed
    /// pages after transitioning back to non-volatile.
    purged: bool,
}

// SAFETY: `Discardable` uniquely owns its Mach VM allocation and
// `mach_vm_deallocate` may be called from any thread in the same task.
#[allow(unsafe_code)]
unsafe impl Send for Discardable {}

// SAFETY: Shared references only read immutable metadata; all reads require
// `&mut self`, preventing unsynchronized volatility transitions.
#[allow(unsafe_code)]
unsafe impl Sync for Discardable {}

impl fmt::Debug for Discardable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MachDiscardable")
            .field("len", &self.len)
            .field("mapped_len", &self.mapped_len)
            .field("purged", &self.purged)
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

    /// Allocates a Mach purgeable VM object holding `data` and marks it
    /// `VM_PURGABLE_VOLATILE`.
    pub(crate) fn new(data: &[u8]) -> io::Result<Self> {
        Self::new_with(data.len(), |dst| {
            dst.copy_from_slice(data);
            Ok(())
        })
    }

    /// Initializes a fresh Mach object before making it volatile.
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

    /// Returns the OS-mapped byte length of the Mach allocation.
    pub(crate) fn mapped_len(&self) -> usize {
        self.mapped_len
    }

    /// Transitions the Mach object to non-volatile, verifies it was not
    /// purged, copies `offset..offset + dst.len()` into `dst`, and returns the
    /// object to volatile. Caller must have verified `offset + dst.len() <= self.len`.
    pub(crate) fn read_range_checked(&mut self, offset: usize, dst: &mut [u8]) -> bool {
        debug_assert!(offset.checked_add(dst.len()).is_some_and(|e| e <= self.len));
        if self.mapped_len == 0 {
            return true;
        }
        if self.purged {
            return false;
        }
        if dst.is_empty() {
            return true;
        }

        let task = current_task();
        let address = self.ptr.as_ptr() as usize as MachVmAddress;
        let mut state = VM_PURGABLE_NONVOLATILE;
        // SAFETY: `address` is the base of a live purgeable VM object owned by
        // `self`, and `&mut state` is a valid writable pointer.
        #[allow(unsafe_code)]
        let kr =
            unsafe { mach_vm_purgable_control(task, address, VM_PURGABLE_SET_STATE, &mut state) };
        if kr != KERN_SUCCESS || (state & VM_PURGABLE_STATE_MASK) == VM_PURGABLE_EMPTY {
            self.purged = true;
            return false;
        }

        // SAFETY: The object is pinned `VM_PURGABLE_NONVOLATILE`, so XNU
        // cannot purge its pages during the copy; `offset + dst.len() <=
        // self.len <= self.mapped_len`, and `dst` does not overlap `self.ptr`.
        #[allow(unsafe_code)]
        unsafe {
            ptr::copy_nonoverlapping(self.ptr.as_ptr().add(offset), dst.as_mut_ptr(), dst.len());
        }

        let mut volatile = VOLATILE_STATE;
        // SAFETY: `address` is still owned by `self` and valid.
        #[allow(unsafe_code)]
        let kr = unsafe {
            mach_vm_purgable_control(task, address, VM_PURGABLE_SET_STATE, &mut volatile)
        };
        if kr != KERN_SUCCESS {
            // The copy already succeeded while pinned non-volatile; mark
            // purged so future reads evict instead of keeping a stuck
            // non-volatile object.
            self.purged = true;
        }
        true
    }

    /// Forces XNU to empty this single purgeable object immediately for
    /// testing (without affecting other volatile objects in the process).
    #[cfg(test)]
    pub(crate) fn force_discard(&mut self) {
        if self.mapped_len == 0 {
            return;
        }
        let task = current_task();
        let address = self.ptr.as_ptr() as usize as MachVmAddress;
        let mut state = VM_PURGABLE_EMPTY;
        // SAFETY: `address` is the base of a live purgeable VM object owned by
        // `self`, and `&mut state` is a valid writable pointer.
        #[allow(unsafe_code)]
        let kr =
            unsafe { mach_vm_purgable_control(task, address, VM_PURGABLE_SET_STATE, &mut state) };
        assert_eq!(
            kr, KERN_SUCCESS,
            "mach_vm_purgable_control(EMPTY) failed with kern_return_t {kr}"
        );
    }

    /// Returns the runtime OS page size used for this mapping.
    #[cfg(test)]
    pub(crate) fn page_size(&self) -> usize {
        runtime_page_size().expect("page size already validated")
    }
}

impl Drop for Discardable {
    fn drop(&mut self) {
        if self.mapped_len != 0 {
            let task = current_task();
            let address = self.ptr.as_ptr() as usize as MachVmAddress;
            // SAFETY: `address` and `self.mapped_len` came from a successful
            // `mach_vm_allocate` in `Discardable::new_with`, and `Drop` runs at
            // most once.
            #[allow(unsafe_code)]
            unsafe {
                let _ = mach_vm_deallocate(task, address, self.mapped_len as MachVmSize);
            }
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
    fn one_byte_slice_roundtrip_and_purge() {
        let mut d = Discardable::new(&[0x5a]).unwrap();
        assert_eq!(d.len(), 1);
        assert_eq!(d.mapped_len(), d.page_size());
        let mut dst = [0u8; 1];
        assert!(d.read_range_checked(0, &mut dst));
        assert_eq!(dst, [0x5a]);

        d.force_discard();
        assert!(!d.read_range_checked(0, &mut dst));
        // Repeated read after purge must stay false (latched).
        assert!(!d.read_range_checked(0, &mut dst));
    }

    #[test]
    fn multi_page_subslice_and_purge() {
        let ps = runtime_page_size().unwrap();
        let data: Vec<u8> = (0..ps * 3 + 17).map(|i| ((i * 13) % 251) as u8).collect();
        let mut d = Discardable::new(&data).unwrap();
        assert_eq!(d.len(), data.len());
        assert_eq!(d.mapped_len(), ps * 4);

        let mut full = vec![0u8; data.len()];
        assert!(d.read_range_checked(0, &mut full));
        assert_eq!(full, data);

        let mut mid = vec![0u8; 257];
        assert!(d.read_range_checked(ps - 10, &mut mid));
        assert_eq!(mid, data[ps - 10..ps - 10 + 257]);

        d.force_discard();
        assert!(!d.read_range_checked(0, &mut mid));
        assert!(!d.read_range_checked(ps, &mut mid));
    }
}
