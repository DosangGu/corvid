use std::ffi::c_void;

use gpui::{Div, MouseButton, prelude::*};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

mod menu_spec;
mod menus;

pub use menu_spec::*;
pub use menus::*;

unsafe extern "C" {
    fn corvid_desktop_drag_window(view: *mut c_void);
}

pub(crate) fn window_drag_region(region: Div) -> Div {
    region.on_mouse_down(MouseButton::Left, |event, window, _| {
        if window.is_fullscreen() {
            return;
        }
        if event.click_count == 2 {
            window.titlebar_double_click();
        } else if let Ok(handle) = HasWindowHandle::window_handle(window)
            && let RawWindowHandle::AppKit(handle) = handle.as_raw()
        {
            // GPUI dispatches mouse input on the AppKit thread with this view alive.
            unsafe { corvid_desktop_drag_window(handle.ns_view.as_ptr()) };
        }
    })
}

/// # Safety
/// Call only on the main thread, before starting any application threads.
pub unsafe fn initialize_environment() {
    let Some(shell) = corvid_protocol::macos::login_shell() else {
        return;
    };
    if let Some(path) = login_path(&shell) {
        // The caller guarantees that no concurrent environment access occurs.
        unsafe { std::env::set_var("PATH", path) };
    }
    unsafe { std::env::set_var("SHELL", shell) };
}

fn login_path(shell: &std::path::Path) -> Option<std::ffi::OsString> {
    use std::io::{Read, Seek};
    use std::os::unix::ffi::OsStringExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    // Finder does not inherit a terminal's PATH. Use the user's interactive
    // login shell, bounded in time and output; ignore profile banners.
    let mut output = tempfile::tempfile().ok()?;
    let mut child = Command::new(shell)
        .args([
            "-ilc",
            "exec /bin/sh -c 'printf \"\\0CORVID_PATH\\0%s\\0\" \"$PATH\"'",
        ])
        .stdin(Stdio::null())
        .stdout(output.try_clone().ok()?)
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    output.rewind().ok()?;
    let mut bytes = Vec::new();
    output.take(64 * 1024).read_to_end(&mut bytes).ok()?;
    let marker = b"\0CORVID_PATH\0";
    let start = bytes
        .windows(marker.len())
        .rposition(|value| value == marker)?
        + marker.len();
    let end = bytes[start..].iter().position(|byte| *byte == 0)? + start;
    (end > start).then(|| std::ffi::OsString::from_vec(bytes[start..end].to_vec()))
}
