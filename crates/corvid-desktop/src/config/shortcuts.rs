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

/// Use GPUI's key identity for shortcuts, with a fallback for layouts that report jamo.
pub fn key(stroke: &Keystroke) -> &str {
    dubeolsik_key(&stroke.key).unwrap_or(&stroke.key)
}

/// Map IME composition/committed jamo text to its QWERTY shortcut key.
pub fn ime_key(text: &str) -> &str {
    dubeolsik_key(text).unwrap_or(text)
}

/// Cancel any in-progress Windows IME composition string without changing the input mode.
pub fn cancel_ime_composition(window: &Window, cx: &App) {
    #[cfg(windows)]
    notify_ime_composition(window, cx, windows_sys::Win32::UI::Input::Ime::CPS_CANCEL);
    #[cfg(not(windows))]
    let (_, _) = (window, cx);
}

/// Complete any in-progress Windows IME composition string without changing the input mode.
pub fn complete_ime_composition(window: &Window, cx: &App) {
    #[cfg(windows)]
    notify_ime_composition(window, cx, windows_sys::Win32::UI::Input::Ime::CPS_COMPLETE);
    #[cfg(not(windows))]
    let (_, _) = (window, cx);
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
}
