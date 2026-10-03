//! Test-only allocator FFI. Count Rust allocations on JACK process threads.

use std::{
    alloc::{GlobalAlloc, Layout},
    cell::Cell,
    sync::atomic::{AtomicU64, Ordering},
};

thread_local! {
    /// Remains set from the first user callback until its JACK thread exits.
    pub(super) static ON_RT_THREAD: Cell<bool> = const { Cell::new(false) };
}

static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);
static DEALLOCATIONS: AtomicU64 = AtomicU64::new(0);

/// Marks the current JACK thread until that thread exits, not only the user call.
pub(super) fn mark_rt_thread() {
    ON_RT_THREAD.with(|flag| flag.set(true));
}

/// Reads allocation and free counts from every marked thread.
pub(super) fn counts() -> (u64, u64) {
    (
        ALLOCATIONS.load(Ordering::Relaxed),
        DEALLOCATIONS.load(Ordering::Relaxed),
    )
}

fn count(counter: &AtomicU64) {
    if ON_RT_THREAD.try_with(Cell::get).unwrap_or(false) {
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

/// Adds thread-wide counting to the user-callback allocation disabler.
pub(super) struct CountingAllocator;

// SAFETY: Every operation forwards the unchanged pointer and Layout to the
// allocator that created the storage. Counting uses only TLS and atomic fields.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count(&ALLOCATIONS);
        // SAFETY: Forward the caller's valid layout to the underlying allocator.
        unsafe { assert_no_alloc::AllocDisabler.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count(&ALLOCATIONS);
        // SAFETY: Forward the caller's valid layout to the underlying allocator.
        unsafe { assert_no_alloc::AllocDisabler.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        count(&DEALLOCATIONS);
        // SAFETY: The pointer and layout come from this underlying allocator.
        unsafe { assert_no_alloc::AllocDisabler.dealloc(pointer, layout) };
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count(&ALLOCATIONS);
        count(&DEALLOCATIONS);
        // SAFETY: The caller supplies a live allocation and a valid new size.
        unsafe { assert_no_alloc::AllocDisabler.realloc(pointer, layout, new_size) }
    }
}
