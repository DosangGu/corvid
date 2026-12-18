use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
#[cfg(unix)]
use corvid_protocol::unix::RuntimeDir as Directory;
#[cfg(windows)]
use corvid_protocol::windows::StateDirectory as Directory;
use corvid_protocol::wire::{
    AttentionReason, ProgramStatus, TerminalState, ViewSelection, layout_node_state::Body as Node,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::terminal::session::Inventory;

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
const MAX_BASELINES: usize = 32;
const MAX_SEEN_ATTENTION: usize = 4096;
const MAX_ACTIVE_ATTENTION: usize = 256;
const MAX_RECENT_OSC_TERMINALS: usize = 128;
const MAX_ATTENTION_AGE_MS: u64 = 5 * 60 * 1000;
const ATTENTION_BURST_LIMIT: usize = 3;
const OSC_COOLDOWN: Duration = Duration::from_millis(500);
const OSC_ATTENTION_DEDUP_WINDOW: Duration = Duration::from_secs(2);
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
    pub(crate) input: bool,
    pub(crate) responses: bool,
    pub(crate) failures: bool,
    pub(crate) sound: bool,
    pub(crate) paused_until_ms: u64,
}

impl Default for NotificationSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            terminal_osc: true,
            plugins: true,
            input: true,
            responses: true,
            failures: true,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct AttentionKey {
    host_id: Uuid,
    epoch: Uuid,
    attention_id: Uuid,
}

