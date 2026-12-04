//! Debug-build guard: blocking gix reads must never run on the UI thread (§5.3).

use std::cell::Cell;

thread_local! {
    static IS_UI_THREAD: Cell<bool> = const { Cell::new(false) };
}

pub fn mark_ui_thread() {
    IS_UI_THREAD.with(|c| c.set(true));
}

#[track_caller]
pub fn assert_not_ui_thread(what: &str) {
    if cfg!(debug_assertions) && IS_UI_THREAD.with(|c| c.get()) {
        panic!("blocking {what} call on the UI thread");
    }
}
