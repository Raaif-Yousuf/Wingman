//! Locks shared by tests in different modules.

use std::sync::{Mutex, MutexGuard};

static SHELL_QUEUE: Mutex<()> = Mutex::new(());

/// Held by every test that reads or writes the app's process-wide queue of
/// shell-open failures (`crate::app::queued_shell_open_titles` and friends),
/// so no other test's entries or `take` can change what it sees.
pub(crate) fn lock_shell_queue() -> MutexGuard<'static, ()> {
    SHELL_QUEUE.lock().unwrap_or_else(|e| e.into_inner())
}

static UI_WINDOWS: Mutex<()> = Mutex::new(());

thread_local! {
    static UI_WINDOWS_HELD: std::cell::RefCell<Option<MutexGuard<'static, ()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Makes the calling test the only one running with real windows.
///
/// Tests that create real windows and take the focus or the foreground
/// (`SetForegroundWindow`, `SetFocus`) steal it from each other when they run
/// in parallel. The loser's edit box gets `WM_KILLFOCUS` (a palette hides
/// itself), its checkbox loses the focus frame, and `PrintWindow` can read
/// a window that is no longer the front one. So each such test takes this lock
/// when it makes its first window, and keeps it until its thread ends (libtest
/// runs each test on its own thread, so that is the end of the test). Calling
/// it again on the same thread does nothing.
pub(crate) fn serialize_ui_windows() {
    UI_WINDOWS_HELD.with(|held| {
        let mut held = held.borrow_mut();
        if held.is_none() {
            *held = Some(UI_WINDOWS.lock().unwrap_or_else(|e| e.into_inner()));
        }
    });
}