pub(crate) struct NotificationService {
    backend: Box<dyn NotificationBackend>,
    store: Option<NotificationPreferencesStore>,
    settings: NotificationSettings,
    baselines: VecDeque<(Uuid, Uuid)>,
    seen_attention: VecDeque<AttentionKey>,
    seen_set: HashSet<AttentionKey>,
    active_attention: HashMap<AttentionKey, NotificationId>,
    active_attention_order: VecDeque<AttentionKey>,
    recent_osc_terminals: HashMap<Uuid, Instant>,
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
            baselines: VecDeque::new(),
            seen_attention: VecDeque::new(),
            seen_set: HashSet::new(),
            active_attention: HashMap::new(),
            active_attention_order: VecDeque::new(),
            recent_osc_terminals: HashMap::new(),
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
        if let ActivationTarget::Terminal { terminal_id, .. } = &target {
            self.prune_recent_osc(*terminal_id, now);
            self.recent_osc_terminals.insert(*terminal_id, now);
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
        now_ms: u64,
    ) {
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

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn observe_inventory(
        &mut self,
        host_id: Uuid,
        epoch: Uuid,
        host_label: &str,
        inventory: &Inventory,
        active_terminal: Option<(Uuid, Uuid, Uuid)>,
        now_ms: u64,
        now_instant: Instant,
    ) {
        self.prune_recent_osc(Uuid::nil(), now_instant);

        let host_epoch = (host_id, epoch);
        if !self.baselines.contains(&host_epoch) {
            if self.baselines.len() >= MAX_BASELINES {
                self.baselines.pop_front();
            }
            self.baselines.push_back(host_epoch);
            for item in &inventory.attention {
                if let Ok(attention_id) = Uuid::parse_str(&item.attention_id) {
                    self.mark_seen(AttentionKey {
                        host_id,
                        epoch,
                        attention_id,
                    });
                }
            }
            return;
        }

        let live_unacked: HashSet<AttentionKey> = inventory
            .attention
            .iter()
            .filter(|item| item.acknowledged_unix_ms.is_none())
            .filter_map(|item| {
                Uuid::parse_str(&item.attention_id)
                    .ok()
                    .map(|attention_id| AttentionKey {
                        host_id,
                        epoch,
                        attention_id,
                    })
            })
            .collect();

        let to_dismiss: Vec<(AttentionKey, NotificationId)> = self
            .active_attention
            .iter()
            .filter(|(key, _)| key.host_id == host_id && key.epoch == epoch)
            .filter(|(key, _)| !live_unacked.contains(key))
            .map(|(key, nid)| (*key, nid.clone()))
            .collect();
        for (key, nid) in to_dismiss {
            self.active_attention.remove(&key);
            self.active_attention_order
                .retain(|existing| existing != &key);
            let _ = self.backend.dismiss(&nid);
        }

        let caps = self.backend.capabilities();
        let mut candidates = Vec::new();
        for item in &inventory.attention {
            if item.acknowledged_unix_ms.is_some() {
                continue;
            }
            let Ok(attention_id) = Uuid::parse_str(&item.attention_id) else {
                continue;
            };
            let Ok(terminal_id) = Uuid::parse_str(&item.terminal_id) else {
                continue;
            };
            let Ok(reason) = AttentionReason::try_from(item.reason) else {
                continue;
            };
            if reason == AttentionReason::Unspecified {
                continue;
            }
            let key = AttentionKey {
                host_id,
                epoch,
                attention_id,
            };
            if !self.mark_seen(key) {
                continue;
            }
            if active_terminal == Some((host_id, epoch, terminal_id)) {
                continue;
            }
            if !self.settings.enabled
                || self.settings.is_paused(now_ms)
                || !caps.delivery.ready()
                || item.created_unix_ms.abs_diff(now_ms) > MAX_ATTENTION_AGE_MS
            {
                continue;
            }
            let reason_enabled = match reason {
                AttentionReason::Input => self.settings.input,
                AttentionReason::Response => self.settings.responses,
                AttentionReason::Failure => self.settings.failures,
                AttentionReason::Unspecified => false,
            };
            if !reason_enabled {
                continue;
            }
            let terminal = inventory
                .terminals
                .iter()
                .find(|t| t.terminal_id == item.terminal_id);
            let uses_osc_7501 = terminal
                .and_then(|t| t.program_status.as_ref())
                .is_some_and(|status| status.osc_7501);
            if reason == AttentionReason::Response
                && !uses_osc_7501
                && self
                    .recent_osc_terminals
                    .get(&terminal_id)
                    .is_some_and(|sent| {
                        now_instant.saturating_duration_since(*sent) <= OSC_ATTENTION_DEDUP_WINDOW
                    })
            {
                continue;
            }
            let pane_title = terminal
                .and_then(|t| t.location.as_ref())
                .and_then(|loc| find_pane_title(inventory, loc));
            let Some((title, body)) =
                format_attention_copy(host_label, terminal, pane_title.as_deref(), reason)
            else {
                continue;
            };
            candidates.push((key, terminal_id, title, body));
        }

        if candidates.is_empty() {
            return;
        }
        let sound = self.settings.sound && caps.sound.ready();
        if candidates.len() > ATTENTION_BURST_LIMIT {
            let count = candidates.len();
            let host = sanitize(host_label, 48);
            let body = if host.is_empty() || host == "Local" {
                "Click to open notification settings.".to_owned()
            } else {
                format!("Activity on {host}. Click to open notification settings.")
            };
            let request = NotificationRequest {
                id: NotificationId(format!("attention-summary:{}", Uuid::new_v4().simple())),
                title: format!("{count} new agent notifications"),
                body,
                sound,
                group: "desktop-attention",
                target: ActivationTarget::OpenSettings,
            };
            let _ = self.backend.send(request);
            return;
        }

        for (key, terminal_id, title, body) in candidates {
            let id = NotificationId(format!("attention:{}", key.attention_id.simple()));
            let request = NotificationRequest {
                id: id.clone(),
                title,
                body,
                sound,
                group: "desktop-attention",
                target: ActivationTarget::Terminal {
                    host_id,
                    remote_epoch: epoch,
                    terminal_id,
                },
            };
            if self.backend.send(request).is_ok() {
                self.track_active_attention(key, id);
            }
        }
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

    fn mark_seen(&mut self, key: AttentionKey) -> bool {
        if !self.seen_set.insert(key) {
            return false;
        }
        if self.seen_attention.len() >= MAX_SEEN_ATTENTION
            && let Some(evicted) = self.seen_attention.pop_front()
        {
            self.seen_set.remove(&evicted);
        }
        self.seen_attention.push_back(key);
        true
    }

    fn track_active_attention(&mut self, key: AttentionKey, id: NotificationId) {
        if self.active_attention.insert(key, id).is_none() {
            self.active_attention_order.push_back(key);
        }
        while self.active_attention_order.len() > MAX_ACTIVE_ATTENTION {
            if let Some(evicted) = self.active_attention_order.pop_front() {
                self.active_attention.remove(&evicted);
            }
        }
    }

    fn prune_recent_osc(&mut self, keep_terminal: Uuid, now: Instant) {
        self.recent_osc_terminals.retain(|id, sent| {
            *id == keep_terminal || now.saturating_duration_since(*sent) <= Duration::from_secs(5)
        });
        while self.recent_osc_terminals.len() > MAX_RECENT_OSC_TERMINALS {
            let Some(oldest) = self
                .recent_osc_terminals
                .iter()
                .min_by_key(|(_, sent)| *sent)
                .map(|(id, _)| *id)
            else {
                break;
            };
            self.recent_osc_terminals.remove(&oldest);
        }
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

fn find_pane_title(inventory: &Inventory, location: &ViewSelection) -> Option<String> {
    let workspace = inventory
        .workspaces
        .iter()
        .find(|ws| ws.workspace_id == location.workspace_id)?;
    let tab = workspace
        .tabs
        .iter()
        .find(|tab| tab.tab_id == location.tab_id)?;
    let pane_title = tab.nodes.iter().find_map(|node| match &node.body {
        Some(Node::PaneId(pane_id)) if pane_id == &location.pane_id => {
            let cleaned = sanitize(&node.title, MAX_BODY_CHARS);
            (!cleaned.is_empty()).then_some(cleaned)
        }
        _ => None,
    });
    pane_title.or_else(|| {
        let tab_name = tab.manual_name.as_deref().unwrap_or(&tab.label);
        let cleaned = sanitize(tab_name, MAX_BODY_CHARS);
        (!cleaned.is_empty()).then_some(cleaned)
    })
}

fn format_app_label(status: Option<&ProgramStatus>, resume_program: Option<&str>) -> String {
    let raw = status
        .map(|s| s.app.as_str())
        .filter(|app| !app.trim().is_empty())
        .or_else(|| resume_program.filter(|program| !program.trim().is_empty()));
    let Some(raw) = raw else {
        return "Agent".to_owned();
    };
    let clean = sanitize(raw, 48);
    if clean.is_empty() {
        "Agent".to_owned()
    } else {
        clean
    }
}

fn format_attention_copy(
    host_label: &str,
    terminal: Option<&TerminalState>,
    pane_title: Option<&str>,
    reason: AttentionReason,
) -> Option<(String, String)> {
    let status = terminal.and_then(|t| t.program_status.as_ref());
    let resume_program = terminal
        .and_then(|t| t.program_resume.as_ref())
        .map(|r| r.program.as_str());
    let app = format_app_label(status, resume_program);
    let title = match reason {
        AttentionReason::Input => format!("Check the {app} terminal"),
        AttentionReason::Response => format!("{app} has a new response"),
        AttentionReason::Failure => format!("{app} reported an error"),
        AttentionReason::Unspecified => return None,
    };
    let detail = status
        .map(|s| sanitize(&s.message, MAX_BODY_CHARS))
        .filter(|s| !s.is_empty())
        .or_else(|| {
            status
                .map(|s| sanitize(&s.title, MAX_BODY_CHARS))
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            pane_title
                .map(|s| sanitize(s, MAX_BODY_CHARS))
                .filter(|s| !s.is_empty())
        });
    let host = sanitize(host_label, 48);
    let remote_host = (!host.is_empty() && host != "Local").then_some(host);
    let body = match (detail, remote_host) {
        (Some(detail), Some(host)) => format!("{detail} · {host}"),
        (Some(detail), None) => detail,
        (None, Some(host)) => host,
        (None, None) => "Needs attention in Corvid".to_owned(),
    };
    normalize_notification(&title, &body)
}

#[cfg(test)]
pub(crate) fn test_service() -> (NotificationService, Arc<Mutex<Vec<NotificationRequest>>>) {
    struct RecordingBackend {
        callbacks: BackendCallbacks,
        caps: NotificationCapabilities,
        sent: Arc<Mutex<Vec<NotificationRequest>>>,
    }
    impl NotificationBackend for RecordingBackend {
        fn capabilities(&self) -> NotificationCapabilities {
            self.caps
        }
        fn send(&self, request: NotificationRequest) -> Result<(), NotificationError> {
            self.callbacks
                .register_target(request.id.clone(), request.target.clone());
            self.sent.lock().unwrap().push(request);
            Ok(())
        }
        fn dismiss(&self, _id: &NotificationId) -> Result<(), NotificationError> {
            Ok(())
        }
        fn dismiss_all(&self) -> Result<(), NotificationError> {
            Ok(())
        }
    }
    let (tx, _rx) = async_channel::bounded(32);
    let callbacks = BackendCallbacks::new(tx);
    let caps = NotificationCapabilities {
        delivery: Availability::Ready,
        activation: Availability::Ready,
        dismissal: Availability::Ready,
        sound: Availability::Ready,
    };
    callbacks.set_capabilities(caps);
    let sent = Arc::new(Mutex::new(Vec::new()));
    let service = NotificationService::with_backend(
        Box::new(RecordingBackend {
            callbacks,
            caps,
            sent: Arc::clone(&sent),
        }),
        NotificationSettings::default(),
        None,
    );
    (service, sent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_protocol::wire::{
        AttentionState, LayoutNodeState, ProgramPhase, ProgramWaitKind, TabState, WorkspaceState,
    };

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

    fn make_inventory(
        host_id: Uuid,
        terminal_id: Uuid,
        attention: Vec<AttentionState>,
        osc_7501: bool,
    ) -> Inventory {
        let _ = host_id;
        let ws_id = Uuid::new_v4().to_string();
        let tab_id = Uuid::new_v4().to_string();
        let pane_id = Uuid::new_v4().to_string();
        Inventory {
            workspaces: vec![WorkspaceState {
                workspace_id: ws_id.clone(),
                label: "Work".into(),
                tabs: vec![TabState {
                    tab_id: tab_id.clone(),
                    label: "Main".into(),
                    manual_name: None,
                    nodes: vec![LayoutNodeState {
                        title: "Claude pane".into(),
                        resume_info: None,
                        saved_snapshot_unix_secs: None,
                        body: Some(Node::PaneId(pane_id.clone())),
                    }],
                }],
            }],
            terminals: vec![TerminalState {
                terminal_id: terminal_id.to_string(),
                location: Some(ViewSelection {
                    workspace_id: ws_id,
                    tab_id,
                    pane_id,
                }),
                program_status: osc_7501.then(|| ProgramStatus {
                    phase: ProgramPhase::Blocked as i32,
                    wait_kind: ProgramWaitKind::Permission as i32,
                    progress: None,
                    app: "Claude Code".into(),
                    title: String::new(),
                    message: "Approve file edit".into(),
                    osc_7501: true,
                    session_id: None,
                }),
                ..Default::default()
            }],
            clients: Vec::new(),
            attention,
            hub_snapshot: None,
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
            input: true,
            responses: false,
            failures: true,
            sound: true,
            paused_until_ms: 123_456,
        };
        store.save(&custom).unwrap();
        assert_eq!(store.load().unwrap(), custom);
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
    fn inventory_attention_baselines_deduplicates_batches_and_auto_dismisses() {
        let (backend, _rx) = MockBackend::new(ready_caps());
        let state = backend.state.clone();
        let callbacks = backend.callbacks.clone();
        let mut service = NotificationService::with_backend(
            Box::new(backend),
            NotificationSettings::default(),
            None,
        );

        let host_id = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let terminal_id = Uuid::new_v4();
        let now_instant = Instant::now();
        let now = 1_700_000_000_000u64;

        // First snapshot establishes baseline without firing OS notifications.
        let initial_att = AttentionState {
            terminal_id: terminal_id.to_string(),
            attention_id: Uuid::new_v4().to_string(),
            reason: AttentionReason::Input as i32,
            created_unix_ms: now,
            acknowledged_unix_ms: None,
        };
        let inv0 = make_inventory(host_id, terminal_id, vec![initial_att.clone()], true);
        service.observe_inventory(host_id, epoch, "Local", &inv0, None, now, now_instant);
        assert!(state.lock().unwrap().sent.is_empty());

        // New unacknowledged input alert fires a notification when pane is not active.
        let att_id = Uuid::new_v4();
        let att1 = AttentionState {
            terminal_id: terminal_id.to_string(),
            attention_id: att_id.to_string(),
            reason: AttentionReason::Input as i32,
            created_unix_ms: now,
            acknowledged_unix_ms: None,
        };
        let inv1 = make_inventory(
            host_id,
            terminal_id,
            vec![initial_att.clone(), att1.clone()],
            true,
        );
        service.observe_inventory(host_id, epoch, "Local", &inv1, None, now, now_instant);
        assert_eq!(state.lock().unwrap().sent.len(), 1);
        let sent = state.lock().unwrap().sent[0].clone();
        assert_eq!(sent.title, "Check the Claude Code terminal");
        assert_eq!(sent.body, "Approve file edit");
        assert_eq!(
            sent.target,
            ActivationTarget::Terminal {
                host_id,
                remote_epoch: epoch,
                terminal_id,
            }
        );

        // Activation callback resolves to the registered terminal target.
        callbacks.activate(&sent.id.0);

        // Acknowledging the alert auto-dismisses the OS notification.
        let mut acked_att1 = att1;
        acked_att1.acknowledged_unix_ms = Some(now + 100);
        let inv2 = make_inventory(host_id, terminal_id, vec![initial_att, acked_att1], true);
        service.observe_inventory(host_id, epoch, "Local", &inv2, None, now + 100, now_instant);
        assert_eq!(
            state.lock().unwrap().dismissed,
            vec![NotificationId(format!("attention:{}", att_id.simple()))]
        );

        // Recent OSC response suppresses duplicate non-OSC-7501 AttentionReason::Response.
        let osc_term = Uuid::new_v4();
        service.send_terminal_osc(
            &osc_term.to_string(),
            None,
            "Codex",
            "Finished",
            ActivationTarget::Terminal {
                host_id,
                remote_epoch: epoch,
                terminal_id: osc_term,
            },
            false,
            now + 200,
            now_instant,
        );
        let resp_att = AttentionState {
            terminal_id: osc_term.to_string(),
            attention_id: Uuid::new_v4().to_string(),
            reason: AttentionReason::Response as i32,
            created_unix_ms: now + 200,
            acknowledged_unix_ms: None,
        };
        let inv3 = make_inventory(host_id, osc_term, vec![resp_att], false);
        let count_before = state.lock().unwrap().sent.len();
        service.observe_inventory(
            host_id,
            epoch,
            "Local",
            &inv3,
            None,
            now + 300,
            now_instant + Duration::from_millis(200),
        );
        assert_eq!(state.lock().unwrap().sent.len(), count_before);

        // Burst (> 3) collapses into one summary notification targeting OpenSettings.
        let burst: Vec<_> = (0..4)
            .map(|_| AttentionState {
                terminal_id: terminal_id.to_string(),
                attention_id: Uuid::new_v4().to_string(),
                reason: AttentionReason::Failure as i32,
                created_unix_ms: now + 500,
                acknowledged_unix_ms: None,
            })
            .collect();
        let inv4 = make_inventory(host_id, terminal_id, burst, true);
        service.observe_inventory(
            host_id,
            epoch,
            "gpu-box",
            &inv4,
            None,
            now + 500,
            now_instant + Duration::from_secs(3),
        );
        let last = state.lock().unwrap().sent.last().unwrap().clone();
        assert_eq!(last.title, "4 new agent notifications");
        assert_eq!(last.target, ActivationTarget::OpenSettings);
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
    fn plugin_notifications_scope_ids_respect_toggle_and_dismiss() {
        let (backend, _rx) = MockBackend::new(ready_caps());
        let state = backend.state.clone();
        let mut service = NotificationService::with_backend(
            Box::new(backend),
            NotificationSettings::default(),
            None,
        );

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
            1000,
        );
        assert_eq!(state.lock().unwrap().sent.len(), 1);
    }
}
