//! Raw memory for the slab pool: 4 MiB arenas of 64 KiB slabs.
//!
//! On Unix the arenas are anonymous mmaps and on Windows `VirtualAlloc`
//! reservations; free slabs can be decommitted so their pages go back to the OS.
//! Under Miri and loom an arena is an ordinary zeroed heap allocation standing in
//! for those platforms, and decommit does nothing. On any other platform decommit
//! is unavailable ([`DECOMMITS`] is false) and the pool keeps free slabs committed.
#![allow(unsafe_code)]

use std::ptr::NonNull;

use seedpipe_types::SLAB_LEN;

/// Slabs per arena (4 MiB).
pub const ARENA_SLABS: u32 = 64;
const ARENA_LEN: usize = ARENA_SLABS as usize * SLAB_LEN as usize;

/// Whether [`Arena::decommit`] really returns pages to the OS here. Where it does
/// not, the pool neither counts decommits nor reports free slabs as cold.
pub(crate) const DECOMMITS: bool = backend::DECOMMITS;

/// One arena. Dropping it returns the whole mapping to the OS.
pub(crate) struct Arena {
    base: NonNull<u8>,
}

// SAFETY: the arena is plain memory; access to its slabs is coordinated by the pool
// (a slab is owned by at most one `SlabRef`) and by the per-block claim protocol.
unsafe impl Send for Arena {}
// SAFETY: as above; `&Arena` only hands out raw pointers.
unsafe impl Sync for Arena {}

impl Arena {
    pub(crate) fn new() -> Option<Self> {
        backend::map().map(|base| Self { base })
    }

    /// Start of slab `idx`.
    pub(crate) fn slab(&self, idx: u32) -> NonNull<u8> {
        debug_assert!(idx < ARENA_SLABS);
        // SAFETY: idx < ARENA_SLABS, so the offset stays inside the mapping.
        unsafe { self.base.add(idx as usize * SLAB_LEN as usize) }
    }

    /// Give the pages of `count` slabs starting at `first` back to the OS. Their
    /// contents become undefined (zero on Linux). The caller guarantees that no
    /// `SlabRef` for those slabs exists.
    pub(crate) fn decommit(&self, first: u32, count: u32) {
        debug_assert!(first + count <= ARENA_SLABS);
        backend::decommit(self.slab(first), count as usize * SLAB_LEN as usize);
    }

    /// Make a decommitted slab usable again: macOS needs it for accounting, Windows
    /// to back the pages again. False when the OS refuses (Windows commit limit);
    /// the slab must then stay unused.
    pub(crate) fn recommit(&self, idx: u32) -> bool {
        backend::recommit(self.slab(idx), SLAB_LEN as usize)
    }
}

impl Drop for Arena {
    fn drop(&mut self) {
        backend::unmap(self.base);
    }
}

#[cfg(all(unix, not(any(miri, loom))))]
mod backend {
    use super::ARENA_LEN;
    use std::ptr::NonNull;

    pub(super) const DECOMMITS: bool = true;

    pub(super) fn map() -> Option<NonNull<u8>> {
        // SAFETY: an anonymous private mapping with no address hint has no
        // preconditions; the result is checked against MAP_FAILED.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                ARENA_LEN,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return None;
        }
        NonNull::new(ptr.cast())
    }

    pub(super) fn unmap(base: NonNull<u8>) {
        // SAFETY: `base` came from `map` with the same length and is unmapped once.
        unsafe { libc::munmap(base.as_ptr().cast(), ARENA_LEN) };
    }

    #[cfg(target_vendor = "apple")]
    const DECOMMIT: libc::c_int = libc::MADV_FREE_REUSABLE;
    #[cfg(not(target_vendor = "apple"))]
    const DECOMMIT: libc::c_int = libc::MADV_DONTNEED;

    pub(super) fn decommit(ptr: NonNull<u8>, len: usize) {
        // SAFETY: the range is page-aligned (64 KiB slabs in a page-aligned mapping)
        // and lies inside one mapping. madvise only changes residency.
        unsafe { libc::madvise(ptr.as_ptr().cast(), len, DECOMMIT) };
    }

    pub(super) fn recommit(ptr: NonNull<u8>, len: usize) -> bool {
        #[cfg(target_vendor = "apple")]
        // SAFETY: as in `decommit`.
        unsafe {
            libc::madvise(ptr.as_ptr().cast(), len, libc::MADV_FREE_REUSE)
        };
        #[cfg(not(target_vendor = "apple"))]
        let _ = (ptr, len);
        true
    }
}

/// The whole arena is reserved and committed up front: committed pages cost
/// commit charge but no RAM until touched. Decommit releases a run of slabs and
/// its charge; a decommitted slab must be committed again before it is reused,
/// which the pool does through `needs_reuse`.
#[cfg(all(windows, not(any(miri, loom))))]
mod backend {
    use super::ARENA_LEN;
    use std::{ffi::c_void, ptr::NonNull};
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_DECOMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc,
        VirtualFree,
    };

    pub(super) const DECOMMITS: bool = true;

    pub(super) fn map() -> Option<NonNull<u8>> {
        // SAFETY: a new reservation with no address hint has no preconditions; the
        // result is checked for null.
        let ptr = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                ARENA_LEN,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            )
        };
        NonNull::new(ptr.cast::<u8>())
    }

    pub(super) fn unmap(base: NonNull<u8>) {
        // SAFETY: `base` is the start of a reservation made by `map`, released once;
        // MEM_RELEASE takes a zero size.
        unsafe { VirtualFree(base.as_ptr().cast::<c_void>(), 0, MEM_RELEASE) };
    }

    pub(super) fn decommit(ptr: NonNull<u8>, len: usize) {
        // SAFETY: the range is page-aligned (64 KiB slabs in an allocation-granular
        // reservation) and lies inside one reservation. No reference to it exists.
        unsafe { VirtualFree(ptr.as_ptr().cast::<c_void>(), len, MEM_DECOMMIT) };
    }

    pub(super) fn recommit(ptr: NonNull<u8>, len: usize) -> bool {
        // SAFETY: committing pages of our own reservation; fails cleanly (null) when
        // the commit limit is reached.
        let ptr = unsafe {
            VirtualAlloc(
                ptr.as_ptr().cast::<c_void>(),
                len,
                MEM_COMMIT,
                PAGE_READWRITE,
            )
        };
        !ptr.is_null()
    }
}

#[cfg(not(any(all(unix, not(any(miri, loom))), all(windows, not(any(miri, loom))))))]
mod backend {
    use super::ARENA_LEN;
    use seedpipe_types::SLAB_LEN;
    use std::{alloc::Layout, ptr::NonNull};

    /// Miri and loom model the Unix and Windows backends; nothing else can decommit.
    pub(super) const DECOMMITS: bool = cfg!(any(miri, loom));

    fn layout() -> Option<Layout> {
        Layout::from_size_align(ARENA_LEN, SLAB_LEN as usize).ok()
    }

    pub(super) fn map() -> Option<NonNull<u8>> {
        // SAFETY: the layout has a nonzero size.
        NonNull::new(unsafe { std::alloc::alloc_zeroed(layout()?) })
    }

    pub(super) fn unmap(base: NonNull<u8>) {
        if let Some(layout) = layout() {
            // SAFETY: `base` came from `map` with this layout and is freed once.
            unsafe { std::alloc::dealloc(base.as_ptr(), layout) };
        }
    }

    pub(super) fn decommit(_ptr: NonNull<u8>, _len: usize) {}

    pub(super) fn recommit(_ptr: NonNull<u8>, _len: usize) -> bool {
        true
    }
}
