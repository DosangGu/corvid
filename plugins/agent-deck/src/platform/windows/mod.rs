use std::ptr::{null, null_mut};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::Callbacks;
use corvid_agent_deck_ui::deck_core::native::{
    Availability, Capabilities, NativeError, NativeServices, Status,
};

const TRAY: u32 = WM_APP + 1;
const COMMAND: u32 = WM_APP + 2;
const KEY_SELECTED: u32 = NIN_SELECT | NINF_KEY;
const DESKTOP_APP_ID: &str = "Corvid.Desktop";

pub fn identify() -> Result<()> {
    let identity = wide(DESKTOP_APP_ID);
    let hr = unsafe { SetCurrentProcessExplicitAppUserModelID(identity.as_ptr()) };
    ensure!(hr >= 0, "setting Agent Deck application identity: {hr:#x}");
    Ok(())
}

#[derive(Default)]
struct Pending {
    status: Option<Status>,
}

pub(crate) struct Windows {
    window: usize,
    pending: Arc<Mutex<Pending>>,
    callbacks: Callbacks,
    worker: Option<JoinHandle<()>>,
}

pub(crate) fn start(callbacks: Callbacks) -> Result<Windows> {
    callbacks.capabilities.send_replace(Capabilities {
        status_icon: Availability::Starting,
    });
    let pending = Arc::new(Mutex::new(Pending::default()));
    let worker_pending = pending.clone();
    let worker_callbacks = callbacks.clone();
    let (ready, started) = sync_channel(1);
    let worker = std::thread::Builder::new()
        .name("corvid-agent-deck-tray".into())
        .spawn(move || {
            let result = run(worker_pending, worker_callbacks.clone(), &ready);
            worker_callbacks
                .capabilities
                .send_modify(|state| *state = state.stopped());
            if let Err(error) = result {
                let message = error.to_string();
                let _ = ready.try_send(Err(message.clone()));
                worker_callbacks.issue(NativeError::Rejected(message));
            }
        })?;
    let window = started
        .recv_timeout(Duration::from_secs(5))
        .context("Agent Deck tray startup timed out")?
        .map_err(anyhow::Error::msg)?;
    Ok(Windows {
        window,
        pending,
        callbacks,
        worker: Some(worker),
    })
}

impl Windows {
    fn post(&self, pending: &Pending) -> Result<(), NativeError> {
        // A posted message covers the pending update. Hold the lock until the
        // update is installed, so a failed wake never leaves a queued command.
        if pending.status.is_none()
            && unsafe { PostMessageW(self.window as HWND, COMMAND, 0, 0) } == 0
        {
            return Err(NativeError::Disconnected);
        }
        Ok(())
    }
}

impl NativeServices for Windows {
    fn update_status(&mut self, status: Status) -> Result<(), NativeError> {
        self.callbacks.capabilities.borrow().status_icon.check()?;
        let mut pending = self.pending.lock().map_err(|_| NativeError::Disconnected)?;
        self.post(&pending)?;
        pending.status = Some(status);
        Ok(())
    }
}

