mod backend;
mod handle;
mod host;
mod kitty_stream;
mod launch;
mod lease;
mod pty;
pub(crate) mod screen {
    pub use corvid_vt::{CellWidth, ScreenSnapshot, TerminalScreen, is_bidi_control};
}
mod session;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod shell_env;
mod ui;
mod wakeup;
mod worker;

pub(crate) use handle::{Action, AttachSpec, Event, Render, TerminalHandle, worker_phase_name};
pub(crate) use launch::{Launch, LaunchScope, RetainedTerminal};
pub use pty::TerminalPty;
pub use screen::TerminalScreen;
pub(crate) use ui::composition::render_plugin_tui_frame;
pub(crate) use ui::keys::{InputMode, Keymap, TabCommand};
pub(crate) use ui::navigation::Mouse;
pub(crate) use ui::status::TuiViewport;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use host::ADOPT_COMMAND as HOST_ADOPT_COMMAND;
pub(crate) use host::COMMAND as HOST_COMMAND;
pub(crate) use host::HostConfig;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use host::run_adopt_helper;
pub use host::run_helper;
