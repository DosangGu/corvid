use anyhow::{Result, ensure};
use gpui::{App, Pixels, Size, Window};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
    MonitorFromPoint, MonitorFromRect, MonitorFromWindow,
};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows_sys::Win32::UI::Shell::{ABM_GETTASKBARPOS, APPBARDATA, SHAppBarMessage};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

#[path = "windows/snap.rs"]
mod snap;

fn handle(window: &Window) -> Result<HWND> {
    let raw = HasWindowHandle::window_handle(window)
        .map_err(|error| anyhow::anyhow!("accessing Agent Deck window: {error}"))?;
    let RawWindowHandle::Win32(raw) = raw.as_raw() else {
        anyhow::bail!("Agent Deck needs a Win32 window");
    };
    Ok(raw.hwnd.get() as HWND)
}

pub fn start_move(window: &Window) -> Result<()> {
    let hwnd = handle(window)?;
    // GPUI captures client mouse presses and its focusable root prevents
    // default non-client dragging. Queue the native move after dispatch,
    // so the modal move loop cannot re-enter a borrowed GPUI view.
    unsafe {
        ReleaseCapture();
        ensure!(
            PostMessageW(hwnd, WM_SYSCOMMAND, (SC_MOVE | HTCAPTION) as usize, 0) != 0,
            "starting Agent Deck window move"
        );
    }
    Ok(())
}

pub fn hide(window: &Window) -> Result<()> {
    unsafe {
        ShowWindow(handle(window)?, SW_HIDE);
    }
    Ok(())
}

pub fn show(window: &Window, activate: bool, cx: &App) -> Result<()> {
    let hwnd = handle(window)?;
    // Show after the queued resize and alignment. GPUI activation would apply
    // its stored placement for a hidden window and undo the tray placement.
    cx.foreground_executor()
        .spawn(async move {
            unsafe {
                let command = if IsIconic(hwnd) != 0 {
                    SW_RESTORE
                } else if activate {
                    SW_SHOW
                } else {
                    SW_SHOWNA
                };
                ShowWindow(hwnd, command);
                if activate {
                    SetForegroundWindow(hwnd);
                }
            }
        })
        .detach();
    Ok(())
}

pub fn configure(window: &Window, pinned: bool, expanded: bool) -> Result<()> {
    let hwnd = handle(window)?;
    let resizable = expanded && !pinned;
    snap::install(hwnd, pinned, resizable)?;
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32
            & !(WS_CAPTION | WS_THICKFRAME | WS_SYSMENU | WS_MAXIMIZEBOX | WS_MINIMIZEBOX);
        let resize = if resizable { WS_THICKFRAME } else { 0 };
        SetWindowLongW(hwnd, GWL_STYLE, (style | resize) as i32);
        let extended = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        SetWindowLongW(
            hwnd,
            GWL_EXSTYLE,
            ((extended | WS_EX_TOOLWINDOW) & !WS_EX_APPWINDOW) as i32,
        );
        ensure!(
            SetWindowPos(
                hwnd,
                if pinned { HWND_TOPMOST } else { HWND_NOTOPMOST },
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED
            ) != 0,
            "updating Agent Deck window style"
        );
    }
    Ok(())
}

fn dpi_scale(dpi: u32) -> f32 {
    if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 }
}

fn outer_size(size: Size<Pixels>, scale: f32, window: RECT, client: RECT) -> [i32; 2] {
    let border_width = ((window.right - window.left) - (client.right - client.left)).max(0);
    let border_height = ((window.bottom - window.top) - (client.bottom - client.top)).max(0);
    [
        (f32::from(size.width) * scale).round() as i32 + border_width,
        (f32::from(size.height) * scale).round() as i32 + border_height,
    ]
}

pub fn set_bounds(window: &mut Window, size: Size<Pixels>, initial: bool, cx: &App) -> Result<()> {
    let hwnd = handle(window)?;
    let scale = window.scale_factor();
    let anchored = unsafe {
        let monitor = if initial {
            tray_monitor()
        } else {
            MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST)
        };
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let mut rect = RECT::default();
        let mut client = RECT::default();
        ensure!(
            GetMonitorInfoW(monitor, &mut info) != 0
                && GetWindowRect(hwnd, &mut rect) != 0
                && GetClientRect(hwnd, &mut client) != 0,
            "reading Agent Deck monitor bounds"
        );
        let target = outer_size(size, scale, rect, client);
        let gap = (12. * scale).round() as i32;
        let anchored = initial || at_default_position(info.rcWork, rect, gap);
        let (x, y) = position(info.rcWork, target, rect, anchored, gap);
        ensure!(
            SetWindowPos(
                hwnd,
                std::ptr::null_mut(),
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOZORDER
            ) != 0,
            "placing Agent Deck window"
        );
        anchored
    };
    // Resize on the foreground executor using the live non-client border delta
    // rather than GPUI's window.resize(), which adds its creation-time
    // thick-frame border_offset even after WS_THICKFRAME is removed.
    cx.foreground_executor()
        .spawn(async move {
            if let Err(error) = apply_size(hwnd, size, initial, anchored) {
                eprintln!("Could not size Agent Deck: {error:#}");
            }
        })
        .detach();
    Ok(())
}

fn tray_monitor() -> HMONITOR {
    let mut taskbar = APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        ..Default::default()
    };
    // The shell's taskbar owns the notification area. Cursor position is not
    // a stable default, particularly when Deck starts in the background.
    unsafe {
        if SHAppBarMessage(ABM_GETTASKBARPOS, &mut taskbar) != 0 {
            MonitorFromRect(&taskbar.rc, MONITOR_DEFAULTTOPRIMARY)
        } else {
            MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY)
        }
    }
}

fn at_default_position(work: RECT, current: RECT, gap: i32) -> bool {
    let (x, y) = super::super::bottom_right(
        [work.left, work.top, work.right, work.bottom],
        [current.right - current.left, current.bottom - current.top],
        gap,
    );
    (current.left - x).abs() <= 1 && (current.top - y).abs() <= 1
}

fn position(work: RECT, size: [i32; 2], current: RECT, anchored: bool, gap: i32) -> (i32, i32) {
    let work = [work.left, work.top, work.right, work.bottom];
    if anchored {
        super::super::bottom_right(work, size, gap)
    } else {
        super::super::window_position(work, size, false, [current.left, current.top])
    }
}

fn apply_size(hwnd: HWND, size: Size<Pixels>, initial: bool, anchored: bool) -> Result<()> {
    if unsafe { IsWindow(hwnd) } == 0 {
        return Ok(());
    }
    for _ in 0..2 {
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let mut rect = RECT::default();
        let mut client = RECT::default();
        unsafe {
            let dpi_before = GetDpiForWindow(hwnd);
            let scale = dpi_scale(dpi_before);
            let monitor = if initial {
                tray_monitor()
            } else {
                MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST)
            };
            ensure!(
                GetMonitorInfoW(monitor, &mut info) != 0
                    && GetWindowRect(hwnd, &mut rect) != 0
                    && GetClientRect(hwnd, &mut client) != 0,
                "reading Agent Deck bounds for sizing"
            );
            let target = outer_size(size, scale, rect, client);
            let gap = (12. * scale).round() as i32;
            let (x, y) = position(info.rcWork, target, rect, anchored, gap);
            ensure!(
                SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    x,
                    y,
                    target[0],
                    target[1],
                    SWP_NOACTIVATE | SWP_NOZORDER
                ) != 0,
                "sizing and aligning Agent Deck window"
            );
            if !initial || GetDpiForWindow(hwnd) == dpi_before {
                break;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "windows/tests.rs"]
mod tests;