impl Drop for Windows {
    fn drop(&mut self) {
        // WM_CLOSE does not depend on free space in Pending.
        unsafe {
            if PostMessageW(self.window as HWND, WM_CLOSE, 0, 0) == 0 {
                SendNotifyMessageW(self.window as HWND, WM_CLOSE, 0, 0);
            }
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct State {
    pending: Arc<Mutex<Pending>>,
    callbacks: Callbacks,
    tray: NOTIFYICONDATAW,
    restart: u32,
}

fn run(
    pending: Arc<Mutex<Pending>>,
    callbacks: Callbacks,
    ready: &SyncSender<Result<usize, String>>,
) -> Result<()> {
    let class = wide("CorvidAgentDeckTray");
    let module = unsafe { GetModuleHandleW(null()) };
    let wc = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: module,
        lpszClassName: class.as_ptr(),
        ..Default::default()
    };
    ensure!(
        unsafe { RegisterClassW(&wc) } != 0,
        "cannot register Agent Deck tray window"
    );
    let mut state = Box::new(State {
        pending,
        callbacks,
        tray: NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: TRAY,
            hIcon: unsafe { LoadIconW(module, icon_resource(2)) },
            ..Default::default()
        },
        restart: unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) },
    });
    let window = unsafe {
        CreateWindowExW(
            0,
            class.as_ptr(),
            class.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            module,
            (&mut *state as *mut State).cast(),
        )
    };
    ensure!(!window.is_null(), "cannot create Agent Deck tray window");
    state.tray.hWnd = window;
    set_text(&mut state.tray.szTip, "Corvid Agent Deck — connecting");
    if !state.install() {
        unsafe {
            DestroyWindow(window);
            UnregisterClassW(class.as_ptr(), module);
        }
        anyhow::bail!("cannot add Agent Deck to the system tray");
    }
    state.callbacks.capabilities.send_replace(Capabilities {
        status_icon: Availability::Ready,
    });
    if ready.send(Ok(window as usize)).is_err() {
        unsafe {
            DestroyWindow(window);
        }
    }
    let mut message = MSG::default();
    let outcome = loop {
        let result = unsafe { GetMessageW(&mut message, null_mut(), 0, 0) };
        if result <= 0 {
            break result;
        }
        unsafe {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    };
    unsafe {
        if IsWindow(window) != 0 {
            DestroyWindow(window);
        }
        UnregisterClassW(class.as_ptr(), module);
    }
    state
        .callbacks
        .capabilities
        .send_modify(|capabilities| *capabilities = capabilities.stopped());
    if let Ok(mut pending) = state.pending.lock() {
        *pending = Pending::default();
    }
    drop(state);
    ensure!(outcome == 0, "Windows tray message loop failed");
    Ok(())
}

impl State {
    fn install(&mut self) -> bool {
        if unsafe { Shell_NotifyIconW(NIM_ADD, &self.tray) } == 0 {
            return false;
        }
        self.tray.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        unsafe {
            Shell_NotifyIconW(NIM_SETVERSION, &self.tray);
        }
        true
    }

    fn commands(&mut self) {
        let Ok(mut pending) = self.pending.lock() else {
            self.callbacks.issue(NativeError::Disconnected);
            return;
        };
        let batch = std::mem::take(&mut *pending);
        drop(pending);
        if let Some(status) = batch.status {
            self.update_status(status);
        }
    }

    fn update_status(&mut self, status: Status) {
        set_text(&mut self.tray.szTip, &status.text);
        self.tray.hIcon = unsafe {
            LoadIconW(
                GetModuleHandleW(null()),
                icon_resource(if status.attention { 3 } else { 2 }),
            )
        };
        if unsafe { Shell_NotifyIconW(NIM_MODIFY, &self.tray) } == 0 {
            self.callbacks.issue(NativeError::Rejected(
                "Could not update Windows tray icon".into(),
            ));
        }
    }
}

fn menu(window: HWND) {
    unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        for (id, caption) in [(1, "Open Corvid Agent Deck"), (4, "Quit Corvid Agent Deck")] {
            AppendMenuW(menu, MF_STRING, id, wide(caption).as_ptr());
        }
        let mut point = POINT::default();
        GetCursorPos(&mut point);
        SetForegroundWindow(window);
        TrackPopupMenu(menu, TPM_LEFTBUTTON, point.x, point.y, 0, window, null());
        DestroyMenu(menu);
        PostMessageW(window, WM_NULL, 0, 0);
    }
}

