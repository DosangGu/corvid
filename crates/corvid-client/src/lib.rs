#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod attach;
mod control;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod daemon_control;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use daemon_control::DaemonStartupExited;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod mcp;
mod transport;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod view_state;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use attach::{
    AttachOptions, KeyBinding, KeyboardProtocolMode, TuiKeybindingOverrides, TuiKeybindings,
    ViewRestoreFailed, attach, check_tty, parse_palette_key_args,
};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use compio_connection::compio_ping;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use compio_relay::{compio_relay, compio_relay_tui};
pub use control::restore::AttachRecovery;
pub use control::snapshot::SnapshotWatch;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use control::snapshot::{snapshot, watch_snapshot};
#[cfg(windows)]
pub use control::upgrade::UpgradeTarget;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use control::upgrade::{UpgradeTarget, prepare_upgrade_for};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use control::upgrade::{prepare_daemon_handoff, prepare_daemon_upgrade};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use control::{clients, host, ping, status, workspaces};
#[cfg(windows)]
pub use transport::endpoint::check_system_openssh;
pub use transport::endpoint::{
    ControlEndpoint, DaemonInstallation, HostPlatform, InteractiveConnection, RemoteHost,
    RemoteServiceStream, RemoteServiceStreamEvent, SshAlias, WslDistribution,
};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use transport::runtime::{daemon_missing, runtime_path, tui_runtime};
pub use transport::ssh_retry::SshRetry;
pub use transport::time as endpoint_time;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use transport::{compio_connection, compio_relay};
