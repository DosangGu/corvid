#[cfg(any(target_os = "linux", target_os = "macos", windows))]
mod attach;
mod control;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod daemon_control;
mod transport;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod view_state;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use attach::{AttachOptions, attach, check_tty};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use compio_connection::{compio_host, compio_ping};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use compio_relay::{compio_relay, compio_relay_tui};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use compio_relay::{compio_relay as relay, compio_relay_tui as relay_tui};
pub use control::restore::AttachRecovery;
pub use control::snapshot::SnapshotWatch;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use control::snapshot::{snapshot, watch_snapshot};
#[cfg(windows)]
pub use control::upgrade::UpgradeTarget;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use control::upgrade::{UpgradeTarget, prepare_upgrade, prepare_upgrade_for};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use control::upgrade::{prepare_daemon_handoff, prepare_daemon_upgrade};
pub use control::{ControllerRequest, ControllerScope};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use control::{agents, clients, controller, host, ping, status, workspaces};
pub use transport::endpoint::CompioPresentation;
#[cfg(windows)]
pub use transport::endpoint::check_system_openssh;
pub use transport::endpoint::{
    ControlEndpoint, DaemonInstallation, HostPlatform, InteractiveConnection, RemoteHost, SshAlias,
    WslDistribution,
};
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub use transport::runtime::{daemon_missing, runtime_path, tui_runtime};
pub use transport::ssh_retry::SshRetry;
pub use transport::time as endpoint_time;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use transport::{compio_connection, compio_relay};
