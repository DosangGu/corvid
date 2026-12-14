use std::collections::HashMap;
use std::sync::mpsc::{self, SyncSender};
use std::thread::JoinHandle;

use sha2::{Digest, Sha256};
use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::{
    NotificationSetting, ToastNotification, ToastNotificationManager, ToastNotifier,
};
use windows::Win32::System::WinRT::{RO_INIT_SINGLETHREADED, RoInitialize, RoUninitialize};
use windows::core::{HSTRING, IInspectable};

use super::{
    Availability, BackendCallbacks, NotificationBackend, NotificationCapabilities,
    NotificationError, NotificationId, NotificationRequest,
};

const MAX_ACTIVE_TOASTS: usize = 64;
const TOAST_GROUPS: [&str; 4] = [
    "desktop-terminal",
    "desktop-attention",
    "desktop-plugin",
    "desktop-system",
];

enum Command {
    Send(NotificationRequest),
    Dismiss(NotificationId),
    DismissAll,
    Shutdown,
}

struct Apartment;

impl Apartment {
    fn new() -> windows::core::Result<Self> {
        unsafe {
            RoInitialize(RO_INIT_SINGLETHREADED)?;
        }
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe {
            RoUninitialize();
        }
    }
}

struct TrackedToast {
    toast: ToastNotification,
    token: i64,
    tag: String,
    group: &'static str,
}

struct Sink {
    app_id: HSTRING,
    notifier: ToastNotifier,
    active: HashMap<NotificationId, TrackedToast>,
    order: std::collections::VecDeque<NotificationId>,
    callbacks: BackendCallbacks,
}

impl Sink {
    fn new(callbacks: BackendCallbacks) -> windows::core::Result<Self> {
        let app_id = HSTRING::from(crate::platform::app_icon::APP_ID);
        let notifier = ToastNotificationManager::CreateToastNotifierWithId(&app_id)?;
        Ok(Self {
            app_id,
            notifier,
            active: HashMap::new(),
            order: std::collections::VecDeque::new(),
            callbacks,
        })
    }

    fn settings_ready(&self) -> bool {
        match self.notifier.Setting() {
            Ok(setting) => setting == NotificationSetting::Enabled,
            // Unpackaged launches can lack settings until first delivery.
            Err(error) if error.code().0 as u32 == 0x8007_0490 => true,
            Err(_) => false,
        }
    }

    fn show(&mut self, request: NotificationRequest) {
        if !self.settings_ready() {
            return;
        }
        let audio = if request.sound {
            ""
        } else {
            "<audio silent=\"true\"/>"
        };
        let xml = format!(
            "<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual>{audio}</toast>",
            escape_xml(&request.title),
            escape_xml(&request.body),
        );
        let Ok(document) = XmlDocument::new() else {
            return;
        };
        if document.LoadXml(&HSTRING::from(xml)).is_err() {
            return;
        }
        let Ok(toast) = ToastNotification::CreateToastNotification(&document) else {
            return;
        };
        let tag = toast_tag(&request.id);
        let group = request.group;
        if toast.SetTag(&HSTRING::from(tag.as_str())).is_err()
            || toast.SetGroup(&HSTRING::from(group)).is_err()
        {
            return;
        }
        let callbacks = self.callbacks.clone();
        let id_str = request.id.0.clone();
        let handler = TypedEventHandler::<ToastNotification, IInspectable>::new(move |_, _| {
            callbacks.activate(&id_str);
            Ok(())
        });
        let Ok(token) = toast.Activated(&handler) else {
            return;
        };
        if self.notifier.Show(&toast).is_err() {
            let _ = toast.RemoveActivated(token);
            return;
        }
        if let Some(prev) = self.active.remove(&request.id) {
            let _ = prev.toast.RemoveActivated(prev.token);
            self.order.retain(|id| id != &request.id);
        }
        self.active.insert(
            request.id.clone(),
            TrackedToast {
                toast,
                token,
                tag,
                group,
            },
        );
        self.order.push_back(request.id);
        while self.order.len() > MAX_ACTIVE_TOASTS {
            if let Some(oldest_id) = self.order.pop_front()
                && let Some(oldest) = self.active.remove(&oldest_id)
            {
                let _ = self.notifier.Hide(&oldest.toast);
                let _ = oldest.toast.RemoveActivated(oldest.token);
            }
        }
    }

