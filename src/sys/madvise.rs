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

//! Shared sentinel-based discardable memory backend.
//!
//! Used by OS primitives that lazily discard pages asynchronously to zeros
//! without reporting a per-page discard flag:
//! * Linux / Android: anonymous `mmap` + `madvise(..., MADV_FREE)`
//! * macOS: anonymous `mmap` + `madvise(..., MADV_FREE_REUSABLE)`
//! * Windows: `VirtualAlloc(..., MEM_RESET)`
//!
//! Because the kernel may reclaim a page at any instant (even mid-`memcpy`),
//! each page stores the `u16` byte offset of one non-zero aligned `usize` word
//! on that page. An offset of `0xffff` marks an all-zero page, which skips
//! faulting physical frames on insert and requires no verification on read
//! because a reclaimed zero page is indistinguishable from the original.
//!
//! Reads use a two-pass copy-then-verify strategy: copy the requested subslice
//! first, issue an `AcqRel` memory fence so all copy loads complete before any
//! sentinel load, and then volatile-read each touched page's sentinel word.
//! Because reclamation is one-way, a non-zero sentinel after the copy
//! guarantees the copied bytes from that page are intact.

use std::fmt;
use std::io;
use std::ptr::{self, NonNull};
use std::sync::OnceLock;
use std::sync::atomic::{self, Ordering};

/// Largest OS page size supported by the `u16` sentinel offset encoding.
///
/// For any page size up to 64 KiB and `size_of::<usize>() >= 4`, every aligned
/// `usize` word begins at byte offset `<= 65536 - size_of::<usize>()` (at most
/// `0xfffc`), so `0xffff` can never be a valid sentinel word offset.
const MAX_PAGE_SIZE: usize = 65536;

/// Sentinel value indicating that every byte on a page is zero.
const ZERO_PAGE_SENTINEL: u16 = u16::MAX;

/// Size of a machine word used for sentinel scanning and verification.
const WORD_SIZE: usize = size_of::<usize>();

fn validate_page_size(ps: usize) -> Result<usize, &'static str> {
    if ps.is_power_of_two() && (super::MIN_PAGE_SIZE..=MAX_PAGE_SIZE).contains(&ps) {
        Ok(ps)
    } else {
        Err("OS page size must be a power of two from 4 to 64 KiB")
    }
}

/// Returns the validated runtime OS page size.
#[cfg(unix)]
pub(super) fn runtime_page_size() -> io::Result<usize> {
    static PAGE_SIZE: OnceLock<Result<usize, &'static str>> = OnceLock::new();
    let res = *PAGE_SIZE.get_or_init(|| {
        // SAFETY: `sysconf(_SC_PAGESIZE)` has no preconditions and is thread-safe.
        #[allow(unsafe_code)]
        let raw = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let Ok(ps) = usize::try_from(raw) else {
            return Err("sysconf(_SC_PAGESIZE) returned an invalid page size");
        };
        validate_page_size(ps)
    });
    res.map_err(|msg| io::Error::new(io::ErrorKind::Unsupported, msg))
}

#[cfg(windows)]
mod win32 {
    use std::ffi::c_void;

    pub(super) const MEM_COMMIT: u32 = 0x0000_1000;
    pub(super) const MEM_RESERVE: u32 = 0x0000_2000;
    #[cfg(test)]
    pub(super) const MEM_DECOMMIT: u32 = 0x0000_4000;
    pub(super) const MEM_RELEASE: u32 = 0x0000_8000;
    pub(super) const MEM_RESET: u32 = 0x0008_0000;
    pub(super) const PAGE_READWRITE: u32 = 0x04;

    /// Matches Win32 `SYSTEM_INFO` layout from `<sysinfoapi.h>` / `windows-sys`.
    #[repr(C)]
    pub(super) struct SystemInfo {
        pub(super) oem_id: u32,
        pub(super) page_size: u32,
        pub(super) min_app_addr: *mut c_void,
        pub(super) max_app_addr: *mut c_void,
        pub(super) active_processor_mask: usize,
        pub(super) number_of_processors: u32,
        pub(super) processor_type: u32,
        pub(super) allocation_granularity: u32,
        pub(super) processor_level: u16,
        pub(super) processor_revision: u16,
    }

    // SAFETY: Standard Win32 `kernel32.dll` memory and system-info functions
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
        pub(super) fn GetSystemInfo(lp_system_info: *mut SystemInfo);

        pub(super) fn VirtualAlloc(
            lp_address: *const c_void,
            dw_size: usize,
            fl_allocation_type: u32,
            fl_protect: u32,
        ) -> *mut c_void;

        pub(super) fn VirtualFree(
            lp_address: *mut c_void,
            dw_size: usize,
            dw_free_type: u32,
        ) -> i32;
    }
}

