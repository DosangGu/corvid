use corvid_core::shortcuts::dubeolsik_key;
use gpui::{App, Keystroke, Window};

#[cfg(target_os = "macos")]
pub const COMMAND_PALETTE_SHORTCUT: &str = "Cmd+Shift+P";
#[cfg(not(target_os = "macos"))]
pub const COMMAND_PALETTE_SHORTCUT: &str = "Ctrl+Shift+P";

/// Return true when the keystroke triggers the Desktop command palette.
pub fn is_command_palette_shortcut(stroke: &Keystroke) -> bool {
    let mods = stroke.modifiers;
    let primary_shift = if cfg!(target_os = "macos") {
        mods.platform && mods.shift && !mods.control && !mods.alt && !mods.function
    } else {
        mods.control && mods.shift && !mods.platform && !mods.alt && !mods.function
    };
    primary_shift && key(stroke).eq_ignore_ascii_case("p")
}

/// Return true when the keystroke is the Windows window-close shortcut (`Alt+F4`).
pub fn is_windows_close_shortcut(stroke: &Keystroke) -> bool {
    cfg!(windows) && is_alt_f4(stroke)
}

fn is_alt_f4(stroke: &Keystroke) -> bool {
    let mods = stroke.modifiers;
    mods.alt
        && !mods.control
        && !mods.shift
        && !mods.platform
        && !mods.function
        && stroke.key.eq_ignore_ascii_case("f4")
}

/// Use GPUI's key identity for shortcuts, with a fallback for layouts that report jamo.
pub fn key(stroke: &Keystroke) -> &str {
    dubeolsik_key(&stroke.key).unwrap_or(&stroke.key)
}

/// Map IME composition/committed jamo text to its QWERTY shortcut key.
pub fn ime_key(text: &str) -> &str {
    dubeolsik_key(text).unwrap_or(text)
}

/// Cancel any in-progress IME composition string without changing the input mode.
pub fn cancel_ime_composition(window: &Window, cx: &App) {
    #[cfg(windows)]
    notify_ime_composition(window, cx, windows_sys::Win32::UI::Input::Ime::CPS_CANCEL);
    #[cfg(target_os = "macos")]
    {
        let _ = cx;
        discard_macos_ime_marked_text(window);
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    let (_, _) = (window, cx);
}

/// Complete any in-progress IME composition string without changing the input mode.
pub fn complete_ime_composition(window: &Window, cx: &App) {
    #[cfg(windows)]
    notify_ime_composition(window, cx, windows_sys::Win32::UI::Input::Ime::CPS_COMPLETE);
    #[cfg(target_os = "macos")]
    {
        let _ = cx;
        discard_macos_ime_marked_text(window);
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    let (_, _) = (window, cx);
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn corvid_desktop_discard_ime_marked_text(view: *mut std::ffi::c_void);
}

#[cfg(target_os = "macos")]
fn discard_macos_ime_marked_text(window: &Window) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
        return;
    };
    // SAFETY: GPUI executes window handlers on the AppKit main thread, and the
    // Objective-C helper captures a weak NSView reference before dispatching async.
    unsafe { corvid_desktop_discard_ime_marked_text(handle.ns_view.as_ptr()) };
}

#[cfg(windows)]
fn notify_ime_composition(window: &Window, cx: &App, index: u32) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::Win32(handle) = handle.as_raw() else {
        return;
    };
    let hwnd = handle.hwnd.get() as usize;
    cx.foreground_executor()
        .spawn(async move {
            let hwnd = hwnd as windows_sys::Win32::Foundation::HWND;
            unsafe {
                let himc = windows_sys::Win32::UI::Input::Ime::ImmGetContext(hwnd);
                if !himc.is_null() {
                    windows_sys::Win32::UI::Input::Ime::ImmNotifyIME(
                        himc,
                        windows_sys::Win32::UI::Input::Ime::NI_COMPOSITIONSTR,
                        index,
                        0,
                    );
                    windows_sys::Win32::UI::Input::Ime::ImmReleaseContext(hwnd, himc);
                }
            }
        })
        .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_palette_shortcut_matches_primary_shift_p_and_korean_layout() {
        let primary_shift = if cfg!(target_os = "macos") {
            "cmd-shift-p"
        } else {
            "ctrl-shift-p"
        };
        let korean_shift = if cfg!(target_os = "macos") {
            "cmd-shift-ㅖ"
        } else {
            "ctrl-shift-ㅖ"
        };
        assert!(is_command_palette_shortcut(
            &Keystroke::parse(primary_shift).unwrap()
        ));
        assert!(is_command_palette_shortcut(
            &Keystroke::parse(korean_shift).unwrap()
        ));
        for non_match in [
            "ctrl-p",
            "cmd-p",
            "ctrl-shift-c",
            "ctrl-alt-shift-p",
            "cmd-alt-shift-p",
            "p",
        ] {
            assert!(
                !is_command_palette_shortcut(&Keystroke::parse(non_match).unwrap()),
                "{non_match} should not trigger command palette"
            );
        }
    }

    #[test]
    fn windows_close_shortcut_matches_only_bare_alt_f4() {
        let alt_f4 = Keystroke::parse("alt-f4").unwrap();
        assert!(is_alt_f4(&alt_f4));
        assert_eq!(is_windows_close_shortcut(&alt_f4), cfg!(windows));

        for non_match in [
            "f4",
            "ctrl-f4",
            "shift-f4",
            "shift-alt-f4",
            "ctrl-alt-f4",
            "super-alt-f4",
            "alt-f3",
            "alt-f5",
        ] {
            let stroke = Keystroke::parse(non_match).unwrap();
            assert!(!is_alt_f4(&stroke), "{non_match} should not match alt-f4");
            assert!(
                !is_windows_close_shortcut(&stroke),
                "{non_match} should not trigger Windows close shortcut"
            );
        }
    }
}
