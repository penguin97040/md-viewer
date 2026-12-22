//! The allocator of any program that can be a drawing helper (see `worker`). It passes straight
//! through to the system's until a limit is set, which only a helper does. From then on it counts what
//! is held, and ends the process before that can pass the limit. An SVG image can ask for any amount of
//! memory, and this way of bounding it is the same on every system.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicIsize, Ordering::Relaxed};

/// Declare as the program's `#[global_allocator]`.
pub struct Limited;

/// Bytes that may be held; 0 for no limit.
static LIMIT: AtomicIsize = AtomicIsize::new(0);
/// Bytes held since the limit was set. Signed, because what was held before it can be freed after.
static HELD: AtomicIsize = AtomicIsize::new(0);

/// Sets the limit, once. False if this program doesn't use the allocator, so that it wouldn't hold.
pub fn limit(bytes: usize) -> bool {
    LIMIT.store(isize::try_from(bytes).unwrap_or(isize::MAX), Relaxed);
    let before = held();
    let probe = std::hint::black_box(vec![1u8; 4096]);
    let counted = held() - before >= probe.len() as isize;
    if !counted {
        LIMIT.store(0, Relaxed);
    }
    counted
}

/// Bytes held since the limit was set.
pub fn held() -> isize {
    HELD.load(Relaxed)
}

/// What an allocation counts for: its size, and about what the system's allocator adds to each. Without
/// that, a great many tiny ones could hold several times the limit.
fn cost(size: usize) -> isize {
    (size as isize).saturating_add(16) // A `Layout` is never larger than `isize::MAX`.
}

/// Counts `size` more bytes, or ends the process.
fn take(size: usize, limit: isize) {
    let cost = cost(size);
    // On its own first, so that the sum can't overflow.
    if cost > limit || HELD.fetch_add(cost, Relaxed).saturating_add(cost) > limit {
        // Whatever runs on the way out may allocate, and must not come back here.
        LIMIT.store(0, Relaxed);
        std::process::exit(crate::worker::EXIT_MEMORY);
    }
}

fn give_back(size: usize) {
    HELD.fetch_sub(cost(size), Relaxed);
}

// SAFETY: every call goes to `System` with the arguments it came with, and returns what `System`
// returned, so its guarantees are this allocator's too. The counting touches only the two atomics
// above; it doesn't allocate or unwind.
unsafe impl GlobalAlloc for Limited {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let limit = LIMIT.load(Relaxed);
        if limit == 0 {
            return System.alloc(layout);
        }
        take(layout.size(), limit);
        let p = System.alloc(layout);
        if p.is_null() {
            give_back(layout.size());
        }
        p
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let limit = LIMIT.load(Relaxed);
        if limit == 0 {
            return System.alloc_zeroed(layout);
        }
        take(layout.size(), limit);
        let p = System.alloc_zeroed(layout);
        if p.is_null() {
            give_back(layout.size());
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
        if LIMIT.load(Relaxed) != 0 {
            give_back(layout.size());
        }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let limit = LIMIT.load(Relaxed);
        if limit == 0 {
            return System.realloc(ptr, layout, new_size);
        }
        // It may mean a copy, with both held until it's made. One that shrinks can't pass the limit.
        let grows = new_size > layout.size();
        if grows {
            take(new_size, limit);
        }
        let p = System.realloc(ptr, layout, new_size);
        if p.is_null() {
            if grows {
                give_back(new_size);
            }
        } else {
            if !grows {
                HELD.fetch_add(cost(new_size), Relaxed);
            }
            give_back(layout.size());
        }
        p
    }
}
