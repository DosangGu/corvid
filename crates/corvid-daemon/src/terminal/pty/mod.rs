#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use unix::TerminalPty;
#[cfg(windows)]
pub use windows::TerminalPty;
