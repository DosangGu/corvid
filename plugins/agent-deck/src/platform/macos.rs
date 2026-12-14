use super::Callbacks;
use anyhow::Result;
use corvid_agent_deck_ui::deck_core::native::{
    Availability, Capabilities, NativeError, NativeServices, Status,
};
use corvid_async::oneshot;
use std::ffi::CString;
use std::sync::Mutex;

static BRIDGE: Mutex<Option<Callbacks>> = Mutex::new(None);

unsafe extern "C" {
    fn corvid_native_start();
    fn corvid_native_stop();
    fn corvid_native_yield_activation(pid: u32, completion: *mut std::ffi::c_void);
    fn corvid_native_status(text: *const std::ffi::c_char, attention: bool);
}

pub(crate) async fn yield_activation(pid: u32) {
    if !BRIDGE.lock().is_ok_and(|bridge| bridge.is_some()) {
        return;
    }
    let (completion, done) = oneshot::channel::<()>();
    // The main-queue callback takes ownership, even if the request is cancelled.
    unsafe { corvid_native_yield_activation(pid, Box::into_raw(Box::new(completion)).cast()) };
    let _ = done.await;
}

#[unsafe(no_mangle)]
extern "C" fn corvid_native_activation_yielded(completion: *mut std::ffi::c_void) {
    let completion = unsafe { Box::from_raw(completion.cast::<oneshot::Sender<()>>()) };
    let _ = completion.send(());
}

#[unsafe(no_mangle)]
extern "C" fn corvid_native_ready(status_icon: bool) {
    let Ok(guard) = BRIDGE.lock() else {
        return;
    };
    let Some(callbacks) = guard.as_ref() else {
        return;
    };
    let state = if status_icon {
        Availability::Ready
    } else {
        Availability::Unavailable
    };
    callbacks
        .capabilities
        .send_replace(Capabilities { status_icon: state });
    if !status_icon {
        callbacks.issue(NativeError::Rejected(
            "Could not add the macOS menu bar icon".into(),
        ));
    }
}

#[unsafe(no_mangle)]
extern "C" fn corvid_native_event(kind: u32) {
    let Ok(guard) = BRIDGE.lock() else {
        return;
    };
    let Some(callbacks) = guard.as_ref() else {
        return;
    };
    match kind {
        1 => callbacks.signal.open(),
        4 => callbacks.signal.quit(),
        7 => callbacks.signal.toggle(),
        _ => {}
    }
}

pub(crate) struct Macos;

pub(crate) fn start(callbacks: Callbacks) -> Result<Macos> {
    callbacks.capabilities.send_replace(Capabilities {
        status_icon: Availability::Starting,
    });
    let mut bridge = BRIDGE
        .lock()
        .map_err(|_| anyhow::anyhow!("macOS native bridge unavailable"))?;
    anyhow::ensure!(bridge.is_none(), "macOS native bridge already running");
    *bridge = Some(callbacks);
    // GPUI starts its event loop after the background worker acknowledges
    // startup. Report native readiness from the queued AppKit setup.
    unsafe { corvid_native_start() };
    Ok(Macos)
}

impl NativeServices for Macos {
    fn update_status(&mut self, status: Status) -> Result<(), NativeError> {
        let text =
            CString::new(status.text).map_err(|error| NativeError::Rejected(error.to_string()))?;
        let bridge = BRIDGE.lock().map_err(|_| NativeError::Disconnected)?;
        let callbacks = bridge.as_ref().ok_or(NativeError::Disconnected)?;
        callbacks.capabilities.borrow().status_icon.check()?;
        unsafe { corvid_native_status(text.as_ptr(), status.attention) };
        Ok(())
    }
}

fn stop() {
    if let Ok(mut guard) = BRIDGE.lock() {
        *guard = None;
    }
    unsafe { corvid_native_stop() };
}

pub(crate) fn shutdown_on_main() {
    stop();
}

impl Drop for Macos {
    fn drop(&mut self) {
        stop();
    }
}
