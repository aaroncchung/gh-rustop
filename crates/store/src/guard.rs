//! Debug-build guard: blocking calls must never run on the UI thread (§5.3).

use std::cell::Cell;

thread_local! {
    static IS_UI_THREAD: Cell<bool> = const { Cell::new(false) };
}

/// Called once by the UI on its thread.
pub fn mark_ui_thread() {
    IS_UI_THREAD.with(|c| c.set(true));
}

pub fn is_ui_thread() -> bool {
    IS_UI_THREAD.with(|c| c.get())
}

#[track_caller]
pub fn assert_not_ui_thread(what: &str) {
    if cfg!(debug_assertions) && is_ui_thread() {
        panic!("blocking {what} call on the UI thread");
    }
}
