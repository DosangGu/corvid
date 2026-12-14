use corvid_agent_deck_ui::deck_core::native::{Capabilities, NativeError};
use corvid_async::watch;

use crate::app::signal::UiSignal;

#[cfg_attr(target_os = "linux", allow(dead_code))]
#[derive(Clone)]
pub(crate) struct Callbacks {
    pub issues: watch::Sender<Option<NativeError>>,
    pub capabilities: watch::Sender<Capabilities>,
    pub signal: UiSignal,
}

#[cfg(any(not(target_os = "linux"), test))]
impl Callbacks {
    pub fn issue(&self, error: NativeError) {
        self.issues.send_replace(Some(error));
    }
}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub(crate) use linux::start;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub(crate) use macos::{shutdown_on_main, start, yield_activation};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::{identify, start};
