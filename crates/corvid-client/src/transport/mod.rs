#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) mod compio_connection;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) mod compio_relay;
pub(crate) mod endpoint;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) mod runtime;
pub(crate) mod ssh_retry;
pub mod time;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use corvid_protocol::unix::SocketRole;
#[cfg(windows)]
pub(crate) use corvid_protocol::windows::DaemonPipe as SocketRole;
