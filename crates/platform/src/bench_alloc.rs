//! Per-thread allocation counter for bench builds (`--features bench`).
//!
//! The app installs [`ThreadCountingAlloc`] as its global allocator only in
//! bench builds. Each thread counts its own allocations in a plain
//! thread-local, so there are no shared atomics on the allocation path. The
//! bench IPC handler runs on the UI thread and reads that thread's counters
//! around each scroll step or keystroke, giving a per-frame UI-thread
//! allocation count that does not depend on timing noise.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

pub struct ThreadCountingAlloc;

thread_local! {
    // `const` init and no `Drop`: no lazy registration, so these are safe to
    // touch from inside the allocator.
    static COUNT: Cell<u64> = const { Cell::new(0) };
    static BYTES: Cell<u64> = const { Cell::new(0) };
}

#[inline]
fn bump(bytes: usize) {
    let _ = COUNT.try_with(|c| c.set(c.get() + 1));
    let _ = BYTES.try_with(|b| b.set(b.get() + bytes as u64));
}

// SAFETY: every method delegates to `System` with unchanged arguments; the
// counters only touch const-initialised thread-locals.
unsafe impl GlobalAlloc for ThreadCountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        bump(layout.size());
        // SAFETY: same layout the caller gave us.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        bump(layout.size());
        // SAFETY: same layout the caller gave us.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same pointer and layout the caller gave us.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        bump(new_size.saturating_sub(layout.size()));
        // SAFETY: same arguments the caller gave us.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

/// `(allocations, bytes)` made by the calling thread since it started.
pub fn thread_counts() -> (u64, u64) {
    (COUNT.try_with(Cell::get).unwrap_or(0), BYTES.try_with(Cell::get).unwrap_or(0))
}