/// Returns the validated runtime OS page size on Windows.
#[cfg(windows)]
pub(super) fn runtime_page_size() -> io::Result<usize> {
    static PAGE_SIZE: OnceLock<Result<usize, &'static str>> = OnceLock::new();
    let res = *PAGE_SIZE.get_or_init(|| {
        let mut info = std::mem::MaybeUninit::<win32::SystemInfo>::zeroed();
        // SAFETY: `info.as_mut_ptr()` points to a valid, properly aligned
        // `SYSTEM_INFO` struct for `GetSystemInfo` to populate.
        #[allow(unsafe_code)]
        let ps = unsafe {
            win32::GetSystemInfo(info.as_mut_ptr());
            info.assume_init().page_size as usize
        };
        validate_page_size(ps)
    });
    res.map_err(|msg| io::Error::new(io::ErrorKind::Unsupported, msg))
}

/// Scalar word/tail scan used once a 128-byte block is known to be non-zero,
/// or for the trailing `< 128`-byte remainder of a partial page.
#[inline(always)]
fn find_sentinel_tail(tail: &[u8], base: usize) -> u16 {
    let (words, rem) = tail.as_chunks::<WORD_SIZE>();
    for (word_idx, &word_bytes) in words.iter().enumerate() {
        if usize::from_ne_bytes(word_bytes) != 0 {
            return (base + word_idx * WORD_SIZE) as u16;
        }
    }
    if rem.iter().any(|&b| b != 0) {
        // The non-zero trailing byte lies inside the aligned `usize` word
        // starting at `base + words.len() * WORD_SIZE`, whose remaining bytes
        // in the page are zero-padded.
        return (base + words.len() * WORD_SIZE) as u16;
    }
    ZERO_PAGE_SENTINEL
}

/// Finds the byte offset of the first non-zero aligned `usize` word in a page
/// whose initialized prefix is `chunk` (with any remaining bytes up to the
/// page size zero-padded).
///
/// Returns [`ZERO_PAGE_SENTINEL`] (`0xffff`) if every byte in `chunk` is zero.
///
/// Structured for LLVM auto-vectorization: after an O(1) first-word check for
/// dense non-zero pages, scans 128-byte blocks by OR-folding four 32-byte
/// stripes into `[u8; 32]`. Keeping the vector reduction branch-free lets LLVM
/// emit SSE2 `por` + `pmovmskb` on baseline x86-64, 8-instruction AVX2 `vpor`
/// + `vptest` under `avx2`, and NEON on AArch64 with zero external crates.
#[inline(always)]
fn find_sentinel_inner(chunk: &[u8]) -> u16 {
    debug_assert!(chunk.len() <= MAX_PAGE_SIZE);

    // Fast path: typical non-zero pages fail on the very first word.
    if let Some((first, _)) = chunk.split_first_chunk::<WORD_SIZE>()
        && usize::from_ne_bytes(*first) != 0
    {
        return 0;
    }

    const BLOCK: usize = 128;
    let (blocks, tail) = chunk.as_chunks::<BLOCK>();
    for (block_idx, block) in blocks.iter().enumerate() {
        let acc: [u8; 32] =
            std::array::from_fn(|i| block[i] | block[i + 32] | block[i + 64] | block[i + 96]);
        if acc.into_iter().fold(0u8, |a, b| a | b) != 0 {
            return find_sentinel_tail(block, block_idx * BLOCK);
        }
    }
    find_sentinel_tail(tail, blocks.len() * BLOCK)
}

#[cfg(test)]
fn find_sentinel(chunk: &[u8]) -> u16 {
    find_sentinel_inner(chunk)
}

#[cfg(all(
    any(target_arch = "x86", target_arch = "x86_64"),
    not(target_feature = "avx2")
))]
#[target_feature(enable = "avx2")]
#[inline(never)]
fn fill_sentinels_avx2(data: &[u8], page_size: usize, out: &mut [u16]) {
    for (slot, chunk) in out.iter_mut().zip(data.chunks(page_size)) {
        *slot = find_sentinel_inner(chunk);
    }
}

#[inline(never)]
fn fill_sentinels_portable(data: &[u8], page_size: usize, out: &mut [u16]) {
    for (slot, chunk) in out.iter_mut().zip(data.chunks(page_size)) {
        *slot = find_sentinel_inner(chunk);
    }
}

/// Computes per-page sentinels for `data` into `out` (one entry per page),
/// dispatching to AVX2 at runtime on x86/x86-64 when not already enabled at
/// compile time.
fn fill_sentinels(data: &[u8], page_size: usize, out: &mut [u16]) {
    debug_assert_eq!(out.len(), data.len().div_ceil(page_size));
    #[cfg(all(
        any(target_arch = "x86", target_arch = "x86_64"),
        not(target_feature = "avx2")
    ))]
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: `is_x86_feature_detected!("avx2")` verified AVX2 support on
        // the running CPU.
        #[allow(unsafe_code)]
        unsafe {
            fill_sentinels_avx2(data, page_size, out);
        }
        return;
    }
    fill_sentinels_portable(data, page_size, out);
}

