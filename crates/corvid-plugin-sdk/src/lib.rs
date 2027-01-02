//! Out-of-process Rust SDK for native (`feature = "native"`) and WebAssembly
//! (`feature = "wasm"`) Corvid plugins.
//!
//! Hides internal `prost` and `compio` details behind `serde`-serializable
//! domain DTOs and an internal I/O worker + `async-channel`, exposing both
//! synchronous and runtime-agnostic `*_async` methods (`HostClient`,
//! `HubClient`, `PaneSurface`, and `WasmHostClient`).
//!
//! Licensed under `GPL-3.0-or-later` so plugin users can inspect how plugins
//! running on their machines work; core Corvid binaries remain `Apache-2.0`.
//! Feature-gated symbols are written in backticks rather than intra-doc links
//! so `--no-default-features --features wasm` rustdoc builds stay clean.

#[cfg(any(feature = "native", feature = "wasm"))]
mod codec;
#[cfg(feature = "native")]
pub mod env;
pub mod error;
#[cfg(feature = "native")]
pub mod host;
#[cfg(feature = "native")]
pub mod hub;
#[cfg(feature = "native")]
pub mod pane;
pub mod types;
#[cfg(feature = "wasm")]
pub mod wasm;

#[cfg(feature = "native")]
pub use env::{ENV_HOST_LIFETIME_STDIN, ENV_HOST_PID, ENV_HOST_START_TIME, PluginEnv};
pub use error::SdkError;
#[cfg(feature = "native")]
pub use host::{HostClient, HostEventReceiver};
#[cfg(feature = "native")]
pub use hub::{HubClient, HubServiceEvent, HubServiceSubscription, HubSubscription};
#[cfg(feature = "native")]
pub use pane::{
    FILE_VIEWER_VIEW_KIND, FileViewerState, OpenPluginPaneRequest, OpenedPluginPane, PANE_MOD_ALT,
    PANE_MOD_CTRL, PANE_MOD_META, PANE_MOD_SHIFT, PaneAttachInfo, PaneCursorShape, PaneHostEvent,
    PaneInput, PaneModifiers, PaneOpenTarget, PanePixelRect, PanePointerButton, PanePointerKind,
    PaneSurface, PaneSurfaceConfig, PaneSurfaceTransport, PaneTabArrangeAction, PaneThemePalette,
    PresentOptions,
};
pub use types::{
    CapabilityBoundary, ClearPaneResumeRequest, ExecutionContextEntrySummary, FocusTarget,
    HostConnection, HostEvent, HostInfo, HttpHeader, HttpRequest, HttpResponse, HubEvent, HubTopic,
    PaneLaunchRequest, PaneLaunchTarget, PermissionTargetScope, PluginCommand, PluginConfigFile,
    PluginManifest, PluginNotification, PluginNotificationAction, PluginPermission, PluginRuntime,
    PluginTrust, ProgramPhase, ProgramResumeSummary, ProgramStatusSummary, ProgramWaitKind,
    RegisterPaneResumeRequest, ReportedDirectorySummary, RestoreSessionMode, RestoreSessionRequest,
    ServiceCall, ServiceEvent, TerminalInfo, TerminalKey, TerminalNotificationActionSummary,
    TerminalNotificationObservationSummary, TerminalProcessInfo, TerminalTarget, UserVarSummary,
    WorkspaceDirEntry, WorkspaceGitQueryRequest, WorkspaceGitQueryResponse,
    WorkspaceListDirResponse, WorkspaceReadFileRequest, WorkspaceReadFileResponse,
    WorkspaceScmQueryRequest, WorkspaceScmQueryResponse, clean_title, sanitize_display_text,
};
#[cfg(feature = "wasm")]
pub use wasm::{PluginGuest, WasmEvent, WasmGuestEvent, WasmHostClient, WasmPluginInit};

#[cfg(all(feature = "native", any(unix, test)))]
fn watch_reader_eof<R, F>(mut reader: R, on_eof: F) -> std::io::Result<std::thread::JoinHandle<()>>
where
    R: std::io::Read + Send + 'static,
    F: FnOnce() + Send + 'static,
{
    std::thread::Builder::new()
        .name("corvid-host-liveness".into())
        .spawn(move || {
            let mut buf = [0u8; 64];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => continue,
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            on_eof();
        })
}

