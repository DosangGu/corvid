use std::collections::VecDeque;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
#[cfg(unix)]
use corvid_protocol::unix::RuntimeDir as Directory;
#[cfg(windows)]
use corvid_protocol::windows::StateDirectory as Directory;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
mod stub;
#[cfg(windows)]
mod windows;

const MAX_TITLE_CHARS: usize = 120;
const MAX_BODY_CHARS: usize = 240;
const MAX_TARGETS: usize = 128;
const OSC_COOLDOWN: Duration = Duration::from_millis(500);
const PREFS_FILE: &str = "notifications.json";
const PREFS_MAX_BYTES: u64 = 4096;
const LOCK_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(unix)]
const LOCK_RETRY_DELAY: Duration = Duration::from_millis(10);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Availability {
    #[default]
    Unsupported,
    Starting,
    Ready,
    Unavailable,
}

impl Availability {
    pub(crate) fn ready(self) -> bool {
        self == Self::Ready
    }

    pub(crate) fn check(self) -> Result<(), NotificationError> {
        match self {
            Self::Unsupported => Err(NotificationError::Unsupported),
            Self::Starting | Self::Unavailable => Err(NotificationError::Unavailable),
            Self::Ready => Ok(()),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct NotificationCapabilities {
    pub(crate) delivery: Availability,
    pub(crate) activation: Availability,
    pub(crate) dismissal: Availability,
    pub(crate) sound: Availability,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct NotificationId(pub(crate) String);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ActivationTarget {
    Terminal {
        host_id: Uuid,
        remote_epoch: Uuid,
        terminal_id: Uuid,
    },
    Window {
        window_id: Uuid,
    },
    PluginAction {
        plugin_id: String,
        action_id: String,
    },
    OpenSettings,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NotificationRequest {
    pub(crate) id: NotificationId,
    pub(crate) title: String,
    pub(crate) body: String,
    pub(crate) sound: bool,
    pub(crate) group: &'static str,
    pub(crate) target: ActivationTarget,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NotificationEvent {
    Activated(ActivationTarget),
    #[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
    Closed(NotificationId),
    CapabilitiesChanged(NotificationCapabilities),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NotificationError {
    Unsupported,
    Unavailable,
    #[cfg_attr(not(any(target_os = "linux", windows, test)), allow(dead_code))]
    QueueFull,
    #[cfg_attr(not(any(target_os = "linux", windows, test)), allow(dead_code))]
    Disconnected,
    #[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
    Rejected(String),
}

impl fmt::Display for NotificationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => {
                f.write_str("Native OS notifications are not supported on this platform.")
            }
            Self::Unavailable => f.write_str("Native OS notifications are currently unavailable."),
            Self::QueueFull => f.write_str("Notification queue is full."),
            Self::Disconnected => f.write_str("Notification backend disconnected."),
            Self::Rejected(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for NotificationError {}

pub(crate) trait NotificationBackend: Send + 'static {
    fn capabilities(&self) -> NotificationCapabilities;
    fn send(&self, request: NotificationRequest) -> Result<(), NotificationError>;
    fn dismiss(&self, id: &NotificationId) -> Result<(), NotificationError>;
    fn dismiss_all(&self) -> Result<(), NotificationError>;
}

#[derive(Clone)]
pub(crate) struct BackendCallbacks {
    events: async_channel::Sender<NotificationEvent>,
    capabilities: Arc<Mutex<NotificationCapabilities>>,
    targets: Arc<Mutex<VecDeque<(NotificationId, ActivationTarget)>>>,
}

impl BackendCallbacks {
    pub(crate) fn new(events: async_channel::Sender<NotificationEvent>) -> Self {
        Self {
            events,
            capabilities: Arc::new(Mutex::new(NotificationCapabilities::default())),
            targets: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    pub(crate) fn register_target(&self, id: NotificationId, target: ActivationTarget) {
        let mut guard = self
            .targets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.retain(|(existing, _)| existing != &id);
        if guard.len() >= MAX_TARGETS {
            guard.pop_front();
        }
        guard.push_back((id, target));
    }

    pub(crate) fn activate(&self, id: &str) {
        let target = {
            let guard = self
                .targets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .iter()
                .find(|(existing, _)| existing.0 == id)
                .map(|(_, target)| target.clone())
        };
        if let Some(target) = target {
            let _ = self.events.try_send(NotificationEvent::Activated(target));
        }
    }

    #[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
    pub(crate) fn closed(&self, id: &str) {
        {
            let mut guard = self
                .targets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.retain(|(existing, _)| existing.0 != id);
        }
        let _ = self
            .events
            .try_send(NotificationEvent::Closed(NotificationId(id.to_owned())));
    }

    pub(crate) fn set_capabilities(&self, caps: NotificationCapabilities) {
        {
            let mut guard = self
                .capabilities
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *guard == caps {
                return;
            }
            *guard = caps;
        }
        let _ = self
            .events
            .try_send(NotificationEvent::CapabilitiesChanged(caps));
    }

    pub(crate) fn current_capabilities(&self) -> NotificationCapabilities {
        *self
            .capabilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct NotificationSettings {
    pub(crate) enabled: bool,
    pub(crate) terminal_osc: bool,
    pub(crate) plugins: bool,
    pub(crate) sound: bool,
    pub(crate) paused_until_ms: u64,
}

impl Default for NotificationSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            terminal_osc: true,
            plugins: true,
            sound: false,
            paused_until_ms: 0,
        }
    }
}

impl NotificationSettings {
    pub(crate) fn is_paused(&self, now_ms: u64) -> bool {
        self.paused_until_ms > now_ms
    }
}

#[derive(Clone, Debug)]
pub(crate) struct NotificationPreferencesStore {
    path: PathBuf,
}

impl NotificationPreferencesStore {
    pub(crate) fn new(state: &Path) -> Self {
        Self {
            path: state.join("desktop-preferences"),
        }
    }

    pub(crate) fn load(&self) -> Result<NotificationSettings> {
        if self.path.try_exists()?
            && let Some(bytes) =
                Directory::open(&self.path)?.read_private_file(PREFS_FILE, PREFS_MAX_BYTES)?
        {
            return Ok(serde_json::from_slice(&bytes)?);
        }
        Ok(NotificationSettings::default())
    }

    pub(crate) fn save(&self, settings: &NotificationSettings) -> Result<()> {
        let directory = Directory::create_all(&self.path)?;
        let _lock = lock_preferences(&directory)?;
        directory.replace_private_file(PREFS_FILE, &serde_json::to_vec(settings)?)?;
        Ok(())
    }
}

#[cfg(windows)]
fn lock_preferences(directory: &Directory) -> Result<std::fs::File> {
    directory.lock_storage_with_timeout(LOCK_TIMEOUT)
}

#[cfg(unix)]
fn lock_preferences(directory: &Directory) -> Result<impl Drop + use<>> {
    let deadline = Instant::now() + LOCK_TIMEOUT;
    loop {
        match directory.lock_storage() {
            Ok(lock) => return Ok(lock),
            Err(error) if Instant::now() < deadline => {
                let _ = error;
                std::thread::sleep(LOCK_RETRY_DELAY);
            }
            Err(error) => return Err(error),
        }
    }
}

pub(crate) struct NotificationService {
    backend: Box<dyn NotificationBackend>,
    store: Option<NotificationPreferencesStore>,
    settings: NotificationSettings,
    last_unnamed_osc_sent: Option<Instant>,
}

impl NotificationService {
    pub(crate) fn start(state_dir: &Path) -> (Self, async_channel::Receiver<NotificationEvent>) {
        let (tx, rx) = async_channel::bounded(128);
        let callbacks = BackendCallbacks::new(tx);
        let backend = platform_backend(callbacks);
        let store = NotificationPreferencesStore::new(state_dir);
        let settings = store.load().unwrap_or_else(|error| {
            eprintln!("Could not load Desktop notification preferences: {error:#}");
            NotificationSettings::default()
        });
        (Self::with_backend(backend, settings, Some(store)), rx)
    }

    pub(crate) fn with_backend(
        backend: Box<dyn NotificationBackend>,
        settings: NotificationSettings,
        store: Option<NotificationPreferencesStore>,
    ) -> Self {
        Self {
            backend,
            store,
            settings,
            last_unnamed_osc_sent: None,
        }
    }

    pub(crate) fn capabilities(&self) -> NotificationCapabilities {
        self.backend.capabilities()
    }

    pub(crate) fn settings(&self) -> &NotificationSettings {
        &self.settings
    }

    pub(crate) fn update_settings(&mut self, settings: NotificationSettings) -> Result<()> {
        if let Some(store) = &self.store {
            store.save(&settings)?;
        }
        self.settings = settings;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn send_terminal_osc(
        &mut self,
        scope_id: &str,
        osc_id: Option<&str>,
        title: &str,
        body: &str,
        target: ActivationTarget,
        window_active: bool,
        now_ms: u64,
        now: Instant,
    ) {
        if window_active {
            return;
        }
        let caps = self.backend.capabilities();
        if !self.settings.enabled
            || !self.settings.terminal_osc
            || self.settings.is_paused(now_ms)
            || !caps.delivery.ready()
        {
            return;
        }
        let Some((title, body)) = normalize_notification(title, body) else {
            return;
        };
        let explicit_id = osc_id.filter(|id| !id.is_empty());
        if explicit_id.is_none()
            && self
                .last_unnamed_osc_sent
                .is_some_and(|last| now.saturating_duration_since(last) < OSC_COOLDOWN)
        {
            return;
        }
        let id = match explicit_id {
            Some(id) => NotificationId(format!("osc:{scope_id}:{id}")),
            None => NotificationId(format!("osc:{scope_id}:{}", Uuid::new_v4().simple())),
        };
        let sound = self.settings.sound && caps.sound.ready();
        let request = NotificationRequest {
            id,
            title,
            body,
            sound,
            group: "desktop-terminal",
            target,
        };
        if self.backend.send(request).is_ok() && explicit_id.is_none() {
            self.last_unnamed_osc_sent = Some(now);
        }
    }

    pub(crate) fn dismiss_terminal_osc(&mut self, scope_id: &str, osc_id: &str) {
        if osc_id.is_empty() {
            return;
        }
        let _ = self
            .backend
            .dismiss(&NotificationId(format!("osc:{scope_id}:{osc_id}")));
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn send_plugin_notification(
        &mut self,
        plugin_id: &str,
        notification_id: Option<&str>,
        title: &str,
        body: &str,
        request_sound: bool,
        target: ActivationTarget,
        active_terminal: Option<(Uuid, Uuid, Uuid)>,
        now_ms: u64,
    ) {
        if let ActivationTarget::Terminal {
            host_id,
            remote_epoch,
            terminal_id,
        } = &target
            && active_terminal == Some((*host_id, *remote_epoch, *terminal_id))
        {
            return;
        }
        let caps = self.backend.capabilities();
        if !self.settings.enabled
            || !self.settings.plugins
            || self.settings.is_paused(now_ms)
            || !caps.delivery.ready()
        {
            return;
        }
        let Some((title, body)) = normalize_notification(title, body) else {
            return;
        };
        let id = match notification_id.filter(|id| !id.is_empty()) {
            Some(id) => NotificationId(format!("plugin:{plugin_id}:{id}")),
            None => NotificationId(format!("plugin:{plugin_id}:{}", Uuid::new_v4().simple())),
        };
        let sound = request_sound && self.settings.sound && caps.sound.ready();
        let _ = self.backend.send(NotificationRequest {
            id,
            title,
            body,
            sound,
            group: "desktop-plugin",
            target,
        });
    }

    pub(crate) fn dismiss_plugin_notification(&mut self, plugin_id: &str, notification_id: &str) {
        if notification_id.is_empty() {
            return;
        }
        let _ = self.backend.dismiss(&NotificationId(format!(
            "plugin:{plugin_id}:{notification_id}"
        )));
    }

    pub(crate) fn send_test(&mut self) -> Result<(), NotificationError> {
        let caps = self.backend.capabilities();
        caps.delivery.check()?;
        let sound = self.settings.sound && caps.sound.ready();
        let body = if caps.activation.ready() {
            "Notifications are working. Click to open notification settings."
        } else {
            "Notifications are working."
        };
        self.backend.send(NotificationRequest {
            id: NotificationId("corvid-test-notification".to_owned()),
            title: "Corvid".to_owned(),
            body: body.to_owned(),
            sound,
            group: "desktop-system",
            target: ActivationTarget::OpenSettings,
        })
    }

    pub(crate) fn shutdown(&mut self) {
        let _ = self.backend.dismiss_all();
    }
}

fn platform_backend(callbacks: BackendCallbacks) -> Box<dyn NotificationBackend> {
    #[cfg(target_os = "macos")]
    {
        macos::start(callbacks)
    }
    #[cfg(windows)]
    {
        windows::start(callbacks)
    }
    #[cfg(target_os = "linux")]
    {
        linux::start(callbacks)
    }
    #[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
    {
        stub::start(callbacks)
    }
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn normalize_notification(title: &str, body: &str) -> Option<(String, String)> {
    let clean_title = sanitize(title, MAX_TITLE_CHARS);
    let clean_body = sanitize(body, MAX_BODY_CHARS);
    if clean_title.is_empty() && clean_body.is_empty() {
        return None;
    }
    if clean_title.is_empty() {
        Some(("Corvid".to_owned(), clean_body))
    } else {
        Some((clean_title, clean_body))
    }
}

fn sanitize(text: &str, max_chars: usize) -> String {
    text.chars()
        .map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch })
        .filter(|ch| !corvid_core::layout::is_unsafe_display_char(*ch))
        .collect::<String>()
        .trim()
        .chars()
        .take(max_chars)
        .collect()
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn escape_pango_markup(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MockState {
        caps: NotificationCapabilities,
        sent: Vec<NotificationRequest>,
        dismissed: Vec<NotificationId>,
        dismiss_all_count: usize,
    }

    #[derive(Clone)]
    struct MockBackend {
        state: Arc<Mutex<MockState>>,
        callbacks: BackendCallbacks,
    }

    impl MockBackend {
        fn new(
            caps: NotificationCapabilities,
        ) -> (Self, async_channel::Receiver<NotificationEvent>) {
            let (tx, rx) = async_channel::bounded(32);
            let callbacks = BackendCallbacks::new(tx);
            callbacks.set_capabilities(caps);
            let state = Arc::new(Mutex::new(MockState {
                caps,
                ..Default::default()
            }));
            (Self { state, callbacks }, rx)
        }
    }

    impl NotificationBackend for MockBackend {
        fn capabilities(&self) -> NotificationCapabilities {
            self.state.lock().unwrap().caps
        }

        fn send(&self, request: NotificationRequest) -> Result<(), NotificationError> {
            self.state.lock().unwrap().caps.delivery.check()?;
            self.callbacks
                .register_target(request.id.clone(), request.target.clone());
            self.state.lock().unwrap().sent.push(request);
            Ok(())
        }

        fn dismiss(&self, id: &NotificationId) -> Result<(), NotificationError> {
            self.state.lock().unwrap().caps.dismissal.check()?;
            self.state.lock().unwrap().dismissed.push(id.clone());
            Ok(())
        }

        fn dismiss_all(&self) -> Result<(), NotificationError> {
            self.state.lock().unwrap().dismiss_all_count += 1;
            Ok(())
        }
    }

    fn ready_caps() -> NotificationCapabilities {
        NotificationCapabilities {
            delivery: Availability::Ready,
            activation: Availability::Ready,
            dismissal: Availability::Ready,
            sound: Availability::Ready,
        }
    }

    #[test]
    fn normalizes_title_body_and_falls_back_to_corvid() {
        assert_eq!(normalize_notification("  ", "\n\t"), None);
        assert_eq!(
            normalize_notification("", "  Build\npassed\x07 "),
            Some(("Corvid".into(), "Build passed".into()))
        );
        assert_eq!(
            normalize_notification("Tests", "All ok"),
            Some(("Tests".into(), "All ok".into()))
        );
        assert_eq!(
            escape_pango_markup("<b>&\"hi\"</b>"),
            "&lt;b&gt;&amp;\"hi\"&lt;/b&gt;"
        );
        assert_eq!(
            normalize_notification("T\u{202e}itle", "Body\x1b[31m!"),
            Some(("Title".into(), "Body[31m!".into()))
        );
        let long = "a".repeat(300);
        let (title, body) = normalize_notification(&long, &long).unwrap();
        assert_eq!(title.chars().count(), MAX_TITLE_CHARS);
        assert_eq!(body.chars().count(), MAX_BODY_CHARS);
    }

    #[test]
    fn preferences_store_round_trips_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let store = NotificationPreferencesStore::new(&root);
        assert_eq!(store.load().unwrap(), NotificationSettings::default());
        let custom = NotificationSettings {
            enabled: true,
            terminal_osc: false,
            plugins: false,
            sound: true,
            paused_until_ms: 123_456,
        };
        store.save(&custom).unwrap();
        assert_eq!(store.load().unwrap(), custom);

        // Legacy settings JSON with removed attention toggles deserializes cleanly.
        let legacy: NotificationSettings = serde_json::from_str(
            r#"{"enabled":true,"terminal_osc":true,"plugins":true,"input":true,"responses":false,"failures":true,"sound":true,"paused_until_ms":42}"#,
        )
        .unwrap();
        assert!(legacy.enabled);
        assert!(legacy.sound);
        assert_eq!(legacy.paused_until_ms, 42);
    }

    #[test]
    fn terminal_osc_respects_window_focus_settings_and_dismissal() {
        let (backend, _rx) = MockBackend::new(ready_caps());
        let state = backend.state.clone();
        let mut service = NotificationService::with_backend(
            Box::new(backend),
            NotificationSettings::default(),
            None,
        );

        let now_instant = Instant::now();
        let target = ActivationTarget::Window {
            window_id: Uuid::new_v4(),
        };
        service.send_terminal_osc(
            "pane-1",
            Some("n1"),
            "Build",
            "Done",
            target.clone(),
            true,
            1000,
            now_instant,
        );
        assert!(state.lock().unwrap().sent.is_empty());

        service.send_terminal_osc(
            "pane-1",
            Some("n1"),
            "Build",
            "Done",
            target,
            false,
            1000,
            now_instant,
        );
        assert_eq!(state.lock().unwrap().sent.len(), 1);
        assert_eq!(state.lock().unwrap().sent[0].id.0, "osc:pane-1:n1");

        service.dismiss_terminal_osc("pane-1", "n1");
        assert_eq!(
            state.lock().unwrap().dismissed,
            vec![NotificationId("osc:pane-1:n1".into())]
        );
    }

    #[test]
    fn callbacks_activate_and_close_emit_events() {
        let (backend, rx) = MockBackend::new(ready_caps());
        let initial = rx.try_recv().unwrap();
        assert_eq!(
            initial,
            NotificationEvent::CapabilitiesChanged(ready_caps())
        );
        let target = ActivationTarget::OpenSettings;
        let id = NotificationId("test-id".into());
        backend
            .callbacks
            .register_target(id.clone(), target.clone());
        backend.callbacks.activate(&id.0);
        let event = rx.try_recv().unwrap();
        assert_eq!(event, NotificationEvent::Activated(target));

        backend.callbacks.closed(&id.0);
        let closed = rx.try_recv().unwrap();
        assert_eq!(closed, NotificationEvent::Closed(id.clone()));
        backend.callbacks.activate(&id.0);
        assert!(rx.try_recv().is_err());

        assert!(!NotificationError::QueueFull.to_string().is_empty());
        assert!(!NotificationError::Disconnected.to_string().is_empty());
        assert_eq!(NotificationError::Rejected("bad".into()).to_string(), "bad");
    }

    #[test]
    fn plugin_notifications_scope_ids_respect_toggle_active_terminal_and_dismiss() {
        let (backend, _rx) = MockBackend::new(ready_caps());
        let state = backend.state.clone();
        let mut service = NotificationService::with_backend(
            Box::new(backend),
            NotificationSettings::default(),
            None,
        );

        let host_id = Uuid::new_v4();
        let remote_epoch = Uuid::new_v4();
        let terminal_id = Uuid::new_v4();

        // Suppressed when targeting the currently active terminal pane.
        service.send_plugin_notification(
            "corvid.ai-agents",
            Some("att-active"),
            "Check terminal",
            "Active pane",
            true,
            ActivationTarget::Terminal {
                host_id,
                remote_epoch,
                terminal_id,
            },
            Some((host_id, remote_epoch, terminal_id)),
            1000,
        );
        assert!(state.lock().unwrap().sent.is_empty());

        // Delivered when another terminal (or no terminal) is active.
        service.send_plugin_notification(
            "community.builds",
            Some("job-42"),
            "Build finished",
            "All targets green",
            true,
            ActivationTarget::PluginAction {
                plugin_id: "community.builds".into(),
                action_id: "open-log".into(),
            },
            Some((host_id, remote_epoch, terminal_id)),
            1000,
        );
        {
            let sent = &state.lock().unwrap().sent;
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].id.0, "plugin:community.builds:job-42");
            assert_eq!(sent[0].group, "desktop-plugin");
            assert!(!sent[0].sound);
        }

        service.dismiss_plugin_notification("community.builds", "job-42");
        assert_eq!(
            state.lock().unwrap().dismissed,
            vec![NotificationId("plugin:community.builds:job-42".into())]
        );

        let disabled = NotificationSettings {
            plugins: false,
            ..Default::default()
        };
        service.update_settings(disabled).unwrap();
        service.send_plugin_notification(
            "community.builds",
            Some("job-43"),
            "Build finished",
            "Suppressed",
            false,
            ActivationTarget::OpenSettings,
            None,
            1000,
        );
        assert_eq!(state.lock().unwrap().sent.len(), 1);
    }
}
