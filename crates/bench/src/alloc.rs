//! Global counting allocator for deterministic Tier 1 allocation tracking.
//!
//! Only installed in the `gh-rustop-bench` binary (never in `gh-rustop`), so
//! microbenchmarks can measure exact `alloc_count`, `alloc_bytes`, and
//! `peak_live_bytes` with near-zero noise.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use serde::{Deserialize, Serialize};

pub struct CountingAlloc;

static TRACKING: AtomicBool = AtomicBool::new(false);
static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static DEALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AllocStats {
    pub alloc_count: usize,
    pub alloc_kb: f64,
    pub peak_live_kb: f64,
    pub net_retained_kb: f64,
}

fn update_peak(live: usize) {
    let mut cur = PEAK_LIVE_BYTES.load(Ordering::Relaxed);
    while live > cur {
        match PEAK_LIVE_BYTES.compare_exchange_weak(cur, live, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

fn sub_live(sz: usize) {
    let mut cur = LIVE_BYTES.load(Ordering::Relaxed);
    while let Err(actual) = LIVE_BYTES.compare_exchange_weak(cur, cur.saturating_sub(sz), Ordering::Relaxed, Ordering::Relaxed) {
        cur = actual;
    }
}

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: delegates directly to System allocator with unchanged layout.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() && TRACKING.load(Ordering::Relaxed) {
            let sz = layout.size();
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(sz, Ordering::Relaxed);
            let live = LIVE_BYTES.fetch_add(sz, Ordering::Relaxed).saturating_add(sz);
            update_peak(live);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if TRACKING.load(Ordering::Relaxed) {
            let sz = layout.size();
            DEALLOC_BYTES.fetch_add(sz, Ordering::Relaxed);
            sub_live(sz);
        }
        // SAFETY: delegates directly to System allocator with unchanged ptr/layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: delegates directly to System allocator with unchanged arguments.
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() && TRACKING.load(Ordering::Relaxed) {
            let old_size = layout.size();
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            if new_size >= old_size {
                let diff = new_size - old_size;
                ALLOC_BYTES.fetch_add(diff, Ordering::Relaxed);
                let live = LIVE_BYTES.fetch_add(diff, Ordering::Relaxed).saturating_add(diff);
                update_peak(live);
            } else {
                let diff = old_size - new_size;
                DEALLOC_BYTES.fetch_add(diff, Ordering::Relaxed);
                sub_live(diff);
            }
        }
        new_ptr
    }
}

/// Runs `f` while measuring allocations on the current process.
/// Microbenchmarks run sequentially, so global counters isolate `f` cleanly.
pub fn measure_alloc<T>(f: impl FnOnce() -> T) -> (T, AllocStats) {
    ALLOC_COUNT.store(0, Ordering::SeqCst);
    ALLOC_BYTES.store(0, Ordering::SeqCst);
    DEALLOC_BYTES.store(0, Ordering::SeqCst);
    LIVE_BYTES.store(0, Ordering::SeqCst);
    PEAK_LIVE_BYTES.store(0, Ordering::SeqCst);
    TRACKING.store(true, Ordering::SeqCst);
    let out = f();
    TRACKING.store(false, Ordering::SeqCst);
    let alloc_count = ALLOC_COUNT.load(Ordering::SeqCst);
    let alloc_bytes = ALLOC_BYTES.load(Ordering::SeqCst);
    let dealloc_bytes = DEALLOC_BYTES.load(Ordering::SeqCst);
    let peak_live = PEAK_LIVE_BYTES.load(Ordering::SeqCst);
    let stats = AllocStats {
        alloc_count,
        alloc_kb: alloc_bytes as f64 / 1024.0,
        peak_live_kb: peak_live as f64 / 1024.0,
        net_retained_kb: (alloc_bytes as f64 - dealloc_bytes as f64) / 1024.0,
    };
    (out, stats)
}
