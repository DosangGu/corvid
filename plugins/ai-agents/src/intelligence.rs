use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

use corvid_plugin_sdk::{
    HostConnection, HostInfo, HubEvent, ProgramPhase, ProgramResumeSummary, ProgramWaitKind,
    TerminalInfo, TerminalNotificationActionSummary,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::providers::{ProviderCatalog, ProviderId, ResolvedResumeSpec};
use crate::sessions::{SavedSessionRecord, SavedSessionStore, sanitize_bounded_display};

pub const TOPIC_AGENTS_UPDATED: &str = "agents.updated";

const MAX_CLAIM_ENTRIES: usize = 4096;
const MAX_ATTENTION_PER_TERMINAL: usize = 256;
const RETAINED_ENDED_AGENTS: usize = 64;
const MINUTE_MS: u64 = 60_000;
const REQUEST_PEAK_MS: u64 = 30 * MINUTE_MS;
pub const WORKING_PRIORITY_SCORE: f64 = 1.0;
pub const READY_PRIORITY_SCORE: f64 = 2.0;

/// Normalizes and validates an application identifier (`[a-z0-9_-]`, 1..=64 ASCII bytes).
pub fn normalize_app_id(raw: &str) -> Option<String> {
    let normalized = raw.trim().to_ascii_lowercase();
    (!normalized.is_empty()
        && normalized.len() <= 64
        && normalized
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_'))
    .then_some(normalized)
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AttentionKey {
    pub host_id: Uuid,
    pub epoch: Uuid,
    pub terminal_id: Uuid,
    pub attention_id: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionReason {
    #[default]
    Unspecified,
    Input,
    Response,
    Failure,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AcknowledgeAttentionRequest {
    pub key: AttentionKey,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingNotification {
    pub id: String,
    pub host_id: Uuid,
    pub epoch: Uuid,
    pub terminal_id: Uuid,
    pub pane_id: Uuid,
    pub title: String,
    pub body: String,
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentBadge {
    Ended,
    NeedsInput,
    Working,
    #[default]
    Ready,
    ResponseObserved,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AgentKey {
    pub host_id: Uuid,
    pub epoch: Uuid,
    pub terminal_id: Uuid,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct NotificationKey {
    pub host_id: Uuid,
    pub epoch: Uuid,
    pub terminal_id: Uuid,
    pub attention_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedProviderMetadata {
    pub provider_id: String,
    pub display_name: String,
    pub known: bool,
    pub icon_hint: Option<String>,
    pub accent_color: Option<String>,
    pub resumable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NormalizedAvailability {
    Available,
    Historical,
    Offline,
    CheckNeeded,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NormalizedAgent {
    pub key: AgentKey,
    pub terminal_id: Uuid,
    pub workspace_id: Uuid,
    pub tab_id: Uuid,
    pub pane_id: Uuid,
    pub provider_id: String,
    pub provider_display_name: String,
    pub icon_hint: Option<String>,
    pub accent_color: Option<String>,
    pub availability: NormalizedAvailability,
    pub badge: AgentBadge,
    pub pending_requests: u32,
    pub unverified_requests: u32,
    pub unseen_attention: u32,
    pub latest_unseen_attention_id: Option<String>,
    pub terminal_available: bool,
    pub session_title: Option<String>,
    pub last_observed_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_since_unix_ms: Option<u64>,
    pub response_observed_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program_resume: Option<ProgramResumeSummary>,
    pub pinned: bool,
    pub priority_score: f64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumableSessionEntry {
    pub host_id: Uuid,
    pub epoch: Uuid,
    pub workspace_id: Uuid,
    pub tab_id: Uuid,
    pub pane_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_title: Option<String>,
    pub is_live: bool,
    pub resume: ProgramResumeSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ResolvedPaneResume {
    Osc7577 {
        host_id: Uuid,
        workspace_id: Uuid,
        tab_id: Uuid,
        pane_id: Uuid,
        resume: ProgramResumeSummary,
    },
    SavedSession {
        host_id: Uuid,
        workspace_id: Uuid,
        tab_id: Uuid,
        pane_id: Uuid,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        spec: ResolvedResumeSpec,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedAttention {
    pub key: AttentionKey,
    pub reason: AttentionReason,
    pub created_unix_ms: u64,
    pub provider_id: String,
    pub provider_display_name: String,
    pub session_title: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentSnapshot {
    pub hosts: Vec<HostInfo>,
    pub agents: Vec<NormalizedAgent>,
    pub attention: Vec<NormalizedAttention>,
    pub generated_unix_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ResolveProviderRequest {
    #[serde(default)]
    pub provider_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PinAgentRequest {
    pub key: AgentKey,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ClaimNotificationsRequest {
    pub keys: Vec<NotificationKey>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimNotificationsResponse {
    pub claimed: Vec<NotificationKey>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScoreRunInput {
    pub online: bool,
    pub available: bool,
    #[serde(default)]
    pub badge: AgentBadge,
    pub pending_requests: u32,
    #[serde(default)]
    pub pending_since_unix_ms: Option<u64>,
    #[serde(default)]
    pub new_result_unix_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ScoreRunsRequest {
    pub runs: Vec<ScoreRunInput>,
    #[serde(default)]
    pub now_unix_ms: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ScoreRunsResponse {
    pub scores: Vec<f64>,
}

/// Computes canonical attention-weighted priority score for an agent run.
pub fn score_run_priority(input: &ScoreRunInput, now_unix_ms: u64) -> f64 {
    if !input.online || !input.available || input.badge == AgentBadge::Ended {
        return 0.0;
    }
    if input.pending_requests > 0 {
        let Some(since) = input.pending_since_unix_ms else {
            return 60.0;
        };
        let age = now_unix_ms.saturating_sub(since);
        let score = if age <= REQUEST_PEAK_MS {
            60.0 + age as f64 / MINUTE_MS as f64
        } else {
            decay(90.0, age - REQUEST_PEAK_MS, 90)
        };
        return score.max(READY_PRIORITY_SCORE);
    }
    match input.badge {
        AgentBadge::ResponseObserved | AgentBadge::Error => input
            .new_result_unix_ms
            .map_or(READY_PRIORITY_SCORE, |since| {
                decay(50.0, now_unix_ms.saturating_sub(since), 30).max(READY_PRIORITY_SCORE)
            }),
        AgentBadge::Ready | AgentBadge::NeedsInput => READY_PRIORITY_SCORE,
        AgentBadge::Working => WORKING_PRIORITY_SCORE,
        AgentBadge::Ended => 0.0,
    }
}

fn decay(initial: f64, age: u64, half_life_minutes: u64) -> f64 {
    initial * 0.5_f64.powf(age as f64 / (half_life_minutes * MINUTE_MS) as f64)
}

/// Resolves canonical display metadata for a provider ID.
pub fn resolve_provider_metadata(
    catalog: &ProviderCatalog,
    provider_id: Option<&str>,
) -> ResolvedProviderMetadata {
    let raw_id = provider_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| "terminal".to_owned());

    if let Some(resolved_id) = catalog.resolve_osc_app(&raw_id)
        && let Some(entry) = catalog.all().iter().find(|entry| entry.id == resolved_id)
    {
        return ResolvedProviderMetadata {
            provider_id: entry.id.as_str().to_owned(),
            display_name: entry.display_name.clone(),
            known: true,
            icon_hint: entry.icon_hint.clone(),
            accent_color: entry.accent_color.clone(),
            resumable: !entry.command_names.is_empty() && !entry.resume_args.is_empty(),
        };
    }

    if !raw_id.is_empty() && raw_id != "terminal" {
        return ResolvedProviderMetadata {
            provider_id: raw_id.clone(),
            display_name: raw_id,
            known: false,
            icon_hint: None,
            accent_color: None,
            resumable: false,
        };
    }

    ResolvedProviderMetadata {
        provider_id: "terminal".to_owned(),
        display_name: "Agent".to_owned(),
        known: false,
        icon_hint: None,
        accent_color: None,
        resumable: false,
    }
}

/// Bounded FIFO deduplication store for OS notification claims across consumers.
#[derive(Default)]
pub struct NotificationClaimStore {
    order: VecDeque<NotificationKey>,
    seen: BTreeSet<NotificationKey>,
}

impl NotificationClaimStore {
    pub fn claim(&mut self, keys: Vec<NotificationKey>) -> Vec<NotificationKey> {
        let mut claimed = Vec::new();
        for key in keys {
            if !self.seen.insert(key.clone()) {
                continue;
            }
            if self.order.len() >= MAX_CLAIM_ENTRIES
                && let Some(evicted) = self.order.pop_front()
            {
                self.seen.remove(&evicted);
            }
            self.order.push_back(key.clone());
            claimed.push(key);
        }
        claimed
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SynthesizedAttention {
    id: String,
    reason: AttentionReason,
    created_unix_ms: u64,
    acknowledged: bool,
    from_program_status: bool,
}

#[derive(Clone, Debug)]
struct TerminalAttentionState {
    pane_id: Uuid,
    app_id: Option<String>,
    session_title: Option<String>,
    last_phase: Option<ProgramPhase>,
    last_wait_kind: ProgramWaitKind,
    uses_osc_7501: bool,
    last_notification_seq: u64,
    last_notification_unix_ms: Option<u64>,
    transient_attention_id: Option<String>,
    active_notification_id: Option<String>,
    program_observed_unix_ms: Option<u64>,
    response_observed_unix_ms: Option<u64>,
    response_pending: bool,
    attention: BTreeMap<String, SynthesizedAttention>,
}

impl Default for TerminalAttentionState {
    fn default() -> Self {
        Self {
            pane_id: Uuid::nil(),
            app_id: None,
            session_title: None,
            last_phase: None,
            last_wait_kind: ProgramWaitKind::Unspecified,
            uses_osc_7501: false,
            last_notification_seq: 0,
            last_notification_unix_ms: None,
            transient_attention_id: None,
            active_notification_id: None,
            program_observed_unix_ms: None,
            response_observed_unix_ms: None,
            response_pending: false,
            attention: BTreeMap::new(),
        }
    }
}

impl TerminalAttentionState {
    fn push_attention(
        &mut self,
        reason: AttentionReason,
        observed_unix_ms: u64,
        from_program_status: bool,
    ) -> String {
        if self.attention.len() >= MAX_ATTENTION_PER_TERMINAL
            && let Some(oldest) = self
                .attention
                .iter()
                .min_by_key(|(id, item)| (item.created_unix_ms, *id))
                .map(|(id, _)| id.clone())
        {
            self.attention.remove(&oldest);
        }
        let id = Uuid::new_v4().to_string();
        self.attention.insert(
            id.clone(),
            SynthesizedAttention {
                id: id.clone(),
                reason,
                created_unix_ms: observed_unix_ms,
                acknowledged: false,
                from_program_status,
            },
        );
        id
    }

    fn acknowledge(&mut self, attention_id: &str) -> Option<bool> {
        let item = self.attention.get_mut(attention_id)?;
        if item.acknowledged {
            return None;
        }
        item.acknowledged = true;
        if self.transient_attention_id.as_deref() == Some(attention_id) {
            self.transient_attention_id = None;
            self.active_notification_id = None;
        }
        Some(item.from_program_status)
    }
}

#[derive(Clone, Debug)]
struct QueuedAttentionNotification {
    id: String,
    host_id: Uuid,
    epoch: Uuid,
    terminal_id: Uuid,
    pane_id: Uuid,
    reason: AttentionReason,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct EndedAgentRecord {
    key: AgentKey,
    workspace_id: Uuid,
    tab_id: Uuid,
    pane_id: Uuid,
    provider_id: String,
    session_title: Option<String>,
    program_resume: Option<ProgramResumeSummary>,
    last_observed_unix_ms: Option<u64>,
    response_observed_unix_ms: Option<u64>,
}

#[derive(Default)]
pub struct AgentStateEngine {
    hosts: BTreeMap<Uuid, HostInfo>,
    attention_states: BTreeMap<(Uuid, Uuid, Uuid), TerminalAttentionState>,
    terminals: BTreeMap<(Uuid, Uuid, Uuid), TerminalInfo>,
    live_providers: BTreeMap<(Uuid, Uuid, Uuid), String>,
    ended_agents: BTreeMap<(Uuid, Uuid, Uuid), EndedAgentRecord>,
    ended_order: VecDeque<(Uuid, Uuid, Uuid)>,
    pinned: Vec<AgentKey>,
    claims: NotificationClaimStore,
    saved_sessions: SavedSessionStore,
    pending_notifications: Vec<QueuedAttentionNotification>,
    pending_dismissals: Vec<String>,
}

const MAX_PINNED_AGENTS: usize = 256;
const MAX_SESSION_TITLE_BYTES: usize = 256;
const AGENT_SNAPSHOT_BUDGET_BYTES: usize = 60 * 1024;
const TERMINAL_PROVIDER: &str = "terminal";

fn live_terminal_title(term: &TerminalInfo) -> Option<String> {
    let status_title = term
        .program_status
        .as_ref()
        .map(|status| status.title.as_str())
        .filter(|title| !title.is_empty());
    let pane_title = term.pane_title.as_deref().filter(|title| !title.is_empty());
    status_title.or(pane_title).map(str::to_owned)
}

struct NormalizedAgentInput<'a> {
    catalog: &'a ProviderCatalog,
    now_unix_ms: u64,
    key: AgentKey,
    location: (Uuid, Uuid, Uuid),
    raw_provider_id: &'a str,
    badge: AgentBadge,
    pending_requests: u32,
    terminal_available: bool,
    session_title: Option<String>,
    last_observed_unix_ms: Option<u64>,
    response_observed_unix_ms: Option<u64>,
    program_resume: Option<ProgramResumeSummary>,
}

impl AgentStateEngine {
    pub fn load_saved_sessions(&mut self, bytes: &[u8]) -> bool {
        self.saved_sessions.load_json_bytes(bytes)
    }

    pub fn take_saved_sessions_if_dirty(&mut self) -> Option<Vec<u8>> {
        self.saved_sessions.take_dirty_json_bytes()
    }

    pub fn saved_sessions(&self, host_id: Option<Uuid>) -> Vec<SavedSessionRecord> {
        self.saved_sessions.all(host_id)
    }

    pub fn forget_saved_session(&mut self, host_id: Uuid, pane_id: Uuid) -> bool {
        self.saved_sessions.forget(host_id, pane_id)
    }

    #[cfg(test)]
    pub fn apply_hub_events(&mut self, events: &[HubEvent]) -> bool {
        let catalog = ProviderCatalog::builtin();
        self.apply_hub_events_with_catalog(events, &catalog, now_unix_ms())
    }

    pub fn clear_pending_notifications(&mut self) {
        self.pending_notifications.clear();
        self.pending_dismissals.clear();
    }

    pub fn take_notification_deltas(
        &mut self,
        catalog: &ProviderCatalog,
    ) -> (Vec<PendingNotification>, Vec<String>) {
        let dismissals = std::mem::take(&mut self.pending_dismissals);
        let dismissed_set: BTreeSet<&str> = dismissals.iter().map(String::as_str).collect();
        let queued = std::mem::take(&mut self.pending_notifications);
        let mut notifications = Vec::with_capacity(queued.len());
        for item in queued {
            if dismissed_set.contains(item.id.as_str()) {
                continue;
            }
            let term = self
                .terminals
                .get(&(item.host_id, item.epoch, item.pane_id));
            let state = self
                .attention_states
                .get(&(item.host_id, item.epoch, item.terminal_id));
            let raw_app = state
                .and_then(|s| s.app_id.as_deref())
                .or_else(|| {
                    self.live_providers
                        .get(&(item.host_id, item.epoch, item.terminal_id))
                        .map(String::as_str)
                })
                .or_else(|| {
                    term.and_then(|t| t.program_status.as_ref())
                        .map(|s| s.app.as_str())
                });
            let provider = resolve_provider_metadata(catalog, raw_app);
            let app = provider.display_name;
            let title = match item.reason {
                AttentionReason::Input => format!("Check the {app} terminal"),
                AttentionReason::Response => format!("{app} has a new response"),
                AttentionReason::Failure => format!("{app} reported an error"),
                AttentionReason::Unspecified => continue,
            };
            let detail = term
                .and_then(|t| t.program_status.as_ref())
                .map(|s| sanitize_bounded_display(&s.message, MAX_SESSION_TITLE_BYTES))
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    term.and_then(|t| t.program_status.as_ref())
                        .map(|s| sanitize_bounded_display(&s.title, MAX_SESSION_TITLE_BYTES))
                        .filter(|s| !s.is_empty())
                })
                .or_else(|| {
                    term.and_then(|t| t.pane_title.as_deref())
                        .map(|s| sanitize_bounded_display(s, MAX_SESSION_TITLE_BYTES))
                        .filter(|s| !s.is_empty())
                });
            let host_label = self
                .hosts
                .get(&item.host_id)
                .map(|h| sanitize_bounded_display(&h.label, 48))
                .filter(|label| !label.is_empty() && !label.eq_ignore_ascii_case("local"));
            let body = match (detail, host_label) {
                (Some(detail), Some(host)) => format!("{detail} · {host}"),
                (Some(detail), None) => detail,
                (None, Some(host)) => host,
                (None, None) => "Needs attention in Corvid".to_owned(),
            };
            notifications.push(PendingNotification {
                id: item.id,
                host_id: item.host_id,
                epoch: item.epoch,
                terminal_id: item.terminal_id,
                pane_id: item.pane_id,
                title,
                body,
            });
        }
        (notifications, dismissals)
    }

    pub fn acknowledge_attention(&mut self, key: &AttentionKey) -> bool {
        let Some(state) = self
            .attention_states
            .get_mut(&(key.host_id, key.epoch, key.terminal_id))
        else {
            return false;
        };
        let Some(from_program_status) = state.acknowledge(&key.attention_id) else {
            return false;
        };
        if from_program_status {
            self.pending_dismissals.push(key.attention_id.clone());
        }
        true
    }

    fn terminal_qualifies_as_agent(&self, term: &TerminalInfo) -> Option<Uuid> {
        let tid = term.terminal_id?;
        if !term.is_live {
            return None;
        }
        let k = (term.key.host_id, term.key.epoch, tid);
        let has_attention_state = self.attention_states.get(&k).is_some_and(|st| {
            st.program_observed_unix_ms.is_some()
                || st.response_observed_unix_ms.is_some()
                || st.response_pending
                || !st.attention.is_empty()
        });
        (term.program_status.is_some()
            || term.program_status_observed_unix_ms.is_some()
            || self.live_providers.contains_key(&k)
            || has_attention_state)
            .then_some(tid)
    }

    fn terminal_provider_id(&self, term: &TerminalInfo, terminal_id: Uuid) -> String {
        let k = (term.key.host_id, term.key.epoch, terminal_id);
        if let Some(id) = self.live_providers.get(&k)
            && id != TERMINAL_PROVIDER
        {
            return id.clone();
        }
        if let Some(status_app) = term
            .program_status
            .as_ref()
            .and_then(|s| normalize_app_id(&s.app))
            && status_app != TERMINAL_PROVIDER
        {
            return status_app;
        }
        if let Some(att_app) = self
            .attention_states
            .get(&k)
            .and_then(|st| st.app_id.as_deref())
            && att_app != TERMINAL_PROVIDER
        {
            return att_app.to_owned();
        }
        self.live_providers
            .get(&k)
            .cloned()
            .unwrap_or_else(|| TERMINAL_PROVIDER.to_owned())
    }

    fn observe_terminal_attention(&mut self, term: &TerminalInfo, now_unix_ms: u64) -> bool {
        let Some(tid) = term.terminal_id else {
            return false;
        };
        if !term.is_live {
            return false;
        }
        let key = (term.key.host_id, term.key.epoch, tid);
        let mut changed = false;

        match term.program_status.as_ref() {
            Some(status) if status.phase != ProgramPhase::Unspecified => {
                let observed_ms = term.program_status_observed_unix_ms.unwrap_or(now_unix_ms);
                let state = self.attention_states.entry(key).or_default();
                state.pane_id = term.key.pane_id;
                state.session_title = live_terminal_title(term);
                state.uses_osc_7501 |= status.osc_7501;
                state.program_observed_unix_ms = Some(observed_ms);

                if let Some(detected) = normalize_app_id(&status.app)
                    && (detected != TERMINAL_PROVIDER
                        || state
                            .app_id
                            .as_deref()
                            .is_none_or(|id| id == TERMINAL_PROVIDER))
                {
                    state.app_id = Some(detected);
                }

                let emit_attention = match status.phase {
                    ProgramPhase::Blocked => {
                        state.last_phase != Some(ProgramPhase::Blocked)
                            || state.last_wait_kind != status.wait_kind
                    }
                    ProgramPhase::Done => matches!(
                        state.last_phase,
                        Some(ProgramPhase::Working | ProgramPhase::Blocked)
                    ),
                    ProgramPhase::Error => state.last_phase != Some(ProgramPhase::Error),
                    ProgramPhase::Working | ProgramPhase::Idle | ProgramPhase::Unspecified => false,
                };

                let mut queued_notif = None;
                match status.phase {
                    ProgramPhase::Working => {
                        if let Some(att_id) = state.transient_attention_id.take() {
                            if state.acknowledge(&att_id) == Some(true) {
                                self.pending_dismissals.push(att_id);
                            }
                            state.active_notification_id = None;
                            changed = true;
                        }
                        if state.response_pending {
                            state.response_pending = false;
                            changed = true;
                        }
                    }
                    ProgramPhase::Blocked => {
                        state.response_pending = false;
                        if emit_attention {
                            let id =
                                state.push_attention(AttentionReason::Input, observed_ms, true);
                            queued_notif = Some((id, AttentionReason::Input));
                            changed = true;
                        }
                    }
                    ProgramPhase::Done => {
                        state.response_pending = true;
                        state.response_observed_unix_ms = Some(observed_ms);
                        if emit_attention {
                            let id =
                                state.push_attention(AttentionReason::Response, observed_ms, true);
                            queued_notif = Some((id, AttentionReason::Response));
                            changed = true;
                        }
                    }
                    ProgramPhase::Error => {
                        state.response_pending = false;
                        state.response_observed_unix_ms = Some(observed_ms);
                        if emit_attention {
                            let id =
                                state.push_attention(AttentionReason::Failure, observed_ms, true);
                            queued_notif = Some((id, AttentionReason::Failure));
                            changed = true;
                        }
                    }
                    ProgramPhase::Idle => {
                        if state.response_pending {
                            state.response_pending = false;
                            changed = true;
                        }
                    }
                    ProgramPhase::Unspecified => {}
                }

                state.last_phase = Some(status.phase);
                state.last_wait_kind = status.wait_kind;

                if let Some((id, reason)) = queued_notif {
                    self.pending_notifications
                        .push(QueuedAttentionNotification {
                            id,
                            host_id: term.key.host_id,
                            epoch: term.key.epoch,
                            terminal_id: tid,
                            pane_id: term.key.pane_id,
                            reason,
                        });
                }
            }
            None => {
                if let Some(state) = self.attention_states.get_mut(&key) {
                    state.pane_id = term.key.pane_id;
                    state.session_title = live_terminal_title(term);
                    if state.last_phase.is_some() || state.uses_osc_7501 || state.response_pending {
                        state.last_phase = None;
                        state.last_wait_kind = ProgramWaitKind::Unspecified;
                        state.uses_osc_7501 = false;
                        state.response_pending = false;
                        changed = true;
                    }
                }
            }
            Some(_) => {}
        }

        if let Some(notif) = &term.last_notification {
            let already_seen = self
                .attention_states
                .get(&key)
                .is_some_and(|state| notif.sequence <= state.last_notification_seq);
            if !already_seen {
                match notif.action {
                    TerminalNotificationActionSummary::Show => {
                        let uses_7501 = self
                            .attention_states
                            .get(&key)
                            .is_some_and(|state| state.uses_osc_7501);
                        if !uses_7501 {
                            let observed_ms = if notif.observed_unix_ms > 0 {
                                notif.observed_unix_ms
                            } else {
                                now_unix_ms
                            };
                            let state = self.attention_states.entry(key).or_default();
                            state.pane_id = term.key.pane_id;
                            state.session_title = live_terminal_title(term);
                            state.last_notification_seq = notif.sequence;
                            state.last_notification_unix_ms = Some(observed_ms);
                            state.program_observed_unix_ms = Some(observed_ms);
                            state.response_observed_unix_ms = Some(observed_ms);
                            state.response_pending = true;
                            let att_id =
                                state.push_attention(AttentionReason::Response, observed_ms, false);
                            state.transient_attention_id = Some(att_id);
                            state.active_notification_id =
                                (!notif.id.is_empty()).then(|| notif.id.clone());
                            changed = true;
                        } else if let Some(state) = self.attention_states.get_mut(&key) {
                            state.last_notification_seq = notif.sequence;
                        }
                    }
                    TerminalNotificationActionSummary::Close => {
                        if let Some(state) = self.attention_states.get_mut(&key) {
                            state.last_notification_seq = notif.sequence;
                            let matches_id = notif.id.is_empty()
                                || state
                                    .active_notification_id
                                    .as_deref()
                                    .is_none_or(|id| id == notif.id);
                            if matches_id && let Some(att_id) = state.transient_attention_id.take()
                            {
                                state.active_notification_id = None;
                                let acked = state.acknowledge(&att_id);
                                if acked == Some(true) {
                                    self.pending_dismissals.push(att_id);
                                }
                                let cleared_response =
                                    std::mem::replace(&mut state.response_pending, false);
                                if acked.is_some() || cleared_response {
                                    changed = true;
                                }
                            }
                        }
                    }
                    TerminalNotificationActionSummary::Unspecified => {}
                }
            }
        }

        if let Some(input_ts) = term.last_input_unix_ms
            && let Some(state) = self.attention_states.get_mut(&key)
            && !state.uses_osc_7501
            && state
                .last_notification_unix_ms
                .is_some_and(|notif_ts| input_ts >= notif_ts)
            && let Some(att_id) = state.transient_attention_id.take()
        {
            state.active_notification_id = None;
            let acked = state.acknowledge(&att_id);
            if acked == Some(true) {
                self.pending_dismissals.push(att_id);
            }
            let cleared_response = std::mem::replace(&mut state.response_pending, false);
            if acked.is_some() || cleared_response {
                changed = true;
            }
        }

        changed
    }

    fn retire_terminal_agent(&mut self, term: &TerminalInfo) {
        let Some(tid) = self.terminal_qualifies_as_agent(term) else {
            return;
        };
        let k = (term.key.host_id, term.key.epoch, tid);
        let provider_id = self.terminal_provider_id(term, tid);
        self.live_providers.remove(&k);
        let retired_state = self.attention_states.remove(&k);
        if let Some(ref state) = retired_state {
            for att in state.attention.values() {
                if !att.acknowledged && att.from_program_status {
                    self.pending_dismissals.push(att.id.clone());
                }
            }
        }
        let last_observed_unix_ms = retired_state
            .as_ref()
            .and_then(|st| st.program_observed_unix_ms)
            .or(term.program_status_observed_unix_ms);
        let response_observed_unix_ms = retired_state
            .as_ref()
            .and_then(|st| st.response_observed_unix_ms);
        let record = EndedAgentRecord {
            key: AgentKey {
                host_id: term.key.host_id,
                epoch: term.key.epoch,
                terminal_id: tid,
            },
            workspace_id: term.workspace_id,
            tab_id: term.tab_id,
            pane_id: term.key.pane_id,
            provider_id,
            session_title: live_terminal_title(term),
            program_resume: term.program_resume.clone(),
            last_observed_unix_ms,
            response_observed_unix_ms,
        };
        self.ended_agents.insert(k, record);
        if !self.ended_order.contains(&k) {
            self.ended_order.push_back(k);
            while self.ended_order.len() > RETAINED_ENDED_AGENTS {
                if let Some(oldest) = self.ended_order.pop_front() {
                    self.ended_agents.remove(&oldest);
                    let oldest_key = AgentKey {
                        host_id: oldest.0,
                        epoch: oldest.1,
                        terminal_id: oldest.2,
                    };
                    self.pinned.retain(|pinned| *pinned != oldest_key);
                }
            }
        }
    }

    pub fn apply_hub_events_with_catalog(
        &mut self,
        events: &[HubEvent],
        catalog: &ProviderCatalog,
        now_unix_ms: u64,
    ) -> bool {
        let now_unix_secs = now_unix_ms / 1000;
        let mut changed = false;
        for event in events {
            match event {
                HubEvent::HostStateChanged(host) => {
                    let prev_epoch = self.hosts.get(&host.host_id).and_then(|h| h.epoch);
                    if let (Some(prev), Some(next)) = (prev_epoch, host.epoch)
                        && prev != next
                    {
                        self.attention_states.retain(|&(h, e, _), st| {
                            let keep = h != host.host_id || e == next;
                            if !keep {
                                for att in st.attention.values() {
                                    if !att.acknowledged && att.from_program_status {
                                        self.pending_dismissals.push(att.id.clone());
                                    }
                                }
                            }
                            keep
                        });
                        self.live_providers
                            .retain(|&(h, e, _), _| h != host.host_id || e == next);
                        self.ended_agents
                            .retain(|&(h, e, _), _| h != host.host_id || e == next);
                        self.ended_order
                            .retain(|&(h, e, _)| h != host.host_id || e == next);
                        self.pinned
                            .retain(|k| k.host_id != host.host_id || k.epoch == next);
                        changed = true;
                    }
                    if self.hosts.get(&host.host_id) != Some(host) {
                        self.hosts.insert(host.host_id, host.clone());
                        changed = true;
                    }
                }
                HubEvent::TerminalUpserted(term) => {
                    let k = (term.key.host_id, term.key.epoch, term.key.pane_id);
                    if let Some(prev) = self.terminals.get(&k)
                        && prev != term
                    {
                        let same_live_terminal =
                            term.is_live && term.terminal_id == prev.terminal_id;
                        if !same_live_terminal {
                            let prev = prev.clone();
                            self.retire_terminal_agent(&prev);
                        }
                    }
                    if let Some(tid) = term.terminal_id
                        && term.is_live
                    {
                        let agent_key = (term.key.host_id, term.key.epoch, tid);
                        if self.ended_agents.remove(&agent_key).is_some() {
                            self.ended_order.retain(|existing| *existing != agent_key);
                        }
                        if let Some(app_id) = term
                            .program_status
                            .as_ref()
                            .and_then(|s| normalize_app_id(&s.app))
                            && (app_id != TERMINAL_PROVIDER
                                || self
                                    .live_providers
                                    .get(&agent_key)
                                    .is_none_or(|id| id == TERMINAL_PROVIDER))
                        {
                            self.live_providers.insert(agent_key, app_id);
                        }
                    }
                    if self.terminals.get(&k) != Some(term) {
                        self.terminals.insert(k, term.clone());
                        changed = true;
                    }
                    changed |= self.observe_terminal_attention(term, now_unix_ms);
                    let host_label = self
                        .hosts
                        .get(&term.key.host_id)
                        .map(|host| host.label.as_str());
                    changed |= self.saved_sessions.observe_terminal(
                        term,
                        host_label,
                        catalog,
                        now_unix_secs,
                    );
                }
                HubEvent::TerminalRemoved { key } => {
                    let k = (key.host_id, key.epoch, key.pane_id);
                    if let Some(prev) = self.terminals.remove(&k) {
                        self.retire_terminal_agent(&prev);
                        changed = true;
                    }
                    self.saved_sessions
                        .observe_terminal_removed(key.host_id, key.pane_id);
                }
            }
        }
        changed
    }

    pub fn host(&self, host_id: Uuid) -> Option<&HostInfo> {
        self.hosts.get(&host_id)
    }

    pub fn terminal(&self, key: (Uuid, Uuid, Uuid)) -> Option<&TerminalInfo> {
        self.terminals.get(&key)
    }

    pub fn saved_session(&self, host_id: Uuid, pane_id: Uuid) -> Option<&SavedSessionRecord> {
        self.saved_sessions.get(host_id, pane_id)
    }

    fn terminal_for_pane(&self, host_id: Uuid, pane_id: Uuid) -> Option<&TerminalInfo> {
        let preferred_epoch = self.hosts.get(&host_id).and_then(|host| host.epoch);
        if let Some(epoch) = preferred_epoch
            && let Some(term) = self.terminals.get(&(host_id, epoch, pane_id))
        {
            return Some(term);
        }
        self.terminals
            .values()
            .find(|term| term.key.host_id == host_id && term.key.pane_id == pane_id)
    }

    pub fn resumable_sessions(&self, catalog: &ProviderCatalog) -> Vec<ResumableSessionEntry> {
        let mut sessions = Vec::new();
        let mut osc7577_panes = BTreeSet::new();

        for term in self.terminals.values() {
            let Some(resume) = term.program_resume.clone() else {
                continue;
            };
            osc7577_panes.insert((term.key.host_id, term.key.pane_id));
            sessions.push(ResumableSessionEntry {
                host_id: term.key.host_id,
                epoch: term.key.epoch,
                workspace_id: term.workspace_id,
                tab_id: term.tab_id,
                pane_id: term.key.pane_id,
                terminal_id: term.terminal_id,
                pane_title: term
                    .pane_title
                    .as_deref()
                    .map(|t| sanitize_bounded_display(t, MAX_SESSION_TITLE_BYTES)),
                is_live: term.is_live,
                resume,
                session_id: None,
            });
        }

        for record in self.saved_sessions.all(None) {
            if osc7577_panes.contains(&(record.host_id, record.pane_id)) {
                continue;
            }
            let Some(resume) = record.summary(catalog) else {
                continue;
            };
            if let Some(term) = self.terminal_for_pane(record.host_id, record.pane_id) {
                sessions.push(ResumableSessionEntry {
                    host_id: term.key.host_id,
                    epoch: term.key.epoch,
                    workspace_id: term.workspace_id,
                    tab_id: term.tab_id,
                    pane_id: term.key.pane_id,
                    terminal_id: term.terminal_id,
                    pane_title: term
                        .pane_title
                        .as_deref()
                        .map(|t| sanitize_bounded_display(t, MAX_SESSION_TITLE_BYTES)),
                    is_live: term.is_live,
                    resume,
                    session_id: Some(record.session_id),
                });
            } else {
                let epoch = self
                    .hosts
                    .get(&record.host_id)
                    .and_then(|host| host.epoch)
                    .unwrap_or(record.last_epoch);
                sessions.push(ResumableSessionEntry {
                    host_id: record.host_id,
                    epoch,
                    workspace_id: record.workspace_id,
                    tab_id: record.tab_id,
                    pane_id: record.pane_id,
                    terminal_id: None,
                    pane_title: record
                        .pane_title
                        .as_deref()
                        .map(|t| sanitize_bounded_display(t, MAX_SESSION_TITLE_BYTES)),
                    is_live: false,
                    resume,
                    session_id: Some(record.session_id),
                });
            }
        }

        sessions.sort_by(|a, b| {
            a.host_id
                .cmp(&b.host_id)
                .then_with(|| a.workspace_id.cmp(&b.workspace_id))
                .then_with(|| a.tab_id.cmp(&b.tab_id))
                .then_with(|| a.pane_id.cmp(&b.pane_id))
        });
        sessions
    }

    pub fn resolve_pane_resume(
        &self,
        host_id: Uuid,
        pane_id: Uuid,
        catalog: &ProviderCatalog,
    ) -> Result<ResolvedPaneResume, (&'static str, String)> {
        if let Some(term) = self.terminal_for_pane(host_id, pane_id)
            && let Some(resume) = term
                .program_resume
                .as_ref()
                .filter(|r| r.osc_7577 || r.source_plugin_id.is_some())
        {
            return Ok(ResolvedPaneResume::Osc7577 {
                host_id: term.key.host_id,
                workspace_id: term.workspace_id,
                tab_id: term.tab_id,
                pane_id: term.key.pane_id,
                resume: resume.clone(),
            });
        }
        let Some(record) = self.saved_sessions.get(host_id, pane_id) else {
            return Err((
                "NotFound",
                "no resumable session recorded for this pane".to_owned(),
            ));
        };
        if !record.verified {
            return Err((
                "SessionUnverified",
                "the last conversation transition could not be verified; open a shell to choose the session".to_owned(),
            ));
        }
        let Some(provider_id) = ProviderId::parse(&record.provider_id) else {
            return Err((
                "SessionUnverified",
                "recorded session provider is invalid".to_owned(),
            ));
        };
        let spec = catalog.resolve_resume_spec(&provider_id, &record.session_id)?;
        Ok(ResolvedPaneResume::SavedSession {
            host_id: record.host_id,
            workspace_id: record.workspace_id,
            tab_id: record.tab_id,
            pane_id: record.pane_id,
            cwd: record.cwd.clone(),
            spec,
        })
    }

    pub fn pin(&mut self, key: AgentKey) -> bool {
        let exists =
            self.terminals.values().any(|term| {
                term.key.host_id == key.host_id
                    && term.key.epoch == key.epoch
                    && self.terminal_qualifies_as_agent(term) == Some(key.terminal_id)
            }) || self
                .ended_agents
                .contains_key(&(key.host_id, key.epoch, key.terminal_id));
        if !exists || self.pinned.contains(&key) || self.pinned.len() >= MAX_PINNED_AGENTS {
            return false;
        }
        self.pinned.push(key);
        true
    }

    pub fn unpin(&mut self, key: AgentKey) -> bool {
        let before = self.pinned.len();
        self.pinned.retain(|existing| *existing != key);
        self.pinned.len() != before
    }

    pub fn claim_notifications(&mut self, keys: Vec<NotificationKey>) -> Vec<NotificationKey> {
        self.claims.claim(keys)
    }

    fn build_normalized_agent(
        &self,
        input: NormalizedAgentInput<'_>,
    ) -> (Option<usize>, f64, u32, u64, NormalizedAgent) {
        let NormalizedAgentInput {
            catalog,
            now_unix_ms,
            key,
            location: (workspace_id, tab_id, pane_id),
            raw_provider_id,
            badge,
            pending_requests,
            terminal_available,
            session_title,
            last_observed_unix_ms,
            response_observed_unix_ms,
            program_resume,
        } = input;
        let host_conn = self.hosts.get(&key.host_id).map(|host| host.connection);
        let online = host_conn == Some(HostConnection::Ready);
        let availability = match host_conn {
            Some(HostConnection::Ready) => {
                if terminal_available {
                    NormalizedAvailability::Available
                } else {
                    NormalizedAvailability::Historical
                }
            }
            Some(HostConnection::Connecting | HostConnection::Offline) => {
                NormalizedAvailability::Offline
            }
            Some(HostConnection::Incompatible) | None => NormalizedAvailability::CheckNeeded,
        };

        let mut unseen_attention = 0_u32;
        let mut latest_alert: Option<(u64, &str)> = None;
        if let Some(att_state) =
            self.attention_states
                .get(&(key.host_id, key.epoch, key.terminal_id))
        {
            for att in att_state.attention.values() {
                if !att.acknowledged {
                    unseen_attention = unseen_attention.saturating_add(1);
                    let candidate = (att.created_unix_ms, att.id.as_str());
                    if latest_alert.is_none_or(|current| candidate > current) {
                        latest_alert = Some(candidate);
                    }
                }
            }
        }

        let pin_index = self.pinned.iter().position(|p| *p == key);
        let pending_since = (pending_requests > 0)
            .then(|| latest_alert.map(|(ts, _)| ts))
            .flatten();
        let new_result_unix_ms = matches!(badge, AgentBadge::ResponseObserved | AgentBadge::Error)
            .then_some(response_observed_unix_ms)
            .flatten();
        let priority_score = score_run_priority(
            &ScoreRunInput {
                online,
                available: availability == NormalizedAvailability::Available,
                badge,
                pending_requests,
                pending_since_unix_ms: pending_since,
                new_result_unix_ms,
            },
            now_unix_ms,
        );
        let provider_meta = resolve_provider_metadata(catalog, Some(raw_provider_id));
        let urgent = pending_requests.saturating_add(unseen_attention);
        let recency = last_observed_unix_ms.unwrap_or(0);

        let program_resume = program_resume
            .or_else(|| {
                self.terminals
                    .get(&(key.host_id, key.epoch, pane_id))
                    .and_then(|term| term.program_resume.clone())
            })
            .or_else(|| {
                self.saved_sessions
                    .get(key.host_id, pane_id)
                    .and_then(|rec| rec.summary(catalog))
            });
        let normalized = NormalizedAgent {
            key,
            terminal_id: key.terminal_id,
            workspace_id,
            tab_id,
            pane_id,
            provider_id: provider_meta.provider_id,
            provider_display_name: provider_meta.display_name,
            icon_hint: provider_meta.icon_hint,
            accent_color: provider_meta.accent_color,
            availability,
            badge,
            pending_requests,
            unverified_requests: 0,
            unseen_attention,
            latest_unseen_attention_id: latest_alert.map(|(_, id)| id.to_owned()),
            terminal_available,
            session_title: session_title
                .as_deref()
                .map(|t| sanitize_bounded_display(t, MAX_SESSION_TITLE_BYTES)),
            last_observed_unix_ms,
            pending_since_unix_ms: pending_since,
            response_observed_unix_ms,
            program_resume,
            pinned: pin_index.is_some(),
            priority_score,
        };
        (pin_index, priority_score, urgent, recency, normalized)
    }

    pub fn snapshot(&self, catalog: &ProviderCatalog, now_unix_ms: u64) -> AgentSnapshot {
        let mut live_ids = BTreeSet::new();
        let mut agents: Vec<(Option<usize>, f64, u32, u64, NormalizedAgent)> = Vec::new();

        for term in self.terminals.values() {
            let Some(tid) = self.terminal_qualifies_as_agent(term) else {
                continue;
            };
            let key = AgentKey {
                host_id: term.key.host_id,
                epoch: term.key.epoch,
                terminal_id: tid,
            };
            live_ids.insert((term.key.host_id, term.key.epoch, tid));
            let provider_id = self.terminal_provider_id(term, tid);
            let att_state = self
                .attention_states
                .get(&(term.key.host_id, term.key.epoch, tid));
            let response_pending = att_state.is_some_and(|st| st.response_pending);
            let (badge, pending_requests) = derive_badge(term, response_pending);
            let last_observed_unix_ms = att_state
                .and_then(|st| st.program_observed_unix_ms)
                .or(term.program_status_observed_unix_ms);
            let response_observed_unix_ms = att_state.and_then(|st| st.response_observed_unix_ms);
            agents.push(self.build_normalized_agent(NormalizedAgentInput {
                catalog,
                now_unix_ms,
                key,
                location: (term.workspace_id, term.tab_id, term.key.pane_id),
                raw_provider_id: &provider_id,
                badge,
                pending_requests,
                terminal_available: true,
                session_title: live_terminal_title(term),
                last_observed_unix_ms,
                response_observed_unix_ms,
                program_resume: term.program_resume.clone(),
            }));
        }

        for (k, ended) in &self.ended_agents {
            if live_ids.contains(k) {
                continue;
            }
            agents.push(self.build_normalized_agent(NormalizedAgentInput {
                catalog,
                now_unix_ms,
                key: ended.key,
                location: (ended.workspace_id, ended.tab_id, ended.pane_id),
                raw_provider_id: &ended.provider_id,
                badge: AgentBadge::Ended,
                pending_requests: 0,
                terminal_available: false,
                session_title: ended.session_title.clone(),
                last_observed_unix_ms: ended.last_observed_unix_ms,
                response_observed_unix_ms: ended.response_observed_unix_ms,
                program_resume: ended.program_resume.clone(),
            }));
        }

        agents.sort_by(|a, b| match (a.0, b.0) {
            (Some(ai), Some(bi)) => ai.cmp(&bi),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => {
                b.1.total_cmp(&a.1)
                    .then_with(|| b.2.cmp(&a.2))
                    .then_with(|| b.3.cmp(&a.3))
                    .then_with(|| a.4.key.terminal_id.cmp(&b.4.key.terminal_id))
            }
        });

        let mut attention: Vec<NormalizedAttention> = self
            .attention_states
            .iter()
            .flat_map(|(&(host_id, epoch, terminal_id), state)| {
                let fallback_app = state.app_id.as_deref().or_else(|| {
                    self.live_providers
                        .get(&(host_id, epoch, terminal_id))
                        .map(String::as_str)
                });
                let provider_meta = resolve_provider_metadata(catalog, fallback_app);
                let session_title = state
                    .session_title
                    .as_deref()
                    .map(|t| sanitize_bounded_display(t, MAX_SESSION_TITLE_BYTES));
                state
                    .attention
                    .values()
                    .filter(|att| !att.acknowledged)
                    .map(move |att| NormalizedAttention {
                        key: AttentionKey {
                            host_id,
                            epoch,
                            terminal_id,
                            attention_id: att.id.clone(),
                        },
                        reason: att.reason,
                        created_unix_ms: att.created_unix_ms,
                        provider_id: provider_meta.provider_id.clone(),
                        provider_display_name: provider_meta.display_name.clone(),
                        session_title: session_title.clone(),
                    })
            })
            .collect();
        attention.sort_by_key(|a| std::cmp::Reverse(a.created_unix_ms));

        let mut snapshot = AgentSnapshot {
            hosts: self.hosts.values().cloned().collect(),
            agents: agents.into_iter().map(|(_, _, _, _, item)| item).collect(),
            attention,
            generated_unix_ms: now_unix_ms,
        };
        while serde_json::to_vec(&snapshot)
            .is_ok_and(|bytes| bytes.len() > AGENT_SNAPSHOT_BUDGET_BYTES)
        {
            if !snapshot.attention.is_empty() {
                let drop_count = (snapshot.attention.len() / 4).max(1);
                let keep = snapshot.attention.len().saturating_sub(drop_count);
                snapshot.attention.truncate(keep);
            } else if !snapshot.agents.is_empty() {
                let drop_count = (snapshot.agents.len() / 4).max(1);
                let keep = snapshot.agents.len().saturating_sub(drop_count);
                snapshot.agents.truncate(keep);
            } else if !snapshot.hosts.is_empty() {
                snapshot.hosts.pop();
            } else {
                break;
            }
        }
        snapshot
    }
}

fn derive_badge(term: &TerminalInfo, response_pending: bool) -> (AgentBadge, u32) {
    match term.program_status.as_ref().map(|status| status.phase) {
        Some(ProgramPhase::Blocked) => (AgentBadge::NeedsInput, 1),
        Some(ProgramPhase::Working) => (AgentBadge::Working, 0),
        Some(ProgramPhase::Error) => (AgentBadge::Error, 0),
        Some(ProgramPhase::Done | ProgramPhase::Idle | ProgramPhase::Unspecified) | None => {
            if response_pending {
                (AgentBadge::ResponseObserved, 0)
            } else {
                (AgentBadge::Ready, 0)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::ProviderCatalogEntry;

    #[test]
    fn pin_rejects_nonexistent_and_enforces_cap_and_snapshot_budget() {
        use corvid_plugin_sdk::{ProgramPhase, ProgramStatusSummary, ProgramWaitKind};

        let mut engine = AgentStateEngine::default();
        let host_id = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let missing = AgentKey {
            host_id,
            epoch,
            terminal_id: Uuid::new_v4(),
        };
        assert!(!engine.pin(missing));

        let mut events = vec![HubEvent::HostStateChanged(HostInfo {
            host_id,
            label: "h1".into(),
            connection: HostConnection::Ready,
            epoch: Some(epoch),
            sequence: 1,
        })];
        let mut keys = Vec::new();
        for i in 0..300 {
            let tid = Uuid::new_v4();
            let key = AgentKey {
                host_id,
                epoch,
                terminal_id: tid,
            };
            keys.push(key);
            events.push(HubEvent::TerminalUpserted(TerminalInfo {
                key: corvid_plugin_sdk::TerminalKey {
                    host_id,
                    epoch,
                    pane_id: Uuid::new_v4(),
                },
                terminal_id: Some(tid),
                workspace_id: Uuid::new_v4(),
                tab_id: Uuid::new_v4(),
                workspace_label: None,
                pane_title: Some(format!("session-{i}-{}", "x".repeat(512))),
                is_live: true,
                program_status: Some(ProgramStatusSummary {
                    phase: ProgramPhase::Working,
                    wait_kind: ProgramWaitKind::Unspecified,
                    progress: None,
                    app: "claude".into(),
                    title: String::new(),
                    message: String::new(),
                    osc_7501: true,
                    session_id: None,
                }),
                program_resume: None,
                reported_directory: None,
                execution_context: Vec::new(),
                user_vars: Vec::new(),
                program_status_observed_unix_ms: Some(1000 + i as u64),
                last_input_unix_ms: None,
                last_notification: None,
                process: None,
            }));
        }
        engine.apply_hub_events(&events);
        for (idx, key) in keys.iter().enumerate() {
            let expected = idx < MAX_PINNED_AGENTS;
            assert_eq!(engine.pin(*key), expected);
        }
        let snapshot = engine.snapshot(&ProviderCatalog::default(), 2000);
        let bytes = serde_json::to_vec(&snapshot).unwrap();
        assert!(bytes.len() <= AGENT_SNAPSHOT_BUDGET_BYTES);
    }
    use super::ProviderId;

    const NOW: u64 = 240 * MINUTE_MS;

    #[test]
    fn priority_scoring_matches_peak_and_decay_curve() {
        let pending_at = |mins: u64| ScoreRunInput {
            online: true,
            available: true,
            badge: AgentBadge::NeedsInput,
            pending_requests: 1,
            pending_since_unix_ms: Some(NOW - mins * MINUTE_MS),
            new_result_unix_ms: None,
        };
        assert_eq!(score_run_priority(&pending_at(5), NOW), 65.0);
        assert_eq!(score_run_priority(&pending_at(30), NOW), 90.0);
        assert_eq!(score_run_priority(&pending_at(120), NOW), 45.0);
        assert_eq!(
            score_run_priority(&pending_at(0), NOW + 1_000 * MINUTE_MS),
            READY_PRIORITY_SCORE
        );
        assert_eq!(
            score_run_priority(
                &ScoreRunInput {
                    online: true,
                    available: true,
                    badge: AgentBadge::ResponseObserved,
                    pending_requests: 0,
                    pending_since_unix_ms: None,
                    new_result_unix_ms: Some(NOW - 60 * MINUTE_MS),
                },
                NOW
            ),
            12.5
        );
        assert_eq!(
            score_run_priority(
                &ScoreRunInput {
                    online: true,
                    available: true,
                    badge: AgentBadge::Error,
                    pending_requests: 0,
                    pending_since_unix_ms: None,
                    new_result_unix_ms: Some(NOW - 60 * MINUTE_MS),
                },
                NOW
            ),
            12.5
        );
        assert_eq!(
            score_run_priority(
                &ScoreRunInput {
                    online: true,
                    available: true,
                    badge: AgentBadge::ResponseObserved,
                    pending_requests: 0,
                    pending_since_unix_ms: None,
                    new_result_unix_ms: Some(NOW),
                },
                NOW + 1_000 * MINUTE_MS
            ),
            READY_PRIORITY_SCORE
        );
        assert_eq!(
            score_run_priority(
                &ScoreRunInput {
                    online: true,
                    available: true,
                    badge: AgentBadge::Ready,
                    pending_requests: 0,
                    pending_since_unix_ms: None,
                    new_result_unix_ms: Some(NOW),
                },
                NOW
            ),
            READY_PRIORITY_SCORE
        );
        assert_eq!(
            score_run_priority(
                &ScoreRunInput {
                    online: true,
                    available: true,
                    badge: AgentBadge::Working,
                    pending_requests: 0,
                    pending_since_unix_ms: None,
                    new_result_unix_ms: Some(NOW),
                },
                NOW
            ),
            WORKING_PRIORITY_SCORE
        );
        assert_eq!(
            score_run_priority(
                &ScoreRunInput {
                    online: true,
                    available: true,
                    badge: AgentBadge::Ended,
                    pending_requests: 1,
                    pending_since_unix_ms: Some(NOW),
                    new_result_unix_ms: Some(NOW),
                },
                NOW
            ),
            0.0
        );
        assert_eq!(
            score_run_priority(
                &ScoreRunInput {
                    online: false,
                    available: true,
                    badge: AgentBadge::NeedsInput,
                    pending_requests: 1,
                    pending_since_unix_ms: Some(NOW),
                    new_result_unix_ms: None,
                },
                NOW
            ),
            0.0
        );
        assert_eq!(
            score_run_priority(
                &ScoreRunInput {
                    online: true,
                    available: false,
                    badge: AgentBadge::Ready,
                    pending_requests: 0,
                    pending_since_unix_ms: None,
                    new_result_unix_ms: None,
                },
                NOW
            ),
            0.0
        );
    }

    #[test]
    fn snapshot_guarantees_ready_fallback_and_ranks_ready_ahead_of_working_and_ended() {
        use corvid_plugin_sdk::{ProgramPhase, ProgramStatusSummary, ProgramWaitKind};

        let mut engine = AgentStateEngine::default();
        let host = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let working_key = AgentKey {
            host_id: host,
            epoch,
            terminal_id: Uuid::new_v4(),
        };
        let unspecified_key = AgentKey {
            host_id: host,
            epoch,
            terminal_id: Uuid::new_v4(),
        };
        let none_status_key = AgentKey {
            host_id: host,
            epoch,
            terminal_id: Uuid::new_v4(),
        };
        let ended_key = AgentKey {
            host_id: host,
            epoch,
            terminal_id: Uuid::new_v4(),
        };
        let ended_pane = Uuid::new_v4();

        assert!(engine.apply_hub_events(&[
            HubEvent::HostStateChanged(HostInfo {
                host_id: host,
                label: "local".into(),
                epoch: Some(epoch),
                sequence: 1,
                connection: HostConnection::Ready,
            }),
            HubEvent::TerminalUpserted(TerminalInfo {
                key: corvid_plugin_sdk::TerminalKey {
                    host_id: host,
                    epoch,
                    pane_id: Uuid::new_v4(),
                },
                terminal_id: Some(working_key.terminal_id),
                workspace_id: Uuid::new_v4(),
                tab_id: Uuid::new_v4(),
                workspace_label: None,
                pane_title: Some("Working agent".into()),
                is_live: true,
                program_status: Some(ProgramStatusSummary {
                    phase: ProgramPhase::Working,
                    wait_kind: ProgramWaitKind::Unspecified,
                    progress: None,
                    app: "claude".into(),
                    title: String::new(),
                    message: String::new(),
                    osc_7501: true,
                    session_id: None,
                }),
                program_resume: None,
                reported_directory: None,
                execution_context: Vec::new(),
                user_vars: Vec::new(),
                program_status_observed_unix_ms: Some(NOW),
                last_input_unix_ms: None,
                last_notification: None,
                process: None,
            }),
            HubEvent::TerminalUpserted(TerminalInfo {
                key: corvid_plugin_sdk::TerminalKey {
                    host_id: host,
                    epoch,
                    pane_id: Uuid::new_v4(),
                },
                terminal_id: Some(unspecified_key.terminal_id),
                workspace_id: Uuid::new_v4(),
                tab_id: Uuid::new_v4(),
                workspace_label: None,
                pane_title: Some("Unspecified phase agent".into()),
                is_live: true,
                program_status: Some(ProgramStatusSummary {
                    phase: ProgramPhase::Unspecified,
                    wait_kind: ProgramWaitKind::Unspecified,
                    progress: None,
                    app: "codex".into(),
                    title: String::new(),
                    message: String::new(),
                    osc_7501: true,
                    session_id: None,
                }),
                program_resume: None,
                reported_directory: None,
                execution_context: Vec::new(),
                user_vars: Vec::new(),
                program_status_observed_unix_ms: Some(NOW - 5 * MINUTE_MS),
                last_input_unix_ms: None,
                last_notification: None,
                process: None,
            }),
            HubEvent::TerminalUpserted(TerminalInfo {
                key: corvid_plugin_sdk::TerminalKey {
                    host_id: host,
                    epoch,
                    pane_id: Uuid::new_v4(),
                },
                terminal_id: Some(none_status_key.terminal_id),
                workspace_id: Uuid::new_v4(),
                tab_id: Uuid::new_v4(),
                workspace_label: None,
                pane_title: Some("Missing status agent".into()),
                is_live: true,
                program_status: None,
                program_resume: None,
                reported_directory: None,
                execution_context: Vec::new(),
                user_vars: Vec::new(),
                program_status_observed_unix_ms: Some(NOW - 10 * MINUTE_MS),
                last_input_unix_ms: None,
                last_notification: None,
                process: None,
            }),
            HubEvent::TerminalUpserted(TerminalInfo {
                key: corvid_plugin_sdk::TerminalKey {
                    host_id: host,
                    epoch,
                    pane_id: ended_pane,
                },
                terminal_id: Some(ended_key.terminal_id),
                workspace_id: Uuid::new_v4(),
                tab_id: Uuid::new_v4(),
                workspace_label: None,
                pane_title: Some("Ended agent".into()),
                is_live: true,
                program_status: Some(ProgramStatusSummary {
                    phase: ProgramPhase::Done,
                    wait_kind: ProgramWaitKind::Unspecified,
                    progress: None,
                    app: "claude".into(),
                    title: String::new(),
                    message: String::new(),
                    osc_7501: true,
                    session_id: None,
                }),
                program_resume: None,
                reported_directory: None,
                execution_context: Vec::new(),
                user_vars: Vec::new(),
                program_status_observed_unix_ms: Some(NOW),
                last_input_unix_ms: None,
                last_notification: None,
                process: None,
            }),
            HubEvent::TerminalRemoved {
                key: corvid_plugin_sdk::TerminalKey {
                    host_id: host,
                    epoch,
                    pane_id: ended_pane,
                },
            },
        ]));

        let snap = engine.snapshot(&ProviderCatalog::default(), NOW);
        assert_eq!(snap.agents.len(), 4);
        assert_eq!(snap.agents[0].badge, AgentBadge::Ready);
        assert_eq!(snap.agents[0].priority_score, READY_PRIORITY_SCORE);
        assert_eq!(snap.agents[1].badge, AgentBadge::Ready);
        assert_eq!(snap.agents[1].priority_score, READY_PRIORITY_SCORE);
        assert_eq!(snap.agents[2].key, working_key);
        assert_eq!(snap.agents[2].badge, AgentBadge::Working);
        assert_eq!(snap.agents[2].priority_score, WORKING_PRIORITY_SCORE);
        assert_eq!(snap.agents[3].key, ended_key);
        assert_eq!(snap.agents[3].badge, AgentBadge::Ended);
        assert_eq!(snap.agents[3].priority_score, 0.0);
    }

    #[test]
    fn state_engine_enriches_custom_providers_pins_and_deduplicates_claims() {
        use corvid_plugin_sdk::{ProgramPhase, ProgramStatusSummary, ProgramWaitKind};

        let dir = tempfile::tempdir().unwrap();
        let entry = ProviderCatalogEntry {
            id: ProviderId::parse("aider").unwrap(),
            display_name: "Aider".to_owned(),
            osc_app_names: vec!["aider".to_owned()],
            command_names: vec!["aider".to_owned()],
            launchable: true,
            icon_hint: Some("terminal".to_owned()),
            accent_color: Some("#00ff88".to_owned()),
            launch_args: Vec::new(),
            resume_args: vec!["--restore".to_owned(), "{session_id}".to_owned()],
            prompt_args: Vec::new(),
            mcp_args: Vec::new(),
        };
        std::fs::write(
            dir.path().join("aider.json"),
            serde_json::to_vec(&entry).unwrap(),
        )
        .unwrap();
        let catalog = ProviderCatalog::load_from_dir(dir.path());

        let mut engine = AgentStateEngine::default();
        let host = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let pane_a = Uuid::new_v4();
        let pane_b = Uuid::new_v4();
        let key_a = AgentKey {
            host_id: host,
            epoch,
            terminal_id: Uuid::new_v4(),
        };
        let key_b = AgentKey {
            host_id: host,
            epoch,
            terminal_id: Uuid::new_v4(),
        };

        assert!(engine.apply_hub_events_with_catalog(
            &[
                HubEvent::HostStateChanged(HostInfo {
                    host_id: host,
                    label: "local".into(),
                    epoch: Some(epoch),
                    sequence: 1,
                    connection: HostConnection::Ready,
                }),
                HubEvent::TerminalUpserted(TerminalInfo {
                    key: corvid_plugin_sdk::TerminalKey {
                        host_id: host,
                        epoch,
                        pane_id: pane_a,
                    },
                    terminal_id: Some(key_a.terminal_id),
                    workspace_id: Uuid::new_v4(),
                    tab_id: Uuid::new_v4(),
                    workspace_label: None,
                    pane_title: Some("Aider session".into()),
                    is_live: true,
                    program_status: Some(ProgramStatusSummary {
                        phase: ProgramPhase::Blocked,
                        wait_kind: ProgramWaitKind::Permission,
                        progress: None,
                        app: "aider".into(),
                        title: String::new(),
                        message: String::new(),
                        osc_7501: true,
                        session_id: None,
                    }),
                    program_resume: None,
                    reported_directory: None,
                    execution_context: Vec::new(),
                    user_vars: Vec::new(),
                    program_status_observed_unix_ms: Some(NOW - 5 * MINUTE_MS),
                    last_input_unix_ms: None,
                    last_notification: None,
                    process: None,
                }),
                HubEvent::TerminalUpserted(TerminalInfo {
                    key: corvid_plugin_sdk::TerminalKey {
                        host_id: host,
                        epoch,
                        pane_id: pane_b,
                    },
                    terminal_id: Some(key_b.terminal_id),
                    workspace_id: Uuid::new_v4(),
                    tab_id: Uuid::new_v4(),
                    workspace_label: None,
                    pane_title: Some("Claude session".into()),
                    is_live: true,
                    program_status: Some(ProgramStatusSummary {
                        phase: ProgramPhase::Working,
                        wait_kind: ProgramWaitKind::Unspecified,
                        progress: None,
                        app: "claude".into(),
                        title: String::new(),
                        message: String::new(),
                        osc_7501: true,
                        session_id: None,
                    }),
                    program_resume: None,
                    reported_directory: None,
                    execution_context: Vec::new(),
                    user_vars: Vec::new(),
                    program_status_observed_unix_ms: Some(NOW),
                    last_input_unix_ms: None,
                    last_notification: None,
                    process: None,
                }),
            ],
            &catalog,
            NOW,
        ));

        // Pin key_b so it sorts ahead of higher-priority key_a.
        assert!(engine.pin(key_b));
        let snap = engine.snapshot(&catalog, NOW);
        assert_eq!(snap.agents.len(), 2);
        assert_eq!(snap.agents[0].key, key_b);
        assert!(snap.agents[0].pinned);
        assert_eq!(snap.agents[0].provider_display_name, "Claude Code");
        assert_eq!(snap.agents[1].key, key_a);
        assert_eq!(snap.agents[1].provider_display_name, "Aider");
        assert_eq!(snap.agents[1].accent_color.as_deref(), Some("#00ff88"));
        assert_eq!(snap.agents[1].unseen_attention, 1);
        assert_eq!(snap.agents[1].priority_score, 65.0);
        let att_key = snap.attention[0].key.clone();

        // Claiming notifications deduplicates across calls.
        let nkey = NotificationKey {
            host_id: host,
            epoch,
            terminal_id: key_a.terminal_id,
            attention_id: att_key.attention_id.clone(),
        };
        assert_eq!(
            engine.claim_notifications(vec![nkey.clone()]),
            vec![nkey.clone()]
        );
        assert!(engine.claim_notifications(vec![nkey]).is_empty());

        // Acknowledge clears unseen attention and queues dismissal; TerminalRemoved moves agent to historical Ended retention.
        assert!(engine.acknowledge_attention(&att_key));
        assert!(engine.apply_hub_events(&[HubEvent::TerminalRemoved {
            key: corvid_plugin_sdk::TerminalKey {
                host_id: host,
                epoch,
                pane_id: pane_b,
            },
        }]));
        let snap = engine.snapshot(&catalog, NOW);
        assert_eq!(snap.agents.len(), 2);
        let ended_b = snap.agents.iter().find(|a| a.key == key_b).unwrap();
        assert_eq!(ended_b.badge, AgentBadge::Ended);
        assert!(!ended_b.terminal_available);
        assert_eq!(ended_b.availability, NormalizedAvailability::Historical);
        assert!(snap.attention.is_empty());
    }

    #[test]
    fn synthesizes_attention_from_osc7501_and_raw_notifications_and_clears_on_input() {
        use corvid_plugin_sdk::{
            ProgramPhase, ProgramStatusSummary, ProgramWaitKind,
            TerminalNotificationObservationSummary,
        };

        let catalog = ProviderCatalog::default();
        let mut engine = AgentStateEngine::default();
        let host = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let pane_7501 = Uuid::new_v4();
        let term_7501 = Uuid::new_v4();
        let pane_osc = Uuid::new_v4();
        let term_osc = Uuid::new_v4();

        let term_base = |pane_id: Uuid, terminal_id: Uuid| TerminalInfo {
            key: corvid_plugin_sdk::TerminalKey {
                host_id: host,
                epoch,
                pane_id,
            },
            terminal_id: Some(terminal_id),
            workspace_id: Uuid::new_v4(),
            tab_id: Uuid::new_v4(),
            workspace_label: None,
            pane_title: Some("Session".into()),
            is_live: true,
            program_status: None,
            program_resume: None,
            reported_directory: None,
            execution_context: Vec::new(),
            user_vars: Vec::new(),
            program_status_observed_unix_ms: None,
            last_input_unix_ms: None,
            last_notification: None,
            process: None,
        };

        // 1. Working -> Done emits Response attention + plugin OS notification.
        let mut working = term_base(pane_7501, term_7501);
        working.program_status = Some(ProgramStatusSummary {
            phase: ProgramPhase::Working,
            wait_kind: ProgramWaitKind::Unspecified,
            progress: None,
            app: "claude".into(),
            title: String::new(),
            message: String::new(),
            osc_7501: true,
            session_id: None,
        });
        working.program_status_observed_unix_ms = Some(1_000);
        engine.apply_hub_events_with_catalog(
            &[HubEvent::TerminalUpserted(working.clone())],
            &catalog,
            1_000,
        );
        let (notifs, dismissals) = engine.take_notification_deltas(&catalog);
        assert!(notifs.is_empty());
        assert!(dismissals.is_empty());

        let mut done = working.clone();
        done.program_status.as_mut().unwrap().phase = ProgramPhase::Done;
        done.program_status.as_mut().unwrap().message = "Finished refactor".into();
        done.program_status_observed_unix_ms = Some(2_000);
        engine.apply_hub_events_with_catalog(&[HubEvent::TerminalUpserted(done)], &catalog, 2_000);
        let (notifs, _) = engine.take_notification_deltas(&catalog);
        assert_eq!(notifs.len(), 1);
        assert_eq!(notifs[0].title, "Claude Code has a new response");
        assert_eq!(notifs[0].body, "Finished refactor");
        let snap = engine.snapshot(&catalog, 2_000);
        let claude = snap
            .agents
            .iter()
            .find(|a| a.terminal_id == term_7501)
            .unwrap();
        assert_eq!(claude.badge, AgentBadge::ResponseObserved);
        assert_eq!(claude.unseen_attention, 1);

        // 2. Raw terminal notification (non-OSC-7501) sets ResponseObserved without duplicate plugin OS toast,
        //    and clears when last_input_unix_ms >= notif.observed_unix_ms.
        let mut raw_show = term_base(pane_osc, term_osc);
        raw_show.last_notification = Some(TerminalNotificationObservationSummary {
            sequence: 1,
            observed_unix_ms: 3_000,
            id: "n1".into(),
            title: "Codex".into(),
            body: "Done".into(),
            action: TerminalNotificationActionSummary::Show,
        });
        engine.apply_hub_events_with_catalog(
            &[HubEvent::TerminalUpserted(raw_show.clone())],
            &catalog,
            3_000,
        );
        let (notifs, _) = engine.take_notification_deltas(&catalog);
        assert!(
            notifs.is_empty(),
            "raw terminal OSC notifications should not emit duplicate plugin OS toasts"
        );
        let snap = engine.snapshot(&catalog, 3_000);
        let osc_agent = snap
            .agents
            .iter()
            .find(|a| a.terminal_id == term_osc)
            .unwrap();
        assert_eq!(osc_agent.badge, AgentBadge::ResponseObserved);
        assert_eq!(osc_agent.unseen_attention, 1);

        let mut raw_after_input = raw_show;
        raw_after_input.last_input_unix_ms = Some(3_500);
        engine.apply_hub_events_with_catalog(
            &[HubEvent::TerminalUpserted(raw_after_input)],
            &catalog,
            3_500,
        );
        let snap = engine.snapshot(&catalog, 3_500);
        let osc_agent = snap
            .agents
            .iter()
            .find(|a| a.terminal_id == term_osc)
            .unwrap();
        assert_eq!(osc_agent.badge, AgentBadge::Ready);
        assert_eq!(osc_agent.unseen_attention, 0);
    }

    #[test]
    fn resumable_sessions_surfaces_live_and_empty_rebooted_panes() {
        let mut engine = AgentStateEngine::default();
        let host = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let ws = Uuid::new_v4();
        let tab = Uuid::new_v4();
        let live_pane = Uuid::new_v4();
        let empty_pane = Uuid::new_v4();

        assert!(engine.apply_hub_events(&[
            HubEvent::TerminalUpserted(TerminalInfo {
                key: corvid_plugin_sdk::TerminalKey {
                    host_id: host,
                    epoch,
                    pane_id: live_pane,
                },
                terminal_id: Some(Uuid::new_v4()),
                workspace_id: ws,
                tab_id: tab,
                workspace_label: None,
                pane_title: Some("Live Claude".into()),
                is_live: true,
                program_status: None,
                program_resume: Some(ProgramResumeSummary {
                    program: "claude".into(),
                    cwd: Some("/work/repo".into()),
                    reported_unix_secs: 1_700_000_000,
                    arg_count: 2,
                    osc_7577: true,
                    source_plugin_id: None,
                }),
                reported_directory: None,
                execution_context: Vec::new(),
                user_vars: Vec::new(),
                program_status_observed_unix_ms: None,
                last_input_unix_ms: None,
                last_notification: None,
                process: None,
            }),
            HubEvent::TerminalUpserted(TerminalInfo {
                key: corvid_plugin_sdk::TerminalKey {
                    host_id: host,
                    epoch,
                    pane_id: empty_pane,
                },
                terminal_id: None,
                workspace_id: ws,
                tab_id: tab,
                workspace_label: None,
                pane_title: Some("Rebooted Codex".into()),
                is_live: false,
                program_status: None,
                program_resume: Some(ProgramResumeSummary {
                    program: "codex".into(),
                    cwd: None,
                    reported_unix_secs: 1_700_000_001,
                    arg_count: 1,
                    osc_7577: true,
                    source_plugin_id: None,
                }),
                reported_directory: None,
                execution_context: Vec::new(),
                user_vars: Vec::new(),
                program_status_observed_unix_ms: None,
                last_input_unix_ms: None,
                last_notification: None,
                process: None,
            }),
        ]));

        let catalog = ProviderCatalog::default();
        let sessions = engine.resumable_sessions(&catalog);
        assert_eq!(sessions.len(), 2);
        let empty = sessions.iter().find(|s| s.pane_id == empty_pane).unwrap();
        assert!(!empty.is_live);
        assert!(empty.terminal_id.is_none());
        assert_eq!(empty.resume.program, "codex");
        assert!(empty.resume.osc_7577);

        assert!(engine.apply_hub_events(&[HubEvent::TerminalRemoved {
            key: corvid_plugin_sdk::TerminalKey {
                host_id: host,
                epoch,
                pane_id: empty_pane,
            },
        }]));
        assert_eq!(engine.resumable_sessions(&catalog).len(), 1);
    }

    #[test]
    fn saved_session_tracking_unifies_resumable_list_resolves_panes_and_survives_reset() {
        use corvid_plugin_sdk::{ProgramPhase, ProgramStatusSummary, ProgramWaitKind};

        let providers_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            providers_dir.path().join("no-resume.json"),
            r#"{
                "id": "no-resume",
                "display_name": "No Resume",
                "osc_app_names": ["no-resume"],
                "command_names": ["no-resume"],
                "launchable": true
            }"#,
        )
        .unwrap();
        let catalog = ProviderCatalog::load_from_dir(providers_dir.path());
        let mut engine = AgentStateEngine::default();
        let host = Uuid::new_v4();
        let epoch_1 = Uuid::new_v4();
        let epoch_2 = Uuid::new_v4();
        let ws = Uuid::new_v4();
        let tab = Uuid::new_v4();
        let pane_saved = Uuid::new_v4();
        let pane_both = Uuid::new_v4();
        let pane_unverified = Uuid::new_v4();
        let pane_unsupported = Uuid::new_v4();

        let make_term =
            |pane: Uuid,
             app: &str,
             session: Option<&str>,
             osc_7577: bool,
             user_vars: Vec<corvid_plugin_sdk::UserVarSummary>| TerminalInfo {
                key: corvid_plugin_sdk::TerminalKey {
                    host_id: host,
                    epoch: epoch_1,
                    pane_id: pane,
                },
                terminal_id: Some(Uuid::new_v4()),
                workspace_id: ws,
                tab_id: tab,
                workspace_label: None,
                pane_title: Some(format!("Pane {app}")),
                is_live: true,
                program_status: Some(ProgramStatusSummary {
                    phase: ProgramPhase::Working,
                    wait_kind: ProgramWaitKind::Unspecified,
                    progress: None,
                    app: app.to_owned(),
                    title: String::new(),
                    message: String::new(),
                    osc_7501: true,
                    session_id: session.map(str::to_owned),
                }),
                program_resume: osc_7577.then(|| ProgramResumeSummary {
                    program: "claude".into(),
                    cwd: Some("/work/7577".into()),
                    reported_unix_secs: 1_700_000_100,
                    arg_count: 2,
                    osc_7577: true,
                    source_plugin_id: None,
                }),
                reported_directory: Some(corvid_plugin_sdk::ReportedDirectorySummary {
                    host: None,
                    path: "/work/saved".into(),
                }),
                execution_context: Vec::new(),
                user_vars,
                program_status_observed_unix_ms: None,
                last_input_unix_ms: None,
                last_notification: None,
                process: None,
            };

        assert!(engine.apply_hub_events_with_catalog(
            &[
                HubEvent::HostStateChanged(HostInfo {
                    host_id: host,
                    label: "local".into(),
                    epoch: Some(epoch_1),
                    sequence: 1,
                    connection: HostConnection::Ready,
                }),
                HubEvent::TerminalUpserted(make_term(
                    pane_saved,
                    "codex",
                    Some("ses_codex_1"),
                    false,
                    vec![],
                )),
                HubEvent::TerminalUpserted(make_term(
                    pane_both,
                    "claude",
                    Some("ses_claude_7501"),
                    true,
                    vec![],
                )),
                HubEvent::TerminalUpserted(make_term(
                    pane_unverified,
                    "claude",
                    Some("ses_drop"),
                    false,
                    vec![],
                )),
                HubEvent::TerminalUpserted(make_term(
                    pane_unsupported,
                    "no-resume",
                    Some("nr_1"),
                    false,
                    vec![],
                )),
            ],
            &catalog,
            500_000,
        ));
        assert!(engine.apply_hub_events_with_catalog(
            &[HubEvent::TerminalUpserted(make_term(
                pane_unverified,
                "claude",
                None,
                false,
                vec![corvid_plugin_sdk::UserVarSummary {
                    key: "corvid_session_id".into(),
                    value: String::new(),
                }],
            ))],
            &catalog,
            501_000,
        ));

        let list = engine.resumable_sessions(&catalog);
        // pane_unverified and pane_unsupported are excluded from list_resumable_sessions.
        assert_eq!(list.len(), 2);
        let entry_saved = list.iter().find(|s| s.pane_id == pane_saved).unwrap();
        assert!(!entry_saved.resume.osc_7577);
        assert_eq!(entry_saved.session_id.as_deref(), Some("ses_codex_1"));
        assert_eq!(entry_saved.resume.cwd.as_deref(), Some("/work/saved"));

        // OSC 7577 takes precedence on pane_both.
        let entry_both = list.iter().find(|s| s.pane_id == pane_both).unwrap();
        assert!(entry_both.resume.osc_7577);
        assert!(entry_both.session_id.is_none());

        assert!(matches!(
            engine.resolve_pane_resume(host, pane_both, &catalog),
            Ok(ResolvedPaneResume::Osc7577 { .. })
        ));
        match engine
            .resolve_pane_resume(host, pane_saved, &catalog)
            .unwrap()
        {
            ResolvedPaneResume::SavedSession { cwd, spec, .. } => {
                assert_eq!(cwd.as_deref(), Some("/work/saved"));
                assert_eq!(spec.program, "codex");
                assert_eq!(spec.argv, vec!["resume", "ses_codex_1"]);
            }
            other => panic!("expected SavedSession resolution, got {other:?}"),
        }
        assert_eq!(
            engine
                .resolve_pane_resume(host, pane_unverified, &catalog)
                .unwrap_err()
                .0,
            "SessionUnverified"
        );
        assert_eq!(
            engine
                .resolve_pane_resume(host, pane_unsupported, &catalog)
                .unwrap_err()
                .0,
            "ResumeUnsupported"
        );
        assert_eq!(
            engine
                .resolve_pane_resume(host, Uuid::new_v4(), &catalog)
                .unwrap_err()
                .0,
            "NotFound"
        );

        // Simulated daemon restart / Hub reconnect: new epoch with empty terminals preserves SavedSession.
        let persisted = engine.take_saved_sessions_if_dirty().unwrap();
        let mut rebooted = AgentStateEngine::default();
        assert!(rebooted.load_saved_sessions(&persisted));
        rebooted.apply_hub_events_with_catalog(
            &[HubEvent::HostStateChanged(HostInfo {
                host_id: host,
                label: "local".into(),
                epoch: Some(epoch_2),
                sequence: 2,
                connection: HostConnection::Ready,
            })],
            &catalog,
            600_000,
        );
        let post_reboot = rebooted.resumable_sessions(&catalog);
        assert_eq!(post_reboot.len(), 2);
        let reboot_codex = post_reboot
            .iter()
            .find(|s| s.pane_id == pane_saved)
            .unwrap();
        assert!(!reboot_codex.is_live);
        assert!(reboot_codex.terminal_id.is_none());
        assert_eq!(reboot_codex.epoch, epoch_2);
        assert_eq!(reboot_codex.session_id.as_deref(), Some("ses_codex_1"));

        // Forget removes the persisted SavedSession and marks store dirty.
        assert!(rebooted.forget_saved_session(host, pane_saved));
        assert!(!rebooted.forget_saved_session(host, pane_saved));
        assert!(rebooted.take_saved_sessions_if_dirty().is_some());
        assert_eq!(
            rebooted
                .resolve_pane_resume(host, pane_saved, &catalog)
                .unwrap_err()
                .0,
            "NotFound"
        );
    }
}