fn menu_action(selected: u32, callbacks: &Callbacks) {
    match selected {
        1 => callbacks.signal.reopen_from_tray(),
        4 => callbacks.signal.quit(),
        _ => {}
    }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_NCCREATE {
        let create = unsafe { &*(lparam as *const CREATESTRUCTW) };
        unsafe {
            SetWindowLongPtrW(window, GWLP_USERDATA, create.lpCreateParams as isize);
        }
    }
    let pointer = unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) } as *mut State;
    if !pointer.is_null() {
        let state = unsafe { &mut *pointer };
        if message == state.restart && state.restart != 0 {
            let installed = state.install();
            state.callbacks.capabilities.send_modify(|capabilities| {
                capabilities.status_icon = if installed {
                    Availability::Ready
                } else {
                    Availability::Unavailable
                };
            });
            if !installed {
                state.callbacks.issue(NativeError::Rejected(
                    "Could not restore Windows tray icon".into(),
                ));
            }
            return 0;
        }
        match message {
            COMMAND => {
                state.commands();
                return 0;
            }
            WM_COMMAND if lparam == 0 && wparam <= u16::MAX as usize => {
                menu_action(wparam as u32, &state.callbacks);
                return 0;
            }
            TRAY => {
                match (lparam as u32) & 0xffff {
                    WM_LBUTTONUP | NIN_SELECT | KEY_SELECTED => {
                        state.callbacks.signal.reopen_from_tray();
                    }
                    WM_CONTEXTMENU | WM_RBUTTONUP => {
                        menu(window);
                    }
                    _ => {}
                }
                return 0;
            }
            WM_CLOSE => {
                unsafe {
                    DestroyWindow(window);
                }
                return 0;
            }
            WM_DESTROY => {
                unsafe {
                    Shell_NotifyIconW(NIM_DELETE, &state.tray);
                    PostQuitMessage(0);
                }
                return 0;
            }
            _ => {}
        }
    }
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

fn icon_resource(id: u16) -> *const u16 {
    // Win32 MAKEINTRESOURCE encodes a resource ID, not a dereferenceable pointer.
    id as usize as *const u16
}

fn set_text<const N: usize>(buffer: &mut [u16; N], value: &str) {
    buffer.fill(0);
    for (target, value) in buffer[..N - 1].iter_mut().zip(value.encode_utf16()) {
        *target = value;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quit_sets_signal_directly() {
        let mut callbacks = Callbacks {
            issues: corvid_async::watch::channel(None).0,
            capabilities: corvid_async::watch::channel(Default::default()).0,
            signal: crate::app::signal::UiSignal::default(),
        };
        menu_action(4, &callbacks);
        assert!(callbacks.signal.quitting());

        callbacks.signal = Default::default();
        menu_action(1, &callbacks);
        assert_eq!(
            callbacks.signal.take_presentation(),
            Some(crate::app::signal::Presentation::ReopenFromTray)
        );
    }

    #[test]
    fn set_text_truncates_with_nul_terminator() {
        let mut buf = [0xFFFFu16; 6];
        set_text(&mut buf, "abc");
        assert_eq!(&buf[..4], &[b'a' as u16, b'b' as u16, b'c' as u16, 0]);

        let mut exact = [0xFFFFu16; 6];
        set_text(&mut exact, "12345");
        assert_eq!(exact[5], 0);
        assert_eq!(String::from_utf16_lossy(&exact[..5]), "12345");

        let mut overflow = [0xFFFFu16; 6];
        set_text(&mut overflow, "123456789");
        assert_eq!(overflow[5], 0);
        assert_eq!(String::from_utf16_lossy(&overflow[..5]), "12345");

        let mut unicode = [0xFFFFu16; 6];
        set_text(&mut unicode, "한글테스트입니다");
        assert_eq!(unicode[5], 0);
        assert_eq!(String::from_utf16_lossy(&unicode[..5]), "한글테스트");
    }

    #[test]
    fn identify_sets_desktop_app_user_model_id() -> Result<()> {
        identify()?;
        let mut raw: *mut u16 = null_mut();
        let hr = unsafe { GetCurrentProcessExplicitAppUserModelID(&mut raw) };
        ensure!(hr >= 0, "reading AppUserModelID: {hr:#x}");
        assert!(!raw.is_null());
        let mut len = 0usize;
        unsafe {
            while *raw.add(len) != 0 {
                len += 1;
            }
        }
        let actual = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(raw, len) });
        unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(raw.cast())) };
        assert_eq!(actual, DESKTOP_APP_ID);
        Ok(())
    }
}
