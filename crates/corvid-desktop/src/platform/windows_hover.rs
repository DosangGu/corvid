// TODO: Remove GPUI 0.3.0 window-leave pointer hover workarounds after upstream GPUI clears hover state on mouse exit
// In `gpui 0.3.0` / `gpui_platform_windows 0.3.0`, `WM_MOUSELEAVE` and `WM_NCMOUSELEAVE` clear `hovered` without dispatching `PlatformInput::MouseExited` or updating `mouse_position`, and `Window::dispatch_event` / `Interactivity` tooltip handlers do not clear `mouse_position` or tooltips on `MouseExited`.
// Once an upstream GPUI upgrade updates `mouse_position`, emits `MouseExited` on Windows, and dismisses tooltips and hover styles on window leave, remove `crates/corvid-desktop/src/platform/windows_hover.rs` (and its `install` calls in `crates/corvid-desktop/src/windows/mod.rs`), the `FLAG_POINTER_INSIDE` / `FLAG_OFF_WINDOW_ALT` leave handling in `plugins/agent-deck/src/shell/window/windows/snap.rs`, and `clear_pointer_hover` in `plugins/agent-deck/src/ui/mod.rs`.

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::Shell::{
    DefSubclassProc, GetWindowSubclass, RemoveWindowSubclass, SetWindowSubclass,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    WM_MOUSEMOVE, WM_NCDESTROY, WM_NCMOUSELEAVE, WM_NCMOUSEMOVE,
};

const SUBCLASS_ID: usize = 1;
const FLAG_POINTER_INSIDE: usize = 1 << 0;
const FLAG_OFF_WINDOW_ALT: usize = 1 << 1;
const OFF_WINDOW_COORD: i16 = -10_000;
const OFF_WINDOW_COORD_ALT: i16 = -10_001;

const fn pack_mouse_coords(x: i16, y: i16) -> LPARAM {
    let low = x as u16 as u32;
    let high = (y as u16 as u32) << 16;
    (low | high) as usize as LPARAM
}

const fn off_window_lparam(alt: bool) -> LPARAM {
    let coord = if alt {
        OFF_WINDOW_COORD_ALT
    } else {
        OFF_WINDOW_COORD
    };
    pack_mouse_coords(coord, coord)
}

pub(crate) fn install(window: &gpui::Window) {
    let raw = match HasWindowHandle::window_handle(window) {
        Ok(raw) => raw,
        Err(error) => {
            eprintln!("Could not access Desktop window handle for hover tracking: {error}");
            return;
        }
    };
    let RawWindowHandle::Win32(raw) = raw.as_raw() else {
        return;
    };
    let hwnd = raw.hwnd.get() as HWND;
    if let Err(error) = install_hwnd(hwnd) {
        eprintln!("Could not install Desktop hover-leave subclass: {error}");
    }
}

