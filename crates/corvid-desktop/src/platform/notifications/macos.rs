use std::ffi::{CStr, CString, c_char};
use std::sync::Mutex;

use super::{
    Availability, BackendCallbacks, NotificationBackend, NotificationCapabilities,
    NotificationError, NotificationId, NotificationRequest,
};

static CALLBACKS: Mutex<Option<BackendCallbacks>> = Mutex::new(None);

unsafe extern "C" {
    fn corvid_desktop_notification_start();
    fn corvid_desktop_notification_send(
        id: *const c_char,
        title: *const c_char,
        body: *const c_char,
        sound: bool,
    );
    fn corvid_desktop_notification_dismiss(id: *const c_char);
    fn corvid_desktop_notification_dismiss_all();
    fn corvid_desktop_notification_stop();
}

#[unsafe(no_mangle)]
extern "C" fn corvid_desktop_notification_ready(available: bool) {
    let Ok(guard) = CALLBACKS.lock() else {
        return;
    };
    let Some(callbacks) = guard.as_ref() else {
        return;
    };
    let state = if available {
        Availability::Ready
    } else {
        Availability::Unavailable
    };
    callbacks.set_capabilities(NotificationCapabilities {
        delivery: state,
        activation: state,
        dismissal: state,
        sound: state,
    });
}

#[unsafe(no_mangle)]
extern "C" fn corvid_desktop_notification_activated(id: *const c_char) {
    if id.is_null() {
        return;
    }
    let Ok(id) = unsafe { CStr::from_ptr(id) }.to_str() else {
        return;
    };
    let Ok(guard) = CALLBACKS.lock() else {
        return;
    };
    if let Some(callbacks) = guard.as_ref() {
        callbacks.activate(id);
    }
}

pub(super) struct MacosBackend {
    callbacks: BackendCallbacks,
}

pub(super) fn start(callbacks: BackendCallbacks) -> Box<dyn NotificationBackend> {
    callbacks.set_capabilities(NotificationCapabilities {
        delivery: Availability::Starting,
        activation: Availability::Starting,
        dismissal: Availability::Starting,
        sound: Availability::Starting,
    });
    {
        let mut guard = CALLBACKS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(callbacks.clone());
    }
    unsafe { corvid_desktop_notification_start() };
    Box::new(MacosBackend { callbacks })
}

impl NotificationBackend for MacosBackend {
    fn capabilities(&self) -> NotificationCapabilities {
        self.callbacks.current_capabilities()
    }

    fn send(&self, request: NotificationRequest) -> Result<(), NotificationError> {
        self.callbacks.current_capabilities().delivery.check()?;
        let id_c = CString::new(request.id.0.as_str())
            .map_err(|error| NotificationError::Rejected(error.to_string()))?;
        let title_c = CString::new(request.title.as_str())
            .map_err(|error| NotificationError::Rejected(error.to_string()))?;
        let body_c = CString::new(request.body.as_str())
            .map_err(|error| NotificationError::Rejected(error.to_string()))?;
        self.callbacks
            .register_target(request.id.clone(), request.target);
        unsafe {
            corvid_desktop_notification_send(
                id_c.as_ptr(),
                title_c.as_ptr(),
                body_c.as_ptr(),
                request.sound,
            );
        }
        Ok(())
    }

    fn dismiss(&self, id: &NotificationId) -> Result<(), NotificationError> {
        self.callbacks.current_capabilities().dismissal.check()?;
        let id_c = CString::new(id.0.as_str())
            .map_err(|error| NotificationError::Rejected(error.to_string()))?;
        unsafe { corvid_desktop_notification_dismiss(id_c.as_ptr()) };
        Ok(())
    }

    fn dismiss_all(&self) -> Result<(), NotificationError> {
        if !self.callbacks.current_capabilities().dismissal.ready() {
            return Ok(());
        }
        unsafe { corvid_desktop_notification_dismiss_all() };
        Ok(())
    }
}

impl Drop for MacosBackend {
    fn drop(&mut self) {
        if let Ok(mut guard) = CALLBACKS.lock() {
            *guard = None;
        }
        unsafe { corvid_desktop_notification_stop() };
    }
}