#[cfg(all(feature = "native", windows))]
fn process_creation_time(handle: windows_sys::Win32::Foundation::HANDLE) -> Option<u64> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetProcessTimes;

    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let ok = unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) };
    if ok == 0 {
        return None;
    }
    Some((u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime))
}

#[cfg(all(feature = "native", windows))]
fn watch_windows_process_exit<F>(
    host_pid: u32,
    expected_start_time: Option<u64>,
    on_host_exit: F,
) -> std::io::Result<std::thread::JoinHandle<()>>
where
    F: FnOnce() + Send + 'static,
{
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        INFINITE, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        WaitForSingleObject,
    };

    std::thread::Builder::new()
        .name("corvid-host-liveness".into())
        .spawn(move || {
            let handle = unsafe {
                OpenProcess(
                    PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                    0,
                    host_pid,
                )
            };
            if handle.is_null() {
                on_host_exit();
                return;
            }
            if let Some(expected) = expected_start_time
                && let Some(actual) = process_creation_time(handle)
                && actual != expected
            {
                unsafe {
                    CloseHandle(handle);
                }
                on_host_exit();
                return;
            }
            unsafe {
                WaitForSingleObject(handle, INFINITE);
                CloseHandle(handle);
            }
            on_host_exit();
        })
}

/// Watches host process liveness and invokes `on_host_exit` when the host exits.
///
/// On Unix, watches stdin for EOF when launched under a host liveness pipe
/// (`CORVID_HOST_LIFETIME_STDIN=1`). On Windows, waits on the host process handle
/// from `CORVID_HOST_PID` (with optional `CORVID_HOST_START_TIME` PID-reuse guard).
/// Returns `true` if a watcher thread was started.
#[cfg(feature = "native")]
pub fn watch_host_liveness<F>(on_host_exit: F) -> bool
where
    F: FnOnce() + Send + 'static,
{
    #[cfg(unix)]
    {
        if std::env::var_os(ENV_HOST_LIFETIME_STDIN).is_some_and(|v| v == "1") {
            return watch_reader_eof(std::io::stdin(), on_host_exit).is_ok();
        }
        false
    }
    #[cfg(windows)]
    {
        let Some(host_pid) = std::env::var(ENV_HOST_PID)
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|&pid| pid > 0)
        else {
            return false;
        };
        let expected_start_time = std::env::var(ENV_HOST_START_TIME)
            .ok()
            .and_then(|v| v.parse::<u64>().ok());
        watch_windows_process_exit(host_pid, expected_start_time, on_host_exit).is_ok()
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = on_host_exit;
        false
    }
}

#[cfg(all(test, feature = "native"))]
mod tests {
    use super::watch_reader_eof;

    #[test]
    fn watch_reader_eof_invokes_callback_when_stream_ends() {
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = watch_reader_eof(std::io::Cursor::new(b"ping".to_vec()), move || {
            let _ = tx.send(());
        })
        .expect("spawn liveness watcher");
        rx.recv_timeout(std::time::Duration::from_secs(2))
            .expect("EOF callback should fire promptly");
        handle.join().expect("join watcher");
    }

    #[cfg(windows)]
    #[test]
    fn watch_windows_process_exit_invokes_callback_when_host_exits() {
        use std::os::windows::io::AsRawHandle;
        use std::process::Command;

        let mut host = Command::new("cmd.exe")
            .args(["/C", "ping", "-n", "30", "127.0.0.1"])
            .spawn()
            .expect("spawn dummy host");
        let start_time = super::process_creation_time(host.as_raw_handle() as _);
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = super::watch_windows_process_exit(host.id(), start_time, move || {
            let _ = tx.send(());
        })
        .expect("spawn Windows host liveness watcher");

        host.kill().expect("kill dummy host");
        host.wait().expect("wait dummy host");
        rx.recv_timeout(std::time::Duration::from_secs(3))
            .expect("callback should fire when host exits");
        handle.join().expect("join watcher");
    }

    #[cfg(windows)]
    #[test]
    fn watch_windows_process_exit_invokes_callback_immediately_on_start_time_mismatch() {
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = super::watch_windows_process_exit(std::process::id(), Some(0), move || {
            let _ = tx.send(());
        })
        .expect("spawn Windows host liveness watcher");

        rx.recv_timeout(std::time::Duration::from_secs(2))
            .expect("callback should fire promptly on start-time mismatch");
        handle.join().expect("join watcher");
    }
}
