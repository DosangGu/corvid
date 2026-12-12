mod ipc;
pub mod monitor;
mod platform;
mod service;
mod state;

pub use corvid_hub as hub;
pub use ipc::run_native;
pub use ipc::{
    PRESENTATION_ATTENTION_CAPABILITY, PRESENTATION_ATTENTION_LIMIT, PRESENTATION_CAPABILITY,
    PRESENTATION_PAGE_SIZE, PRESENTATION_RUNS_CAPABILITY, PRESENTATION_WATCH_CAPABILITY,
    PresentationAddress, PresentationClient, run, run_for_endpoint,
};
#[cfg(windows)]
pub use ipc::{WEZTERM_CAPABILITY, WEZTERM_SELECTION_CAPABILITY};
#[cfg(windows)]
pub use monitor::doctor::{Check, CheckStatus, diagnose};
#[cfg(any(windows, target_os = "macos"))]
pub use monitor::launch;
#[cfg(windows)]
pub use platform::{WezTermCandidate, discover_wezterm_panes};
pub use state::priority;
pub use state::slots::{MAX_SLOTS, MAX_TRACKED, RunKey, RunObservation, Slot, SlotLayout};
pub use state::store::{Config, HostEndpoint, Recovery, Store, initialize};
