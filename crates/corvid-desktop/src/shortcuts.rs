use corvid_core::shortcuts::dubeolsik_key;
use gpui::{App, Keystroke, Window};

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
