use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

use corvid_plugin_sdk::{
    AgentBadge, AgentInfo, AgentKey, AttentionInfo, AttentionReason, HostConnection, HostInfo,
    HubEvent, ProgramResumeSummary, TerminalInfo,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::providers::ProviderCatalog;

pub const TOPIC_AGENTS_UPDATED: &str = "agents.updated";

const MAX_CLAIM_ENTRIES: usize = 4096;
const MINUTE_MS: u64 = 60_000;
const REQUEST_PEAK_MS: u64 = 30 * MINUTE_MS;

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct NotificationKey {
    pub host_id: Uuid,
    pub epoch: Uuid,
    pub agent_run_id: Uuid,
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
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedAttention {
    pub key: corvid_plugin_sdk::AttentionKey,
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
    #[serde(default)]
    pub wire_provider: Option<i32>,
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
    if !input.online || !input.available {
        return 0.0;
    }
    if input.pending_requests > 0 {
        let Some(since) = input.pending_since_unix_ms else {
            return 60.0;
        };
        let age = now_unix_ms.saturating_sub(since);
        if age <= REQUEST_PEAK_MS {
            return 60.0 + age as f64 / MINUTE_MS as f64;
        }
        return decay(90.0, age - REQUEST_PEAK_MS, 90);
    }
    input.new_result_unix_ms.map_or(0.0, |since| {
        decay(50.0, now_unix_ms.saturating_sub(since), 30)
    })
}

fn decay(initial: f64, age: u64, half_life_minutes: u64) -> f64 {
    initial * 0.5_f64.powf(age as f64 / (half_life_minutes * MINUTE_MS) as f64)
}

/// Resolves canonical display metadata for a provider ID or legacy wire enum.
pub fn resolve_provider_metadata(
    catalog: &ProviderCatalog,
    provider_id: Option<&str>,
    wire_provider: Option<i32>,
) -> ResolvedProviderMetadata {
    let raw_id = provider_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| match wire_provider {
            Some(1) => "claude".to_owned(),
            Some(2) => "codex".to_owned(),
            Some(3) => "antigravity".to_owned(),
            _ => "terminal".to_owned(),
        });

    if let Some(entry) = catalog.all().iter().find(|entry| {
        entry.id.as_str() == raw_id
            || entry
                .osc_app_names
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(&raw_id))
    }) {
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

#[derive(Default)]
pub struct AgentStateEngine {
    hosts: BTreeMap<Uuid, HostInfo>,
    agents: BTreeMap<(Uuid, Uuid, Uuid), AgentInfo>,
    attention: BTreeMap<(Uuid, Uuid, Uuid, String), AttentionInfo>,
    terminals: BTreeMap<(Uuid, Uuid, Uuid), TerminalInfo>,
    pinned: Vec<AgentKey>,
    claims: NotificationClaimStore,
}

const MAX_PINNED_AGENTS: usize = 256;
const MAX_SESSION_TITLE_BYTES: usize = 256;
const AGENT_SNAPSHOT_BUDGET_BYTES: usize = 60 * 1024;

fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    input[..end].to_owned()
}

impl AgentStateEngine {
    pub fn reset(&mut self) {
        self.hosts.clear();
        self.agents.clear();
        self.attention.clear();
        self.terminals.clear();
        self.pinned.clear();
    }

    pub fn apply_hub_events(&mut self, events: &[HubEvent]) -> bool {
        let mut changed = false;
        for event in events {
            match event {
                HubEvent::HostStateChanged(host) => {
                    if self.hosts.get(&host.host_id) != Some(host) {
                        self.hosts.insert(host.host_id, host.clone());
                        changed = true;
                    }
                }
                HubEvent::AgentUpserted(agent) => {
                    let k = (agent.key.host_id, agent.key.epoch, agent.key.agent_run_id);
                    if self.agents.get(&k) != Some(agent) {
                        self.agents.insert(k, agent.clone());
                        changed = true;
                    }
                }
                HubEvent::AgentRemoved { key } => {
                    let k = (key.host_id, key.epoch, key.agent_run_id);
                    if self.agents.remove(&k).is_some() {
                        changed = true;
                    }
                    let before = self.pinned.len();
                    self.pinned.retain(|pinned| pinned != key);
                    if self.pinned.len() != before {
                        changed = true;
                    }
                }
                HubEvent::AttentionAdded(att) => {
                    let k = (
                        att.key.host_id,
                        att.key.epoch,
                        att.key.agent_run_id,
                        att.key.attention_id.clone(),
                    );
                    if self.attention.get(&k) != Some(att) {
                        self.attention.insert(k, att.clone());
                        changed = true;
                    }
                }
                HubEvent::AttentionRemoved { key } => {
                    let k = (
                        key.host_id,
                        key.epoch,
                        key.agent_run_id,
                        key.attention_id.clone(),
                    );
                    if self.attention.remove(&k).is_some() {
                        changed = true;
                    }
                }
                HubEvent::TerminalUpserted(term) => {
                    let k = (term.key.host_id, term.key.epoch, term.key.pane_id);
                    if self.terminals.get(&k) != Some(term) {
                        self.terminals.insert(k, term.clone());
                        changed = true;
                    }
                }
                HubEvent::TerminalRemoved { key } => {
                    let k = (key.host_id, key.epoch, key.pane_id);
                    if self.terminals.remove(&k).is_some() {
                        changed = true;
                    }
                }
            }
        }
        changed
    }

    pub fn resumable_sessions(&self) -> Vec<ResumableSessionEntry> {
        let mut sessions: Vec<ResumableSessionEntry> = self
            .terminals
            .values()
            .filter_map(|term| {
                let resume = term.program_resume.clone()?;
                Some(ResumableSessionEntry {
                    host_id: term.key.host_id,
                    epoch: term.key.epoch,
                    workspace_id: term.workspace_id,
                    tab_id: term.tab_id,
                    pane_id: term.key.pane_id,
                    terminal_id: term.terminal_id,
                    pane_title: term
                        .pane_title
                        .as_deref()
                        .map(|t| truncate_utf8_bytes(t, MAX_SESSION_TITLE_BYTES)),
                    is_live: term.is_live,
                    resume,
                })
            })
            .collect();
        sessions.sort_by(|a, b| {
            a.host_id
                .cmp(&b.host_id)
                .then_with(|| a.workspace_id.cmp(&b.workspace_id))
                .then_with(|| a.tab_id.cmp(&b.tab_id))
                .then_with(|| a.pane_id.cmp(&b.pane_id))
        });
        sessions
    }

    pub fn pin(&mut self, key: AgentKey) -> bool {
        let exists = self
            .agents
            .contains_key(&(key.host_id, key.epoch, key.agent_run_id));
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

    pub fn snapshot(&self, catalog: &ProviderCatalog, now_unix_ms: u64) -> AgentSnapshot {
        let mut agents: Vec<(Option<usize>, f64, u32, u64, NormalizedAgent)> = self
            .agents
            .values()
            .map(|agent| {
                let host_conn = self
                    .hosts
                    .get(&agent.key.host_id)
                    .map(|host| host.connection);
                let online = host_conn == Some(HostConnection::Ready);
                let availability = match host_conn {
                    Some(HostConnection::Ready) => {
                        if agent.terminal_available {
                            NormalizedAvailability::Available
                        } else {
                            NormalizedAvailability::Historical
                        }
                    }
                    Some(HostConnection::Connecting | HostConnection::Offline) => {
                        NormalizedAvailability::Offline
                    }
                    Some(HostConnection::Incompatible) | None => {
                        NormalizedAvailability::CheckNeeded
                    }
                };

                let mut unseen_attention = 0_u32;
                let mut latest_alert: Option<(u64, &str)> = None;
                for att in self.attention.values() {
                    if !att.acknowledged
                        && att.key.host_id == agent.key.host_id
                        && att.key.epoch == agent.key.epoch
                        && att.key.agent_run_id == agent.key.agent_run_id
                    {
                        unseen_attention = unseen_attention.saturating_add(1);
                        let candidate = (att.created_unix_ms, att.key.attention_id.as_str());
                        if latest_alert.is_none_or(|current| candidate > current) {
                            latest_alert = Some(candidate);
                        }
                    }
                }

                let pin_index = self.pinned.iter().position(|p| *p == agent.key);
                let pending_since = latest_alert.map(|(ts, _)| ts);
                let priority_score = score_run_priority(
                    &ScoreRunInput {
                        online,
                        available: availability == NormalizedAvailability::Available,
                        pending_requests: agent.pending_requests,
                        pending_since_unix_ms: pending_since,
                        new_result_unix_ms: agent.response_observed_unix_ms,
                    },
                    now_unix_ms,
                );
                let provider_meta =
                    resolve_provider_metadata(catalog, Some(&agent.provider_id), None);
                let urgent = agent.pending_requests.saturating_add(unseen_attention);
                let recency = agent.last_observed_unix_ms.unwrap_or(0);

                let program_resume = agent.program_resume.clone().or_else(|| {
                    self.terminals
                        .get(&(agent.key.host_id, agent.key.epoch, agent.pane_id))
                        .and_then(|term| term.program_resume.clone())
                });
                let normalized = NormalizedAgent {
                    key: agent.key,
                    terminal_id: agent.terminal_id,
                    workspace_id: agent.workspace_id,
                    tab_id: agent.tab_id,
                    pane_id: agent.pane_id,
                    provider_id: provider_meta.provider_id,
                    provider_display_name: provider_meta.display_name,
                    icon_hint: provider_meta.icon_hint,
                    accent_color: provider_meta.accent_color,
                    availability,
                    badge: agent.badge,
                    pending_requests: agent.pending_requests,
                    unverified_requests: agent.unverified_requests,
                    unseen_attention,
                    latest_unseen_attention_id: latest_alert.map(|(_, id)| id.to_owned()),
                    terminal_available: agent.terminal_available,
                    session_title: agent
                        .session_title
                        .as_deref()
                        .map(|t| truncate_utf8_bytes(t, MAX_SESSION_TITLE_BYTES)),
                    last_observed_unix_ms: agent.last_observed_unix_ms,
                    response_observed_unix_ms: agent.response_observed_unix_ms,
                    program_resume,
                    pinned: pin_index.is_some(),
                    priority_score,
                };
                (pin_index, priority_score, urgent, recency, normalized)
            })
            .collect();

        agents.sort_by(|a, b| match (a.0, b.0) {
            (Some(ai), Some(bi)) => ai.cmp(&bi),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => {
                b.1.total_cmp(&a.1)
                    .then_with(|| b.2.cmp(&a.2))
                    .then_with(|| b.3.cmp(&a.3))
                    .then_with(|| a.4.key.agent_run_id.cmp(&b.4.key.agent_run_id))
            }
        });

        let mut attention: Vec<NormalizedAttention> = self
            .attention
            .values()
            .filter(|att| !att.acknowledged)
            .map(|att| {
                let provider_meta =
                    resolve_provider_metadata(catalog, Some(&att.provider_id), None);
                NormalizedAttention {
                    key: att.key.clone(),
                    reason: att.reason,
                    created_unix_ms: att.created_unix_ms,
                    provider_id: provider_meta.provider_id,
                    provider_display_name: provider_meta.display_name,
                    session_title: att
                        .session_title
                        .as_deref()
                        .map(|t| truncate_utf8_bytes(t, MAX_SESSION_TITLE_BYTES)),
                }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::ProviderCatalogEntry;

    #[test]
    fn pin_rejects_nonexistent_and_enforces_cap_and_snapshot_budget() {
        let mut engine = AgentStateEngine::default();
        let host_id = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let missing = AgentKey {
            host_id,
            epoch,
            agent_run_id: Uuid::new_v4(),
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
            let run_id = Uuid::new_v4();
            let key = AgentKey {
                host_id,
                epoch,
                agent_run_id: run_id,
            };
            keys.push(key);
            events.push(HubEvent::AgentUpserted(AgentInfo {
                key,
                terminal_id: Uuid::new_v4(),
                workspace_id: Uuid::new_v4(),
                tab_id: Uuid::new_v4(),
                pane_id: Uuid::new_v4(),
                provider_id: "claude".into(),
                badge: AgentBadge::Working,
                pending_requests: 0,
                unverified_requests: 0,
                terminal_available: true,
                session_title: Some(format!("session-{i}-{}", "x".repeat(512))),
                last_observed_unix_ms: Some(1000 + i as u64),
                response_observed_unix_ms: None,
                program_resume: None,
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
    use corvid_core::agent::ProviderId;
    use corvid_plugin_sdk::AttentionKey;

    const NOW: u64 = 240 * MINUTE_MS;

    #[test]
    fn priority_scoring_matches_peak_and_decay_curve() {
        let pending_at = |mins: u64| ScoreRunInput {
            online: true,
            available: true,
            pending_requests: 1,
            pending_since_unix_ms: Some(NOW - mins * MINUTE_MS),
            new_result_unix_ms: None,
        };
        assert_eq!(score_run_priority(&pending_at(5), NOW), 65.0);
        assert_eq!(score_run_priority(&pending_at(30), NOW), 90.0);
        assert_eq!(score_run_priority(&pending_at(120), NOW), 45.0);
        assert_eq!(
            score_run_priority(
                &ScoreRunInput {
                    online: true,
                    available: true,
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
                    online: false,
                    available: true,
                    pending_requests: 1,
                    pending_since_unix_ms: Some(NOW),
                    new_result_unix_ms: None,
                },
                NOW
            ),
            0.0
        );
    }

    #[test]
    fn state_engine_enriches_custom_providers_pins_and_deduplicates_claims() {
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
        let key_a = AgentKey {
            host_id: host,
            epoch,
            agent_run_id: Uuid::new_v4(),
        };
        let key_b = AgentKey {
            host_id: host,
            epoch,
            agent_run_id: Uuid::new_v4(),
        };
        let att_key = AttentionKey {
            host_id: host,
            epoch,
            agent_run_id: key_a.agent_run_id,
            attention_id: "att-1".to_owned(),
        };

        assert!(engine.apply_hub_events(&[
            HubEvent::HostStateChanged(HostInfo {
                host_id: host,
                label: "local".into(),
                epoch: Some(epoch),
                sequence: 1,
                connection: HostConnection::Ready,
            }),
            HubEvent::AgentUpserted(AgentInfo {
                key: key_a,
                terminal_id: Uuid::new_v4(),
                workspace_id: Uuid::new_v4(),
                tab_id: Uuid::new_v4(),
                pane_id: Uuid::new_v4(),
                provider_id: "aider".into(),
                badge: AgentBadge::NeedsInput,
                pending_requests: 1,
                unverified_requests: 0,
                terminal_available: true,
                session_title: Some("Aider session".into()),
                last_observed_unix_ms: Some(NOW - 5 * MINUTE_MS),
                response_observed_unix_ms: None,
                program_resume: None,
            }),
            HubEvent::AgentUpserted(AgentInfo {
                key: key_b,
                terminal_id: Uuid::new_v4(),
                workspace_id: Uuid::new_v4(),
                tab_id: Uuid::new_v4(),
                pane_id: Uuid::new_v4(),
                provider_id: "claude".into(),
                badge: AgentBadge::Working,
                pending_requests: 0,
                unverified_requests: 0,
                terminal_available: true,
                session_title: Some("Claude session".into()),
                last_observed_unix_ms: Some(NOW),
                response_observed_unix_ms: None,
                program_resume: None,
            }),
            HubEvent::AttentionAdded(AttentionInfo {
                key: att_key.clone(),
                reason: AttentionReason::Input,
                created_unix_ms: NOW - 5 * MINUTE_MS,
                provider_id: "aider".into(),
                session_title: Some("Aider session".into()),
                acknowledged: false,
            }),
        ]));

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

        // Claiming notifications deduplicates across calls.
        let nkey = NotificationKey {
            host_id: host,
            epoch,
            agent_run_id: key_a.agent_run_id,
            attention_id: "att-1".to_owned(),
        };
        assert_eq!(
            engine.claim_notifications(vec![nkey.clone()]),
            vec![nkey.clone()]
        );
        assert!(engine.claim_notifications(vec![nkey]).is_empty());

        // AgentRemoved cleans up agent and pin.
        assert!(engine.apply_hub_events(&[
            HubEvent::AttentionRemoved { key: att_key },
            HubEvent::AgentRemoved { key: key_b },
        ]));
        let snap = engine.snapshot(&catalog, NOW);
        assert_eq!(snap.agents.len(), 1);
        assert_eq!(snap.agents[0].key, key_a);
        assert!(snap.attention.is_empty());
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
                pane_title: Some("Live Claude".into()),
                is_live: true,
                program_status: None,
                program_resume: Some(ProgramResumeSummary {
                    program: "claude".into(),
                    cwd: Some("/work/repo".into()),
                    reported_unix_secs: 1_700_000_000,
                    provider_id: Some("claude".into()),
                    arg_count: 2,
                    osc_7577: true,
                }),
                reported_directory: None,
                execution_context: Vec::new(),
                user_vars: Vec::new(),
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
                pane_title: Some("Rebooted Codex".into()),
                is_live: false,
                program_status: None,
                program_resume: Some(ProgramResumeSummary {
                    program: "codex".into(),
                    cwd: None,
                    reported_unix_secs: 1_700_000_001,
                    provider_id: Some("codex".into()),
                    arg_count: 1,
                    osc_7577: true,
                }),
                reported_directory: None,
                execution_context: Vec::new(),
                user_vars: Vec::new(),
            }),
        ]));

        let sessions = engine.resumable_sessions();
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
        assert_eq!(engine.resumable_sessions().len(), 1);
    }
}