    fn dismiss(&mut self, id: &NotificationId) {
        if let Some(entry) = self.active.remove(id) {
            self.order.retain(|existing| existing != id);
            let _ = self.notifier.Hide(&entry.toast);
            let _ = entry.toast.RemoveActivated(entry.token);
            if let Ok(history) = ToastNotificationManager::History() {
                let _ = history.RemoveGroupedTagWithId(
                    &HSTRING::from(entry.tag.as_str()),
                    &HSTRING::from(entry.group),
                    &self.app_id,
                );
            }
        } else if let Ok(history) = ToastNotificationManager::History() {
            let tag = toast_tag(id);
            for group in TOAST_GROUPS {
                let _ = history.RemoveGroupedTagWithId(
                    &HSTRING::from(tag.as_str()),
                    &HSTRING::from(group),
                    &self.app_id,
                );
            }
        }
    }

    fn dismiss_all(&mut self) {
        for (_, entry) in self.active.drain() {
            let _ = self.notifier.Hide(&entry.toast);
            let _ = entry.toast.RemoveActivated(entry.token);
        }
        self.order.clear();
        if let Ok(history) = ToastNotificationManager::History() {
            for group in TOAST_GROUPS {
                let _ = history.RemoveGroupWithId(&HSTRING::from(group), &self.app_id);
            }
        }
    }
}

pub(super) struct WindowsBackend {
    tx: SyncSender<Command>,
    callbacks: BackendCallbacks,
    worker: Option<JoinHandle<()>>,
}

pub(super) fn start(callbacks: BackendCallbacks) -> Box<dyn NotificationBackend> {
    callbacks.set_capabilities(NotificationCapabilities {
        delivery: Availability::Starting,
        activation: Availability::Starting,
        dismissal: Availability::Starting,
        sound: Availability::Starting,
    });
    let (tx, rx) = mpsc::sync_channel::<Command>(64);
    let worker_callbacks = callbacks.clone();
    let worker = std::thread::Builder::new()
        .name("corvid-desktop-notifications".into())
        .spawn(move || {
            let Ok(_apartment) = Apartment::new() else {
                worker_callbacks.set_capabilities(unavailable());
                return;
            };
            let Ok(mut sink) = Sink::new(worker_callbacks.clone()) else {
                worker_callbacks.set_capabilities(unavailable());
                return;
            };
            let state = if sink.settings_ready() {
                Availability::Ready
            } else {
                Availability::Unavailable
            };
            worker_callbacks.set_capabilities(NotificationCapabilities {
                delivery: state,
                activation: state,
                dismissal: state,
                sound: state,
            });
            while let Ok(command) = rx.recv() {
                match command {
                    Command::Send(request) => sink.show(request),
                    Command::Dismiss(id) => sink.dismiss(&id),
                    Command::DismissAll => sink.dismiss_all(),
                    Command::Shutdown => {
                        sink.dismiss_all();
                        break;
                    }
                }
            }
            worker_callbacks.set_capabilities(unavailable());
        })
        .ok();
    if worker.is_none() {
        callbacks.set_capabilities(unavailable());
    }
    Box::new(WindowsBackend {
        tx,
        callbacks,
        worker,
    })
}

impl NotificationBackend for WindowsBackend {
    fn capabilities(&self) -> NotificationCapabilities {
        self.callbacks.current_capabilities()
    }

    fn send(&self, request: NotificationRequest) -> Result<(), NotificationError> {
        self.callbacks.current_capabilities().delivery.check()?;
        self.callbacks
            .register_target(request.id.clone(), request.target.clone());
        self.tx
            .try_send(Command::Send(request))
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => NotificationError::QueueFull,
                mpsc::TrySendError::Disconnected(_) => NotificationError::Disconnected,
            })
    }

    fn dismiss(&self, id: &NotificationId) -> Result<(), NotificationError> {
        self.callbacks.current_capabilities().dismissal.check()?;
        self.tx
            .try_send(Command::Dismiss(id.clone()))
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => NotificationError::QueueFull,
                mpsc::TrySendError::Disconnected(_) => NotificationError::Disconnected,
            })
    }

    fn dismiss_all(&self) -> Result<(), NotificationError> {
        let _ = self.tx.try_send(Command::DismissAll);
        Ok(())
    }
}

impl Drop for WindowsBackend {
    fn drop(&mut self) {
        let _ = self.tx.try_send(Command::Shutdown);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn unavailable() -> NotificationCapabilities {
    NotificationCapabilities {
        delivery: Availability::Unavailable,
        activation: Availability::Unavailable,
        dismissal: Availability::Unavailable,
        sound: Availability::Unavailable,
    }
}

fn toast_tag(id: &NotificationId) -> String {
    let digest = Sha256::digest(id.0.as_bytes());
    hex::encode(&digest[..8])
}

fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}
