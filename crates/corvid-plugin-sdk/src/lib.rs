pub mod env;
pub mod error;
pub mod host;
pub mod hub;
pub mod pane;
pub mod types;

pub use env::{ENV_HOST_LIFETIME_STDIN, PluginEnv};
pub use error::SdkError;
pub use host::{HostClient, HostEventReceiver};
pub use hub::{HubClient, HubSubscription};
pub use pane::{
    FILE_VIEWER_VIEW_KIND, FileViewerState, OpenPluginPaneRequest, OpenedPluginPane, PANE_MOD_ALT,
    PANE_MOD_CTRL, PANE_MOD_META, PANE_MOD_SHIFT, PaneAttachInfo, PaneCursorShape, PaneHostEvent,
    PaneInput, PaneModifiers, PaneOpenTarget, PanePixelRect, PanePointerButton, PanePointerKind,
    PaneSurface, PaneSurfaceConfig, PaneSurfaceTransport, PaneTabArrangeAction, PaneThemePalette,
    PresentOptions,
};
pub use types::{
    CapabilityBoundary, ExecutionContextEntrySummary, FocusTarget, HostConnection, HostEvent,
    HostInfo, HttpHeader, HttpRequest, HttpResponse, HubEvent, HubTopic, PaneLaunchRequest,
    PaneLaunchTarget, PermissionTargetScope, PluginCommand, PluginManifest, PluginNotification,
    PluginNotificationAction, PluginPermission, PluginTrust, ProgramPhase, ProgramResumeSummary,
    ProgramStatusSummary, ProgramWaitKind, ReportedDirectorySummary, RestoreSessionMode,
    RestoreSessionRequest, ServiceCall, ServiceEvent, TerminalInfo, TerminalKey,
    TerminalNotificationActionSummary, TerminalNotificationObservationSummary, TerminalTarget,
    UserVarSummary, WorkspaceDirEntry, WorkspaceGitQueryRequest, WorkspaceGitQueryResponse,
    WorkspaceListDirResponse, WorkspaceReadFileRequest, WorkspaceReadFileResponse,
    WorkspaceScmQueryRequest, WorkspaceScmQueryResponse,
};

#[cfg(any(unix, test))]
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

/// Watches stdin for EOF when launched under a host liveness pipe (`CORVID_HOST_LIFETIME_STDIN=1`).
/// Returns `true` if a watcher thread was started.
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
    #[cfg(not(unix))]
    {
        let _ = on_host_exit;
        false
    }
}

#[cfg(test)]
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
}
