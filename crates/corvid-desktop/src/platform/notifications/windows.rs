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

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::platform::notifications::ActivationTarget;

    #[test]
    fn escape_xml_escapes_all_five_xml_entities() {
        assert_eq!(escape_xml("plain"), "plain");
        assert_eq!(
            escape_xml(r#"<tag attr="a&b">'c'</tag>"#),
            "&lt;tag attr=&quot;a&amp;b&quot;&gt;&apos;c&apos;&lt;/tag&gt;"
        );
        assert_eq!(escape_xml("한글 & emoji 🐦"), "한글 &amp; emoji 🐦");
    }

    #[test]
    fn toast_tag_is_deterministic_16_char_lowercase_hex_and_distinct() {
        let a = NotificationId("terminal-1:attention-1".into());
        let b = NotificationId("terminal-1:attention-2".into());
        let long = NotificationId("x".repeat(256));

        let tag_a = toast_tag(&a);
        let tag_a2 = toast_tag(&a);
        let tag_b = toast_tag(&b);
        let tag_long = toast_tag(&long);

        assert_eq!(tag_a, tag_a2);
        assert_ne!(tag_a, tag_b);
        for tag in [&tag_a, &tag_b, &tag_long] {
            assert_eq!(tag.len(), 16);
            assert!(tag.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        }
    }

    #[test]
    fn toast_xml_loads_into_winrt_xml_document_and_sets_tag_and_group() {
        std::thread::spawn(|| -> windows::core::Result<()> {
            let _apartment = Apartment::new()?;
            for sound in [false, true] {
                let id = NotificationId(format!("winrt-xml-{sound}"));
                let tag = toast_tag(&id);
                let audio = if sound {
                    ""
                } else {
                    "<audio silent=\"true\"/>"
                };
                let xml = format!(
                    "<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual>{audio}</toast>",
                    escape_xml("Build & <Test> \"Done\""),
                    escape_xml("Agent 'corvid' finished > 1 step"),
                );
                let document = XmlDocument::new()?;
                document.LoadXml(&HSTRING::from(xml))?;
                let toast = ToastNotification::CreateToastNotification(&document)?;
                toast.SetTag(&HSTRING::from(tag.as_str()))?;
                toast.SetGroup(&HSTRING::from("desktop-attention"))?;
                assert_eq!(toast.Tag()?.to_string(), tag);
                assert_eq!(toast.Group()?.to_string(), "desktop-attention");
            }
            Ok(())
        })
        .join()
        .expect("WinRT XML test thread panicked")
        .expect("WinRT XML/ToastNotification check failed");
    }

    #[test]
    fn windows_backend_queue_full_disconnected_and_unavailable_errors() {
        let (event_tx, _event_rx) = async_channel::unbounded();
        let callbacks = BackendCallbacks::new(event_tx);
        let (tx, rx) = mpsc::sync_channel::<Command>(1);
        let backend = WindowsBackend {
            tx,
            callbacks: callbacks.clone(),
            worker: None,
        };
        let req = |name: &str| NotificationRequest {
            id: NotificationId(name.into()),
            title: "Title".into(),
            body: "Body".into(),
            sound: false,
            group: "desktop-attention",
            target: ActivationTarget::OpenSettings,
        };

        callbacks.set_capabilities(unavailable());
        assert_eq!(
            backend.send(req("unavail")),
            Err(NotificationError::Unavailable)
        );
        assert_eq!(
            backend.dismiss(&NotificationId("unavail".into())),
            Err(NotificationError::Unavailable)
        );

        callbacks.set_capabilities(NotificationCapabilities {
            delivery: Availability::Ready,
            activation: Availability::Ready,
            dismissal: Availability::Ready,
            sound: Availability::Ready,
        });
        assert_eq!(backend.send(req("first")), Ok(()));
        assert_eq!(
            backend.send(req("second")),
            Err(NotificationError::QueueFull)
        );
        assert_eq!(
            backend.dismiss(&NotificationId("first".into())),
            Err(NotificationError::QueueFull)
        );

        drop(rx);
        assert_eq!(
            backend.send(req("after-drop")),
            Err(NotificationError::Disconnected)
        );
        assert_eq!(
            backend.dismiss(&NotificationId("after-drop".into())),
            Err(NotificationError::Disconnected)
        );
        assert_eq!(backend.dismiss_all(), Ok(()));
    }

    #[test]
    fn windows_backend_starts_transitions_out_of_starting_and_shuts_down_cleanly() {
        let (event_tx, _event_rx) = async_channel::unbounded();
        let callbacks = BackendCallbacks::new(event_tx);
        let backend = start(callbacks.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        while backend.capabilities().delivery == Availability::Starting {
            assert!(
                Instant::now() < deadline,
                "Windows notification backend stayed in Starting"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(matches!(
            backend.capabilities().delivery,
            Availability::Ready | Availability::Unavailable
        ));
        assert_eq!(backend.dismiss_all(), Ok(()));
        drop(backend);
        assert_eq!(callbacks.current_capabilities(), unavailable());
    }
}
