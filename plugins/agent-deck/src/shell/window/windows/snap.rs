use anyhow::{Result, ensure};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows_sys::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
};
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Shell::{
    DefSubclassProc, GetWindowSubclass, RemoveWindowSubclass, SetWindowSubclass,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, HTBORDER, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCLIENT, HTGROWBOX, HTLEFT,
    HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, MINMAXINFO, SC_SIZE, WM_GETMINMAXINFO, WM_MOUSEMOVE,
    WM_MOVING, WM_NCDESTROY, WM_NCHITTEST, WM_NCMOUSELEAVE, WM_NCMOUSEMOVE, WM_SYSCOMMAND,
};

const SUBCLASS_ID: usize = 1;
const SNAP_DISTANCE: i32 = 12;
const FLAG_PINNED: usize = 1 << 0;
const FLAG_RESIZABLE: usize = 1 << 1;
// Temporary GPUI 0.3.0 workaround; tracked for removal by the TODO in crates/corvid-desktop/src/platform/windows_hover.rs.
const FLAG_POINTER_INSIDE: usize = 1 << 2;
const FLAG_OFF_WINDOW_ALT: usize = 1 << 3;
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

fn subclass_flags(pinned: bool, resizable: bool, preserved: usize) -> usize {
    let mut flags = preserved & (FLAG_POINTER_INSIDE | FLAG_OFF_WINDOW_ALT);
    if pinned {
        flags |= FLAG_PINNED;
    }
    if resizable {
        flags |= FLAG_RESIZABLE;
    }
    flags
}

fn is_resize_hit_test(hit: LRESULT) -> bool {
    u32::try_from(hit).is_ok_and(|code| {
        matches!(
            code,
            HTLEFT
                | HTRIGHT
                | HTTOP
                | HTTOPLEFT
                | HTTOPRIGHT
                | HTBOTTOM
                | HTBOTTOMLEFT
                | HTBOTTOMRIGHT
                | HTBORDER
                | HTGROWBOX
        )
    })
}

fn filter_hit_test(hit: LRESULT, resizable: bool) -> LRESULT {
    if !resizable && is_resize_hit_test(hit) {
        HTCLIENT as LRESULT
    } else {
        hit
    }
}

pub(super) fn install(hwnd: HWND, pinned: bool, resizable: bool) -> Result<()> {
    // configure runs on the window's owning thread. Reinstalling this pair
    // updates the flags without adding another callback or owning heap data.
    let mut existing = 0usize;
    let preserved =
        if unsafe { GetWindowSubclass(hwnd, Some(window_proc), SUBCLASS_ID, &mut existing) } != 0 {
            existing
        } else {
            0
        };
    ensure!(
        unsafe {
            SetWindowSubclass(
                hwnd,
                Some(window_proc),
                SUBCLASS_ID,
                subclass_flags(pinned, resizable, preserved),
            )
        } != 0,
        "installing Agent Deck edge snapping"
    );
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
    let pinned = data & FLAG_PINNED != 0;
    let resizable = data & FLAG_RESIZABLE != 0;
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
    } else if message == WM_MOUSELEAVE || message == WM_NCMOUSELEAVE {
        if pointer_inside {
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
    } else if message == WM_MOVING && !pinned && lparam != 0 {
        // WM_MOVING supplies the proposed screen rectangle during the native
        // move loop. Adjust that proposal, never move the window recursively.
        let proposed = unsafe { &mut *(lparam as *mut RECT) };
        let frame = visible_frame(hwnd, *proposed);
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        let mut targets = SnapTargets::new(frame, snap_distance(dpi));
        let enumerated = unsafe {
            EnumDisplayMonitors(
                std::ptr::null_mut(),
                std::ptr::null(),
                Some(visit_monitor),
                &mut targets as *mut SnapTargets as LPARAM,
            )
        };
        if enumerated != 0 {
            targets.apply(proposed);
            return 1;
        }
    } else if message == WM_NCHITTEST && !resizable {
        let hit = unsafe { DefSubclassProc(hwnd, message, wparam, lparam) };
        return filter_hit_test(hit, false);
    } else if message == WM_SYSCOMMAND && !resizable && (wparam & 0xFFF0) == SC_SIZE as usize {
        return 0;
    } else if message == WM_GETMINMAXINFO && !resizable && lparam != 0 {
        let result = unsafe { DefSubclassProc(hwnd, message, wparam, lparam) };
        let minmax = unsafe { &mut *(lparam as *mut MINMAXINFO) };
        minmax.ptMinTrackSize = POINT { x: 0, y: 0 };
        return result;
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

fn snap_distance(dpi: u32) -> i32 {
    let dpi = if dpi == 0 { 96 } else { dpi };
    ((dpi * SNAP_DISTANCE as u32 + 48) / 96) as i32
}

pub(super) fn visible_frame(hwnd: HWND, proposed: RECT) -> RECT {
    let mut outer = RECT::default();
    let mut visible = RECT::default();
    unsafe {
        if GetWindowRect(hwnd, &mut outer) == 0
            || DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS as u32,
                &mut visible as *mut RECT as *mut _,
                size_of::<RECT>() as u32,
            ) < 0
        {
            return proposed;
        }
    }
    // DWM can return an empty frame for a hidden window. GPUI is DPI-aware,
    // so valid DWM and window rectangles are both physical screen coordinates.
    if visible.right <= visible.left
        || visible.bottom <= visible.top
        || visible.left < outer.left
        || visible.top < outer.top
        || visible.right > outer.right
        || visible.bottom > outer.bottom
    {
        return proposed;
    }
    RECT {
        left: proposed.left + visible.left - outer.left,
        top: proposed.top + visible.top - outer.top,
        right: proposed.right + visible.right - outer.right,
        bottom: proposed.bottom + visible.bottom - outer.bottom,
    }
}

unsafe extern "system" fn visit_monitor(
    monitor: HMONITOR,
    _: HDC,
    _: *mut RECT,
    data: LPARAM,
) -> i32 {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
        let targets = unsafe { &mut *(data as *mut SnapTargets) };
        targets.consider(info.rcWork);
    }
    1
}

struct SnapTargets {
    frame: RECT,
    distance: i32,
    x: Option<i32>,
    y: Option<i32>,
}

impl SnapTargets {
    fn new(frame: RECT, distance: i32) -> Self {
        Self {
            frame,
            distance,
            x: None,
            y: None,
        }
    }

    fn consider(&mut self, work: RECT) {
        // Every monitor contributes its own work-area edges, including shared
        // seams and taskbars on secondary displays. Ignore distant edge segments.
        let frame = self.frame;
        if frame.bottom >= work.top - self.distance && frame.top <= work.bottom + self.distance {
            for offset in [work.left - frame.left, work.right - frame.right] {
                choose_nearest(&mut self.x, offset, self.distance);
            }
        }
        if frame.right >= work.left - self.distance && frame.left <= work.right + self.distance {
            for offset in [work.top - frame.top, work.bottom - frame.bottom] {
                choose_nearest(&mut self.y, offset, self.distance);
            }
        }
    }

    fn apply(&self, proposed: &mut RECT) {
        let x = self.x.unwrap_or_default();
        let y = self.y.unwrap_or_default();
        proposed.left += x;
        proposed.right += x;
        proposed.top += y;
        proposed.bottom += y;
    }
}

fn choose_nearest(best: &mut Option<i32>, offset: i32, distance: i32) {
    if offset.abs() <= distance && best.is_none_or(|current| offset.abs() < current.abs()) {
        *best = Some(offset);
    }
}

#[cfg(test)]
#[path = "snap_tests.rs"]
mod tests;
