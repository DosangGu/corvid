use super::{
    BackendCallbacks, NotificationBackend, NotificationCapabilities, NotificationError,
    NotificationId, NotificationRequest,
};

struct StubBackend;

pub(super) fn start(callbacks: BackendCallbacks) -> Box<dyn NotificationBackend> {
    callbacks.set_capabilities(NotificationCapabilities::default());
    Box::new(StubBackend)
}

impl NotificationBackend for StubBackend {
    fn capabilities(&self) -> NotificationCapabilities {
        NotificationCapabilities::default()
    }

    fn send(&self, _: NotificationRequest) -> Result<(), NotificationError> {
        Err(NotificationError::Unsupported)
    }

    fn dismiss(&self, _: &NotificationId) -> Result<(), NotificationError> {
        Err(NotificationError::Unsupported)
    }

    fn dismiss_all(&self) -> Result<(), NotificationError> {
        Ok(())
    }
}
