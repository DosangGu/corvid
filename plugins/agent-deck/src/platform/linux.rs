use corvid_agent_deck_ui::deck_core::native::{
    Availability, Capabilities, NativeError, NativeServices, Status,
};

use super::Callbacks;

pub(crate) struct Linux {
    _capabilities: corvid_async::watch::Sender<Capabilities>,
}

pub(crate) fn start(callbacks: Callbacks) -> anyhow::Result<Linux> {
    callbacks.capabilities.send_replace(Capabilities {
        status_icon: Availability::Unsupported,
    });
    Ok(Linux {
        _capabilities: callbacks.capabilities,
    })
}

impl NativeServices for Linux {
    fn update_status(&mut self, _: Status) -> Result<(), NativeError> {
        Err(NativeError::Unsupported)
    }
}
