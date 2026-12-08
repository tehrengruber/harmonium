//! The system allocator held to a limit, for the helper processes that run
//! what an agent sent: past it an allocation fails, which ends the process
//! and not the app. Counted in the process itself because macOS refuses
//! every memory `setrlimit`.
//!
//! Std only, and no part of the app: each helper compiles this one file with
//! `#[path = "../../capped_heap.rs"] mod capped_heap;` and installs
//! `Capped<LIMIT>` as its `#[global_allocator]`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

/// The system allocator, allowing at most `LIMIT` bytes at once.
pub struct Capped<const LIMIT: usize>;

static ALLOCATED: AtomicUsize = AtomicUsize::new(0);

/// Count `bytes` more, unless that goes past `limit`.
fn reserve(bytes: usize, limit: usize) -> bool {
    let before = ALLOCATED.fetch_add(bytes, Ordering::Relaxed);
    if before.saturating_add(bytes) > limit {
        ALLOCATED.fetch_sub(bytes, Ordering::Relaxed);
        return false;
    }
    true
}

/// `ptr`, an allocation of `bytes` just made, with them given back if it failed.
fn counted(ptr: *mut u8, bytes: usize) -> *mut u8 {
    if ptr.is_null() {
        ALLOCATED.fetch_sub(bytes, Ordering::Relaxed);
    }
    ptr
}

// SAFETY: every call goes to the system allocator as it came; only the
// count is ours.
unsafe impl<const LIMIT: usize> GlobalAlloc for Capped<LIMIT> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if !reserve(layout.size(), LIMIT) {
            return std::ptr::null_mut();
        }
        counted(unsafe { System.alloc(layout) }, layout.size())
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if !reserve(layout.size(), LIMIT) {
            return std::ptr::null_mut();
        }
        counted(unsafe { System.alloc_zeroed(layout) }, layout.size())
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        ALLOCATED.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let grown = new_size.saturating_sub(layout.size());
        if !reserve(grown, LIMIT) {
            return std::ptr::null_mut();
        }
        let new = counted(unsafe { System.realloc(ptr, layout, new_size) }, grown);
        if !new.is_null() {
            ALLOCATED.fetch_sub(layout.size().saturating_sub(new_size), Ordering::Relaxed);
        }
        new
    }
}
