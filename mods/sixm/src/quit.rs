//! `quit` in the F9 console: closes the game as its window's own cross does.
//! The goodbye to the server is said on that way out (`ending`), so nothing
//! is to be done for it here.

use std::sync::atomic::{AtomicUsize, Ordering};

/// The window the game's picture is in, as the interface is told of it. A
/// runner may have others.
static WINDOW: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn window_is(window: usize) {
    WINDOW.store(window, Ordering::Relaxed);
}

/// Asks the game's window to close. The game goes a moment later.
#[cfg(windows)]
pub(crate) fn quit() -> Result<String, String> {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowThreadProcessId, PostMessageW, WM_CLOSE};
    let window = WINDOW.load(Ordering::Relaxed) as HWND;
    let mut process = 0;
    // SAFETY: plain calls; a window that is gone fails them.
    let asked = unsafe {
        !window.is_null()
            && GetWindowThreadProcessId(window, &mut process) != 0
            && process == std::process::id()
            && PostMessageW(window, WM_CLOSE, 0, 0) != 0
    };
    if asked { Ok("closing the game".into()) } else { Err("the game's window wasn't found: close it yourself".into()) }
}

#[cfg(not(windows))]
pub(crate) fn quit() -> Result<String, String> {
    Err("only in the game".into())
}