fn install_hwnd(hwnd: HWND) -> Result<(), &'static str> {
    let mut existing = 0usize;
    let preserved =
        if unsafe { GetWindowSubclass(hwnd, Some(window_proc), SUBCLASS_ID, &mut existing) } != 0 {
            existing & (FLAG_POINTER_INSIDE | FLAG_OFF_WINDOW_ALT)
        } else {
            0
        };
    if unsafe { SetWindowSubclass(hwnd, Some(window_proc), SUBCLASS_ID, preserved) } == 0 {
        return Err("SetWindowSubclass failed");
    }
    Ok(())
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    subclass_id: usize,
    data: usize,
) -> LRESULT {
    let pointer_inside = data & FLAG_POINTER_INSIDE != 0;

    if message == WM_NCDESTROY {
        unsafe { RemoveWindowSubclass(hwnd, Some(window_proc), subclass_id) };
    } else if message == WM_MOUSEMOVE || message == WM_NCMOUSEMOVE {
        if !pointer_inside {
            unsafe {
                SetWindowSubclass(
                    hwnd,
                    Some(window_proc),
                    subclass_id,
                    data | FLAG_POINTER_INSIDE,
                );
            }
        }
    } else if (message == WM_MOUSELEAVE || message == WM_NCMOUSELEAVE) && pointer_inside {
        let alt = data & FLAG_OFF_WINDOW_ALT != 0;
        let next_data = (data & !FLAG_POINTER_INSIDE) ^ FLAG_OFF_WINDOW_ALT;
        unsafe {
            // Clear FLAG_POINTER_INSIDE before forwarding so any re-entrant
            // leave cannot synthesize another move. Forward the synthetic
            // off-window move while GPUI's hovered flag is still true so
            // start_tracking_mouse does not re-arm TrackMouseEvent.
            // Alternate off-window coordinates so consecutive NC-only hovers
            // are not dropped by GPUI's duplicate-position filter.
            SetWindowSubclass(hwnd, Some(window_proc), subclass_id, next_data);
            DefSubclassProc(hwnd, WM_MOUSEMOVE, 0, off_window_lparam(alt));
        }
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_window_lparam_round_trips_signed_coordinates() {
        for coord in [OFF_WINDOW_COORD, OFF_WINDOW_COORD_ALT] {
            let packed = pack_mouse_coords(coord, coord);
            assert_eq!((packed & 0xFFFF) as i16, coord);
            assert_eq!(((packed >> 16) & 0xFFFF) as i16, coord);
        }
        assert_ne!(off_window_lparam(false), off_window_lparam(true));
    }

    #[test]
    fn mouse_leave_dispatches_alternating_off_window_moves_once_per_entry() {
        use windows_sys::Win32::UI::WindowsAndMessaging::*;
        use windows_sys::core::w;

        const RECORDER_SUBCLASS_ID: usize = 2;

        struct TestWindow(HWND);
        impl Drop for TestWindow {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe { DestroyWindow(self.0) };
                }
            }
        }

        unsafe extern "system" fn recorder_proc(
            hwnd: HWND,
            message: u32,
            wparam: WPARAM,
            lparam: LPARAM,
            subclass_id: usize,
            data: usize,
        ) -> LRESULT {
            if message == WM_NCDESTROY {
                unsafe { RemoveWindowSubclass(hwnd, Some(recorder_proc), subclass_id) };
            } else if matches!(
                message,
                WM_MOUSEMOVE | WM_NCMOUSEMOVE | WM_MOUSELEAVE | WM_NCMOUSELEAVE
            ) {
                let events = unsafe { &mut *(data as *mut Vec<(u32, WPARAM, LPARAM)>) };
                events.push((message, wparam, lparam));
            }
            unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
        }

        let mut events = Vec::<(u32, WPARAM, LPARAM)>::new();
        let window = TestWindow(unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("Desktop hover leave test"),
                WS_POPUP,
                100,
                100,
                200,
                100,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        });
        assert!(!window.0.is_null());

        // Install recorder first so DefSubclassProc forwards into it.
        assert_ne!(
            unsafe {
                SetWindowSubclass(
                    window.0,
                    Some(recorder_proc),
                    RECORDER_SUBCLASS_ID,
                    (&mut events as *mut Vec<(u32, WPARAM, LPARAM)>).addr(),
                )
            },
            0
        );
        install_hwnd(window.0).unwrap();

        let inside_client = pack_mouse_coords(40, 60);
        unsafe { SendMessageW(window.0, WM_MOUSEMOVE, 0, inside_client) };
        assert_eq!(events, vec![(WM_MOUSEMOVE, 0, inside_client)]);

        // Reinstalling must preserve FLAG_POINTER_INSIDE.
        install_hwnd(window.0).unwrap();

        events.clear();
        unsafe { SendMessageW(window.0, WM_MOUSELEAVE, 0, 0) };
        assert_eq!(
            events,
            vec![
                (WM_MOUSEMOVE, 0, off_window_lparam(false)),
                (WM_MOUSELEAVE, 0, 0),
            ]
        );

        events.clear();
        unsafe { SendMessageW(window.0, WM_MOUSELEAVE, 0, 0) };
        assert_eq!(events, vec![(WM_MOUSELEAVE, 0, 0)]);

        // Reinstalling must preserve FLAG_OFF_WINDOW_ALT.
        install_hwnd(window.0).unwrap();

        let inside_nc = pack_mouse_coords(10, 10);
        events.clear();
        unsafe { SendMessageW(window.0, WM_NCMOUSEMOVE, 0, inside_nc) };
        assert_eq!(events, vec![(WM_NCMOUSEMOVE, 0, inside_nc)]);

        events.clear();
        unsafe { SendMessageW(window.0, WM_NCMOUSELEAVE, 0, 0) };
        assert_eq!(
            events,
            vec![
                (WM_MOUSEMOVE, 0, off_window_lparam(true)),
                (WM_NCMOUSELEAVE, 0, 0),
            ]
        );

        events.clear();
        unsafe { SendMessageW(window.0, WM_NCMOUSELEAVE, 0, 0) };
        assert_eq!(events, vec![(WM_NCMOUSELEAVE, 0, 0)]);

        drop(window);
    }
}
