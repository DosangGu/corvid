use std::collections::VecDeque;

use anyhow::{Context, Result, ensure};
use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::{
    NotificationSetting, ToastNotification, ToastNotificationManager, ToastNotifier,
};
use windows::Win32::System::WinRT::{RO_INIT_SINGLETHREADED, RoInitialize, RoUninitialize};
use windows::core::{HSTRING, IInspectable};

use crate::platform::Callbacks;
use corvid_agent_deck_ui::deck_core::native::Event;
use corvid_agent_deck_ui::deck_core::notifications::Notice;

/// Registered AUMID installed for Corvid Desktop (e.g. `{group}\Corvid Desktop.lnk`).
const DESKTOP_APP_ID: &str = "Corvid.Desktop";
const TOAST_GROUP: &str = "agent-deck";

pub struct Apartment;
impl Apartment {
    pub fn new() -> Result<Self> {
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

pub struct Sink {
    id: HSTRING,
    notifier: ToastNotifier,
    active: VecDeque<(ToastNotification, i64)>,
    callbacks: Callbacks,
}

impl Sink {
    pub fn new(callbacks: Callbacks) -> Result<Self> {
        let id = HSTRING::from(DESKTOP_APP_ID);
        let notifier = ToastNotificationManager::CreateToastNotifierWithId(&id)
            .context("creating Windows toast notifier")?;
        Ok(Self {
            id,
            notifier,
            active: VecDeque::new(),
            callbacks,
        })
    }

    pub fn show(&mut self, notice: Notice, sound: bool) -> Result<()> {
        match self.notifier.Setting() {
            Ok(setting) => ensure!(
                setting == NotificationSetting::Enabled,
                "Windows notification settings currently disable Agent Deck notifications"
            ),
            // An unpackaged sender can lack settings until its first delivery.
            // The OS still applies user/system notification policy in Show.
            Err(error) if error.code().0 as u32 == 0x8007_0490 => {}
            Err(error) => return Err(error).context("reading Windows notification settings"),
        }
        let audio = if sound {
            ""
        } else {
            "<audio silent=\"true\"/>"
        };
        let xml = format!(
            "<toast><visual><binding template=\"ToastGeneric\"><text>{}</text><text>{}</text></binding></visual>{audio}</toast>",
            escape(&notice.title),
            escape(&notice.body)
        );
        let document = XmlDocument::new()?;
        document.LoadXml(&HSTRING::from(xml))?;
        let toast = ToastNotification::CreateToastNotification(&document)?;
        toast.SetTag(&HSTRING::from(
            &notice.key.attention.simple().to_string()[..16],
        ))?;
        toast.SetGroup(&HSTRING::from(TOAST_GROUP))?;
        let token = toast.Activated(&activation_handler(self.callbacks.clone(), notice))?;
        if let Err(error) = self.notifier.Show(&toast) {
            let _ = toast.RemoveActivated(token);
            return Err(error).context("delivering Windows toast");
        }
        self.active.push_back((toast, token));
        while self.active.len() > 64 {
            if let Some((toast, token)) = self.active.pop_front() {
                let _ = self.notifier.Hide(&toast);
                let _ = toast.RemoveActivated(token);
            }
        }
        Ok(())
    }
}

fn activation_handler(
    callbacks: Callbacks,
    notice: Notice,
) -> TypedEventHandler<ToastNotification, IInspectable> {
    TypedEventHandler::new(move |_, _| {
        let _ = callbacks.event(Event::Activate(notice.clone()));
        Ok(())
    })
}

pub fn identify() -> Result<()> {
    unsafe {
        windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(
            DESKTOP_APP_ID,
        ))?;
    }
    Ok(())
}

impl Drop for Sink {
    fn drop(&mut self) {
        for (toast, token) in &self.active {
            let _ = toast.RemoveActivated(*token);
        }
        if let Ok(history) = ToastNotificationManager::History() {
            // Only remove Agent Deck's group so Corvid Desktop's notifications stay intact.
            let _ = history.RemoveGroupWithId(&HSTRING::from(TOAST_GROUP), &self.id);
        }
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod activation_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[compio::test]
    #[ignore = "creates a temporary tray icon and toast notification"]
    async fn native_notification_reaches_windows_history() -> Result<()> {
        use corvid_agent_deck_ui::deck_core::native::{NativeServices, Status};
        let _apartment = Apartment::new()?;
        identify()?;
        let (events, _received) = corvid_async::mpsc::channel(4);
        let callbacks = Callbacks {
            events,
            issues: corvid_async::watch::channel(None).0,
            capabilities: corvid_async::watch::channel(Default::default()).0,
            signal: crate::app::signal::UiSignal::default(),
        };
        let state = callbacks.capabilities.subscribe();
        let outcome: Result<()> = async {
            let mut adapter = super::super::start(callbacks)?;
            assert!(state.borrow().status_icon.ready());
            adapter.update_status(Status {
                text: "Corvid test".into(),
                attention: true,
            })?;
            let notice = Notice {
                summary: true,
                key: corvid_agent_deck_ui::deck_core::notifications::Key {
                    host: Uuid::new_v4(),
                    epoch: Uuid::new_v4(),
                    run: Uuid::new_v4(),
                    attention: Uuid::new_v4(),
                },
                title: "Corvid Agent Deck delivery check".into(),
                body: "Temporary test notification; automatically removed after verification."
                    .into(),
                created_ms: corvid_agent_deck_ui::deck_core::notifications::now_ms(),
                focus_error: None,
            };
            adapter.notify(notice, false).await?;
            let history = ToastNotificationManager::History()
                .context("opening Windows notification history")?;
            for _ in 0..30 {
                if history
                    .GetHistoryWithId(&HSTRING::from(DESKTOP_APP_ID))
                    .context("reading test notification history")?
                    .Size()?
                    > 0
                {
                    return Ok(());
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            anyhow::bail!("Windows did not retain the test notification in its history")
        }
        .await;
        assert!(!state.borrow().status_icon.ready());
        outcome
    }

    #[test]
    fn escapes_xml_characters() {
        assert_eq!(escape("<&\"'"), "&lt;&amp;&quot;&apos;");
    }
}