/// Allocates `mapped_len` zero-initialized page-aligned bytes from the OS.
#[cfg(unix)]
pub(super) fn os_alloc(mapped_len: usize) -> io::Result<NonNull<u8>> {
    // SAFETY: `mapped_len` is non-zero and page-aligned; requesting an
    // anonymous private read/write mapping with `addr = NULL` and `fd = -1`
    // is valid on Unix.
    #[allow(unsafe_code)]
    let raw = unsafe {
        libc::mmap(
            ptr::null_mut(),
            mapped_len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if raw == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    NonNull::new(raw.cast::<u8>())
        .ok_or_else(|| io::Error::other("mmap succeeded with null pointer"))
}

/// Allocates `mapped_len` zero-initialized page-aligned bytes via
/// `VirtualAlloc(MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE)`.
#[cfg(windows)]
pub(super) fn os_alloc(mapped_len: usize) -> io::Result<NonNull<u8>> {
    // SAFETY: `mapped_len` is non-zero and page-aligned; passing `NULL` with
    // `MEM_COMMIT | MEM_RESERVE` and `PAGE_READWRITE` reserves and commits
    // fresh zero-initialized pages.
    #[allow(unsafe_code)]
    let raw = unsafe {
        win32::VirtualAlloc(
            ptr::null(),
            mapped_len,
            win32::MEM_COMMIT | win32::MEM_RESERVE,
            win32::PAGE_READWRITE,
        )
    };
    NonNull::new(raw.cast::<u8>()).ok_or_else(io::Error::last_os_error)
}

/// Advises Linux/Android that `ptr..ptr + mapped_len` may be lazily reclaimed.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn os_mark_discardable(ptr: NonNull<u8>, mapped_len: usize) -> io::Result<()> {
    // SAFETY: `ptr` is page-aligned and valid for `mapped_len` bytes of
    // anonymous private memory.
    #[allow(unsafe_code)]
    let rc = unsafe { libc::madvise(ptr.as_ptr().cast(), mapped_len, libc::MADV_FREE) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Advises macOS that `ptr..ptr + mapped_len` may be lazily reclaimed and
/// excluded from `phys_footprint` accounting (`MADV_FREE_REUSABLE`).
///
/// XNU may transiently return `EAGAIN` when the task's VM map lock is
/// contended, so we retry while `errno == EAGAIN`.
#[cfg(target_os = "macos")]
fn os_mark_discardable(ptr: NonNull<u8>, mapped_len: usize) -> io::Result<()> {
    loop {
        // SAFETY: `ptr` is page-aligned and valid for `mapped_len` bytes of
        // anonymous private memory.
        #[allow(unsafe_code)]
        let rc =
            unsafe { libc::madvise(ptr.as_ptr().cast(), mapped_len, libc::MADV_FREE_REUSABLE) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EAGAIN) {
            return Err(err);
        }
    }
}

/// Advises Windows that `ptr..ptr + mapped_len` may be lazily discarded
/// without writing to the paging file (`VirtualAlloc(..., MEM_RESET)`).
#[cfg(windows)]
fn os_mark_discardable(ptr: NonNull<u8>, mapped_len: usize) -> io::Result<()> {
    // SAFETY: `ptr` is page-aligned and valid for `mapped_len` bytes of
    // committed `PAGE_READWRITE` virtual memory owned by `Discardable`.
    #[allow(unsafe_code)]
    let raw = unsafe {
        win32::VirtualAlloc(
            ptr.as_ptr().cast(),
            mapped_len,
            win32::MEM_RESET,
            win32::PAGE_READWRITE,
        )
    };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Releases `ptr..ptr + mapped_len` back to the OS.
#[cfg(unix)]
pub(super) fn os_free(ptr: NonNull<u8>, mapped_len: usize) {
    // SAFETY: `ptr` and `mapped_len` came from a successful `os_alloc` call,
    // and `os_free` is called at most once (from `Drop`).
    #[allow(unsafe_code)]
    unsafe {
        let _ = libc::munmap(ptr.as_ptr().cast(), mapped_len);
    }
}

/// Releases the entire `VirtualAlloc` reservation starting at `ptr`.
#[cfg(windows)]
pub(super) fn os_free(ptr: NonNull<u8>, _mapped_len: usize) {
    // SAFETY: `ptr` is the base pointer returned by `os_alloc`
    // (`VirtualAlloc(MEM_COMMIT | MEM_RESERVE)`), `dwSize` must be `0` for
    // `MEM_RELEASE`, and `os_free` is called at most once (from `Drop`).
    #[allow(unsafe_code)]
    unsafe {
        let _ = win32::VirtualFree(ptr.as_ptr().cast(), 0, win32::MEM_RELEASE);
    }
}

/// Decommits `ptr + byte_offset..ptr + byte_offset + len` on Windows for
/// testing.
#[cfg(all(test, windows))]
pub(super) fn win_decommit_range(ptr: NonNull<u8>, byte_offset: usize, len: usize) {
    // SAFETY: `ptr + byte_offset` is page-aligned and
    // `byte_offset + len <= mapped_len` within a live `VirtualAlloc` region.
    #[allow(unsafe_code)]
    let ok = unsafe {
        win32::VirtualFree(
            ptr.as_ptr().add(byte_offset).cast(),
            len,
            win32::MEM_DECOMMIT,
        )
    };
    assert_ne!(
        ok,
        0,
        "VirtualFree(MEM_DECOMMIT) failed: {}",
        io::Error::last_os_error()
    );
}

/// Immediately discards `ptr + byte_offset..ptr + byte_offset + len` to zeros
/// on Linux/Android for testing.
#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
fn os_force_discard_range(ptr: NonNull<u8>, byte_offset: usize, len: usize) {
    // SAFETY: `ptr + byte_offset` is page-aligned and
    // `byte_offset + len <= mapped_len` within an anonymous private mapping.
    #[allow(unsafe_code)]
    let rc = unsafe {
        libc::madvise(
            ptr.as_ptr().add(byte_offset).cast(),
            len,
            libc::MADV_DONTNEED,
        )
    };
    assert_eq!(
        rc,
        0,
        "madvise(MADV_DONTNEED) failed: {}",
        io::Error::last_os_error()
    );
}

/// Immediately replaces `ptr + byte_offset..ptr + byte_offset + len` with
/// fresh zero-filled anonymous pages on macOS for testing.
///
/// Unlike Linux, macOS `MADV_DONTNEED` is advisory only and does not discard
/// anonymous pages. `mmap(..., MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS)`
/// atomically replaces the range with zero-fill-on-demand pages on all macOS
/// versions.
#[cfg(all(test, target_os = "macos"))]
fn os_force_discard_range(ptr: NonNull<u8>, byte_offset: usize, len: usize) {
    // SAFETY: `ptr + byte_offset` is page-aligned and
    // `byte_offset + len <= mapped_len` within a live anonymous private
    // mapping owned by `Discardable`.
    #[allow(unsafe_code)]
    let raw = unsafe {
        libc::mmap(
            ptr.as_ptr().add(byte_offset).cast(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_FIXED | libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    assert_ne!(
        raw,
        libc::MAP_FAILED,
        "mmap(MAP_FIXED) discard simulation failed: {}",
        io::Error::last_os_error()
    );
}

/// Immediately replaces `ptr + byte_offset..ptr + byte_offset + len` with
/// fresh zero-filled pages on Windows for testing (`MEM_DECOMMIT` followed by
/// `MEM_COMMIT`).
#[cfg(all(test, windows))]
fn os_force_discard_range(ptr: NonNull<u8>, byte_offset: usize, len: usize) {
    win_decommit_range(ptr, byte_offset, len);
    // SAFETY: The subrange was just decommitted inside a still-reserved
    // `VirtualAlloc` region; recommitting yields guaranteed zero-filled pages.
    #[allow(unsafe_code)]
    let raw = unsafe {
        win32::VirtualAlloc(
            ptr.as_ptr().add(byte_offset).cast(),
            len,
            win32::MEM_COMMIT,
            win32::PAGE_READWRITE,
        )
    };
    assert!(
        !raw.is_null(),
        "VirtualAlloc(MEM_COMMIT) recommit failed: {}",
        io::Error::last_os_error()
    );
}

/// Non-discardable OS mapping that can be safely borrowed as `&[u8]` /
/// `&mut [u8]` before being converted into a discardable [`Discardable`]
/// buffer.
pub(crate) struct Pinned {
    /// Base pointer of the OS mapping, or dangling when `mapped_len == 0`.
    ptr: NonNull<u8>,
    /// Logical length of the slice.
    len: usize,
    /// Length of the OS allocation in bytes (multiple of `page_size`, or 0).
    mapped_len: usize,
    /// Runtime page size in bytes.
    page_size: usize,
    /// Pre-reserved per-page sentinel table populated when converting into
    /// [`Discardable`].
    sentinels: Box<[u16]>,
}

// SAFETY: `Pinned` uniquely owns its anonymous OS mapping and freeing it from
// another thread is sound.
#[allow(unsafe_code)]
unsafe impl Send for Pinned {}

// SAFETY: Shared references only read immutable metadata and ordinary
// non-discardable pages; mutation requires `&mut self`, and marking the
// mapping discardable consumes `self` by value.
#[allow(unsafe_code)]
unsafe impl Sync for Pinned {}

impl fmt::Debug for Pinned {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MadvisePinned")
            .field("len", &self.len)
            .field("mapped_len", &self.mapped_len)
            .field("page_size", &self.page_size)
            .finish()
    }
}

impl Pinned {
    /// Allocates a fresh zero-initialized non-discardable OS mapping of `len`
    /// bytes.
    pub(crate) fn new(len: usize) -> io::Result<Self> {
        let page_size = runtime_page_size()?;
        let mapped_len = Discardable::mapped_len_for(len)?;
        if mapped_len == 0 {
            return Ok(Self {
                ptr: NonNull::dangling(),
                len: 0,
                mapped_len: 0,
                page_size,
                sentinels: Box::new([]),
            });
        }
        let num_pages = mapped_len / page_size;

        // Reserve normal-memory metadata before allocating the OS mapping.
        let mut sentinels = Vec::new();
        sentinels.try_reserve_exact(num_pages).map_err(|_| {
            io::Error::new(
                io::ErrorKind::OutOfMemory,
                "failed to allocate page sentinel table",
            )
        })?;
        sentinels.resize(num_pages, ZERO_PAGE_SENTINEL);
        let sentinels = sentinels.into_boxed_slice();

        Ok(Self {
            ptr: os_alloc(mapped_len)?,
            len,
            mapped_len,
            page_size,
            sentinels,
        })
    }

    /// Allocates a non-discardable mapping initialized from `data`, skipping
    /// writes on all-zero pages so fresh anonymous frames are not faulted in.
    pub(crate) fn from_slice(data: &[u8]) -> io::Result<Self> {
        let mut pinned = Self::new(data.len())?;
        if pinned.mapped_len != 0 {
            let page_size = pinned.page_size;
            let pages = pinned
                .as_mut_slice()
                .chunks_mut(page_size)
                .zip(data.chunks(page_size));
            for (out, src) in pages {
                if find_sentinel_inner(src) != ZERO_PAGE_SENTINEL {
                    out.copy_from_slice(src);
                }
            }
        }
        Ok(pinned)
    }

    /// Returns the logical byte length of the slice.
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Returns the OS-mapped byte length of the region.
    pub(crate) fn mapped_len(&self) -> usize {
        self.mapped_len
    }

    /// Borrows the non-discardable mapping as an immutable byte slice.
    pub(crate) fn as_slice(&self) -> &[u8] {
        if self.len == 0 {
            return &[];
        }
        // SAFETY: `self` owns a live, zero-initialized, non-discardable
        // mapping with `self.len <= self.mapped_len <= isize::MAX`.
        #[allow(unsafe_code)]
        unsafe {
            std::slice::from_raw_parts(self.ptr.as_ptr(), self.len)
        }
    }

    /// Borrows the non-discardable mapping as a mutable byte slice.
    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        if self.len == 0 {
            return &mut [];
        }
        // SAFETY: `self` exclusively owns a live, zero-initialized,
        // non-discardable mapping with `self.len <= self.mapped_len <=
        // isize::MAX`.
        #[allow(unsafe_code)]
        unsafe {
            std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len)
        }
    }

    /// Scans per-page sentinels and marks the mapping OS-discardable.
    pub(crate) fn into_discardable(mut self) -> io::Result<Discardable> {
        if self.mapped_len != 0 {
            let page_size = self.page_size;
            // SAFETY: `self` exclusively owns a live, non-discardable mapping
            // with `self.len <= self.mapped_len <= isize::MAX`, and the borrow
            // ends before `finish_discardable` advises the OS.
            #[allow(unsafe_code)]
            let slice = unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) };
            fill_sentinels(slice, page_size, &mut self.sentinels);
        }
        self.finish_discardable()
    }

    /// Transfers ownership of the mapping into a [`Discardable`] and marks it
    /// discardable after `self.sentinels` has already been populated.
    fn finish_discardable(mut self) -> io::Result<Discardable> {
        let ptr = self.ptr;
        let len = self.len;
        let mapped_len = self.mapped_len;
        let page_size = self.page_size;
        let sentinels = std::mem::take(&mut self.sentinels);
        // Transfer ownership before `os_mark_discardable` so `Discardable`'s
        // `Drop` frees the mapping if advising fails, and `Pinned::drop` is a
        // no-op.
        self.mapped_len = 0;
        let buf = Discardable {
            ptr,
            len,
            mapped_len,
            page_size,
            sentinels,
        };
        if mapped_len != 0 {
            os_mark_discardable(buf.ptr, buf.mapped_len)?;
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

/// Sentinel-verified discardable byte buffer (`madvise(MADV_FREE)` on Linux,
/// `madvise(MADV_FREE_REUSABLE)` on macOS, `VirtualAlloc(MEM_RESET)` on
/// Windows).
pub(crate) struct Discardable {
    /// Base pointer of the OS mapping, or dangling when `mapped_len == 0`.
    ptr: NonNull<u8>,
    /// Logical length of the stored byte slice.
    len: usize,
    /// Length of the OS allocation in bytes (multiple of `page_size`, or 0).
    mapped_len: usize,
    /// Runtime page size in bytes.
    page_size: usize,
    /// Per-page byte offset of a non-zero aligned `usize` word, or
    /// [`ZERO_PAGE_SENTINEL`] for all-zero pages.
    sentinels: Box<[u16]>,
}

// SAFETY: `Discardable` uniquely owns its anonymous OS mapping and freeing it
// from another thread is sound.
#[allow(unsafe_code)]
unsafe impl Send for Discardable {}

// SAFETY: All fields are immutable after construction, no user-space writes
// occur after `Discardable` is created, and concurrent reads only issue raw
// pointer loads (`copy_nonoverlapping` + `read_volatile`) without forming
// `&[u8]` references into discardable memory.
#[allow(unsafe_code)]
unsafe impl Sync for Discardable {}

impl fmt::Debug for Discardable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MadviseDiscardable")
            .field("len", &self.len)
            .field("mapped_len", &self.mapped_len)
            .field("page_size", &self.page_size)
            .field("pages", &self.sentinels.len())
            .finish()
    }
}

impl Discardable {
    /// Returns the page-aligned mapping size required for `len` bytes.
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

    /// Allocates an OS mapping holding `data`, records per-page sentinels, and
    /// marks the mapping discardable.
    pub(crate) fn new(data: &[u8]) -> io::Result<Self> {
        let mut pinned = Pinned::new(data.len())?;
        if pinned.mapped_len != 0 {
            let page_size = pinned.page_size;
            // Scan the source so all-zero pages need not be faulted in at
            // the destination. Fresh anonymous memory already reads as zero.
            fill_sentinels(data, page_size, &mut pinned.sentinels);
            // SAFETY: `pinned` exclusively owns a fresh, zero-filled,
            // non-discardable mapping with `data.len() == pinned.len <=
            // pinned.mapped_len <= isize::MAX`.
            #[allow(unsafe_code)]
            let dst = unsafe { std::slice::from_raw_parts_mut(pinned.ptr.as_ptr(), pinned.len) };
            let pages = dst.chunks_mut(page_size).zip(data.chunks(page_size));
            for ((out, src), &sentinel) in pages.zip(pinned.sentinels.iter()) {
                if sentinel != ZERO_PAGE_SENTINEL {
                    out.copy_from_slice(src);
                }
            }
        }
        pinned.finish_discardable()
    }

    /// Initializes the final mapping and scans the completed bytes in place.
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

    /// Returns the OS-mapped byte length of the discardable region.
    pub(crate) fn mapped_len(&self) -> usize {
        self.mapped_len
    }

    /// Returns the heap memory used by the sentinel table in bytes.
    #[cfg(test)]
    pub(crate) fn meta_bytes(&self) -> usize {
        self.sentinels.len() * size_of::<u16>()
    }

    /// Copies `offset..offset + dst.len()` into `dst` and verifies all touched
    /// pages. Caller must have already verified `offset + dst.len() <= self.len`.
    pub(crate) fn read_range_checked(&self, offset: usize, dst: &mut [u8]) -> bool {
        debug_assert!(offset.checked_add(dst.len()).is_some_and(|e| e <= self.len));
        if dst.is_empty() {
            return true;
        }
        let end = offset + dst.len();

        // Copy first using raw pointers (never creating a `&[u8]` to
        // discardable memory, whose bytes may be replaced with zeros by the
        // kernel at any moment).
        //
        // SAFETY: `offset + dst.len() <= self.len <= self.mapped_len`, the
        // mapping is readable and disjoint from `dst`, and `self.ptr` is valid
        // for `self.mapped_len` bytes.
        #[allow(unsafe_code)]
        unsafe {
            ptr::copy_nonoverlapping(self.ptr.as_ptr().add(offset), dst.as_mut_ptr(), dst.len());
        }

        // Order all copy loads strictly before all sentinel loads, both in the
        // compiler and on weakly-ordered CPUs (e.g. AArch64 hardware TLBI ISH).
        atomic::fence(Ordering::AcqRel);

        let first_page = offset / self.page_size;
        let last_page = (end - 1) / self.page_size;
        for page_idx in first_page..=last_page {
            let sentinel = self.sentinels[page_idx];
            if sentinel == ZERO_PAGE_SENTINEL {
                continue;
            }
            let word_offset = page_idx * self.page_size + usize::from(sentinel);
            debug_assert!(word_offset.is_multiple_of(WORD_SIZE));
            debug_assert!(word_offset + WORD_SIZE <= self.mapped_len);

            // SAFETY: `self.ptr` is page-aligned (hence `WORD_SIZE`-aligned),
            // `word_offset` is a multiple of `WORD_SIZE` with
            // `word_offset + WORD_SIZE <= self.mapped_len`, and `read_volatile`
            // forces a fresh load from memory after the fence rather than
            // reusing values observed during the copy.
            #[allow(unsafe_code)]
            let word =
                unsafe { ptr::read_volatile(self.ptr.as_ptr().add(word_offset).cast::<usize>()) };
            if word == 0 {
                return false;
            }
        }
        true
    }

    /// Discards all backing pages immediately for testing.
    #[cfg(test)]
    pub(crate) fn force_discard(&self) {
        if self.mapped_len == 0 {
            return;
        }
        os_force_discard_range(self.ptr, 0, self.mapped_len);
    }

    /// Discards a single backing page immediately for testing.
    #[cfg(test)]
    pub(crate) fn force_discard_page(&self, page_index: usize) {
        assert!(page_index < self.sentinels.len());
        os_force_discard_range(self.ptr, page_index * self.page_size, self.page_size);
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
    fn page_sizes_guarantee_typed_alignment_and_fit_sentinel_offsets() {
        for ps in [0, 2048, 4095, 6144, 65537, 131072] {
            assert!(validate_page_size(ps).is_err());
        }
        for ps in [4096, 8192, 16384, 32768, 65536] {
            assert_eq!(validate_page_size(ps), Ok(ps));
        }
    }

    #[test]
    fn find_sentinel_all_zero_pages_up_to_64k() {
        for size in [1, 7, 8, 4096, 16384, 65536] {
            let zeros = vec![0u8; size];
            assert_eq!(find_sentinel(&zeros), ZERO_PAGE_SENTINEL);
        }
    }

    #[test]
    fn find_sentinel_last_byte_of_64k_page_never_collides_with_ffff() {
        for page_size in [4096usize, 16384, 65536] {
            let mut page = vec![0u8; page_size];
            page[page_size - 1] = 0x80;
            let off = find_sentinel(&page);
            assert_ne!(off, ZERO_PAGE_SENTINEL);
            assert_eq!(usize::from(off), page_size - WORD_SIZE);
            assert_eq!(usize::from(off) % WORD_SIZE, 0);
        }
    }

    #[test]
    fn find_sentinel_partial_pages_and_unaligned_tail() {
        for len in 1..=260 {
            let mut buf = vec![0u8; len];
            assert_eq!(find_sentinel(&buf), ZERO_PAGE_SENTINEL);
            buf[len - 1] = 1;
            let off = find_sentinel(&buf);
            assert_ne!(off, ZERO_PAGE_SENTINEL);
            let expected = ((len - 1) / WORD_SIZE) * WORD_SIZE;
            assert_eq!(usize::from(off), expected);
            assert_eq!(usize::from(off) % WORD_SIZE, 0);
        }
    }

    #[test]
    fn fill_sentinels_matches_reference_across_block_boundaries() {
        // Check every single byte position across the first two 128-byte
        // SIMD blocks plus page-end offsets for both portable and dispatched
        // paths.
        let page_size = 4096usize;
        let mut positions: Vec<usize> = (0..=260).collect();
        positions.extend([511, 512, 1023, 1024, 2048, 3967, 3968, 4094, 4095]);

        let mut data = vec![0u8; page_size * (positions.len() + 2) + 131];
        let mut expected = Vec::with_capacity(positions.len() + 3);

        // Page 0: all zeros.
        expected.push(ZERO_PAGE_SENTINEL);

        // Pages 1..=positions.len(): single non-zero byte at each offset.
        for (i, &pos) in positions.iter().enumerate() {
            data[(i + 1) * page_size + pos] = 0x01;
            expected.push(((pos / WORD_SIZE) * WORD_SIZE) as u16);
        }

        // Next full page: all zeros again.
        expected.push(ZERO_PAGE_SENTINEL);

        // Final partial page (131 bytes = 1 SIMD block + 3 trailing bytes):
        // set the very last byte.
        let last_start = (positions.len() + 2) * page_size;
        data[last_start + 130] = 0x80;
        expected.push(((130 / WORD_SIZE) * WORD_SIZE) as u16);

        let mut dispatched = vec![0u16; expected.len()];
        fill_sentinels(&data, page_size, &mut dispatched);
        assert_eq!(dispatched, expected);

        let mut portable = vec![0u16; expected.len()];
        fill_sentinels_portable(&data, page_size, &mut portable);
        assert_eq!(portable, expected);
    }

    #[test]
    fn empty_slice_does_not_map_or_panic() {
        let d = Discardable::new(&[]).unwrap();
        assert_eq!(d.len(), 0);
        assert_eq!(d.mapped_len(), 0);
        assert_eq!(d.meta_bytes(), 0);
        let mut dst = [];
        assert!(d.read_range_checked(0, &mut dst));
        d.force_discard();
        assert!(d.read_range_checked(0, &mut dst));
    }

    #[test]
    fn one_byte_slice_roundtrip_and_discard() {
        let d = Discardable::new(&[0x5a]).unwrap();
        assert_eq!(d.len(), 1);
        assert_eq!(d.mapped_len(), d.page_size());
        let mut dst = [0u8; 1];
        assert!(d.read_range_checked(0, &mut dst));
        assert_eq!(dst, [0x5a]);

        d.force_discard();
        assert!(!d.read_range_checked(0, &mut dst));
    }

    #[test]
    fn one_zero_byte_slice_survives_discard() {
        let d = Discardable::new(&[0u8]).unwrap();
        assert_eq!(d.sentinels.as_ref(), &[ZERO_PAGE_SENTINEL]);
        d.force_discard();
        let mut dst = [0xffu8; 1];
        assert!(d.read_range_checked(0, &mut dst));
        assert_eq!(dst, [0]);
    }

    #[test]
    fn initializer_writes_final_mapping_before_sentinel_scan() {
        let ps = runtime_page_size().unwrap();
        let mut address = 0;
        let d = Discardable::new_with(ps * 2 + 1, |dst| {
            address = dst.as_ptr().addr();
            dst[ps - 1] = 1;
            dst[ps * 2] = 2;
            Ok(())
        })
        .unwrap();
        assert_eq!(address, d.ptr.as_ptr().addr());
        assert_eq!(
            d.sentinels.as_ref(),
            &[(ps - WORD_SIZE) as u16, ZERO_PAGE_SENTINEL, 0]
        );

        d.force_discard_page(1);
        d.force_discard_page(2);
        let mut dst = [0xff; 2];
        assert!(d.read_range_checked(ps - 1, &mut dst));
        assert_eq!(dst, [1, 0]);
        assert!(!d.read_range_checked(ps * 2, &mut dst[..1]));
    }

    #[test]
    fn multi_page_subslice_and_partial_page_discard() {
        let ps = runtime_page_size().unwrap();
        // 4 pages: non-zero, all-zero, non-zero (last byte only), non-zero partial
        let mut data = vec![0u8; ps * 3 + 17];
        data[0..128].fill(0x11);
        // page 1 left all zeros
        data[ps * 3 - 1] = 0x22; // very last byte of page 2
        data[ps * 3 + 16] = 0x33; // very last byte of partial page 3

        let d = Discardable::new(&data).unwrap();
        assert_eq!(d.sentinels.len(), 4);
        assert_eq!(d.sentinels[0], 0);
        assert_eq!(d.sentinels[1], ZERO_PAGE_SENTINEL);
        assert_eq!(usize::from(d.sentinels[2]), ps - WORD_SIZE);
        assert_eq!(usize::from(d.sentinels[3]), (16 / WORD_SIZE) * WORD_SIZE);

        // Full read matches.
        let mut all = vec![0u8; data.len()];
        assert!(d.read_range_checked(0, &mut all));
        assert_eq!(all, data);

        // Discard all-zero page 1: everything still succeeds!
        d.force_discard_page(1);
        let mut p1 = vec![0xffu8; ps];
        assert!(d.read_range_checked(ps, &mut p1));
        assert!(p1.iter().all(|&b| b == 0));

        // Discard page 2: reads touching page 2 fail, while reads on pages 0, 1, 3 succeed.
        d.force_discard_page(2);
        let mut p0 = vec![0u8; ps];
        assert!(d.read_range_checked(0, &mut p0));
        assert_eq!(p0, data[..ps]);

        let mut p3 = vec![0u8; 17];
        assert!(d.read_range_checked(ps * 3, &mut p3));
        assert_eq!(p3, data[ps * 3..]);

        // Range strictly inside page 2 fails.
        let mut byte = [0u8; 1];
        assert!(!d.read_range_checked(ps * 2, &mut byte));
        // Range crossing boundary from page 1 into page 2 fails.
        let mut cross = [0u8; 4];
        assert!(!d.read_range_checked(ps * 2 - 2, &mut cross));
        // Range crossing boundary from page 2 into page 3 fails.
        assert!(!d.read_range_checked(ps * 3 - 2, &mut cross));
    }

    #[test]
    fn unaligned_input_slice_spanning_pages() {
        let ps = runtime_page_size().unwrap();
        let mut backing = vec![0u8; ps * 2 + 13];
        for (i, b) in backing.iter_mut().enumerate() {
            *b = ((i * 7 + 3) % 255 + 1) as u8;
        }
        // Take a slice starting at odd offsets (1, 3, 7) to ensure no
        // alignment assumptions exist on caller input.
        for start in [1usize, 3, 7] {
            let slice = &backing[start..start + ps + 5];
            let d = Discardable::new(slice).unwrap();
            assert_eq!(d.len(), slice.len());
            let mut dst = vec![0u8; slice.len()];
            assert!(d.read_range_checked(0, &mut dst));
            assert_eq!(dst, slice);
            d.force_discard_page(1);
            assert!(!d.read_range_checked(ps, &mut dst[..5]));
        }
    }

    // On Windows, `os_force_discard_range` decommits and recommits pages (with
    // an inaccessible window in between), so racing a concurrent reader thread
    // is only valid on Unix where discard replacement is atomic.
    #[cfg(unix)]
    #[test]
    fn concurrent_discard_never_returns_corrupted_data() {
        // Stress copy-then-verify against a racing discard from another
        // thread: every `true` result must match the original bytes exactly.
        let ps = runtime_page_size().unwrap();
        let len = ps * 16;
        let data: Vec<u8> = (0..len).map(|i| ((i % 251) + 1) as u8).collect();
        let mut dst = vec![0u8; len];

        for _ in 0..32 {
            let d = Discardable::new(&data).unwrap();
            let ptr = d.ptr;
            let mapped = d.mapped_len;
            let addr = ptr.as_ptr() as usize;

            std::thread::scope(|s| {
                let handle = s.spawn(move || {
                    std::thread::yield_now();
                    let p = NonNull::new(addr as *mut u8).unwrap();
                    os_force_discard_range(p, 0, mapped);
                });
                for _ in 0..64 {
                    if d.read_range_checked(0, &mut dst) {
                        assert_eq!(dst, data);
                    } else {
                        break;
                    }
                }
                handle.join().unwrap();
            });
        }
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_shared_readers_with_racing_discard() {
        let ps = runtime_page_size().unwrap();
        let len = ps * 16;
        let data: Vec<u8> = (0..len).map(|i| ((i % 251) + 1) as u8).collect();

        for _ in 0..16 {
            let d = Discardable::new(&data).unwrap();
            std::thread::scope(|s| {
                for _ in 0..4 {
                    let d_ref = &d;
                    let expected = &data;
                    s.spawn(move || {
                        let mut dst = vec![0u8; expected.len()];
                        for _ in 0..32 {
                            if d_ref.read_range_checked(0, &mut dst) {
                                assert_eq!(dst, *expected);
                            } else {
                                break;
                            }
                        }
                    });
                }
                let d_ref = &d;
                s.spawn(move || {
                    std::thread::yield_now();
                    d_ref.force_discard();
                });
            });
        }
    }
}
