use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use anyhow::{Context, Result};
use corvid_ai_agents::AI_AGENTS_SERVICE_ID;
#[cfg(test)]
use corvid_ai_agents::intelligence::NormalizedAvailability;
use corvid_ai_agents::intelligence::NotificationKey;
use corvid_ai_agents::intelligence::{
    AgentSnapshot, ClaimNotificationsRequest, ClaimNotificationsResponse, PinAgentRequest,
    ResolveProviderRequest, ResolvedProviderMetadata, TOPIC_AGENTS_UPDATED,
};
use corvid_async::watch;
#[cfg(test)]
use corvid_plugin_sdk::AgentBadge;
#[cfg(test)]
use corvid_plugin_sdk::AttentionReason;
use corvid_plugin_sdk::{
    AgentKey, AttentionKey, FocusTarget, HostClient, HostEvent, HostEventReceiver, PluginPermission,
};
#[cfg(test)]
use corvid_protocol::wire::{
    AgentBadge as WireAgentBadge, AgentCollection, AttentionReason as WireAttentionReason,
    EvidenceConfidence, PresentedAttention, PresentedRun, PresentedRunKey, RunAvailability,
};

use crate::app::signal::UiSignal;

pub(crate) const AGENT_DECK_PERMISSIONS: &[PluginPermission] = &[
    PluginPermission::ServiceConsume,
    PluginPermission::ActionFocus,
    PluginPermission::ActionAckAttention,
    PluginPermission::UiToolbar,
    PluginPermission::UiSettings,
    PluginPermission::UiCommands,
    PluginPermission::UiSurface,
];

#[derive(Default)]
struct AiAgentsBridgeState {
    client: Option<HostClient>,
    snapshot: Option<AgentSnapshot>,
    provider_names: BTreeMap<String, Option<String>>,
    pending_resolves: BTreeSet<String>,
}

/// Live runtime bridge connecting `corvid-agent-deck` to `corvid.ai-agents` (`ai.agents.v1`)
/// and the ExtensionHost over `corvid-plugin-sdk`.
#[derive(Clone, Default)]
pub(crate) struct AiAgentsBridge {
    state: Arc<Mutex<AiAgentsBridgeState>>,
    resolve_tx: Option<mpsc::SyncSender<(Option<String>, i32)>>,
    snapshot_tx: Option<watch::Sender<Option<AgentSnapshot>>>,
}

fn provider_cache_key(provider_id: Option<&str>, wire_provider: i32) -> String {
    match provider_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => format!("id:{id}"),
        None => format!("wire:{wire_provider}"),
    }
}

impl AiAgentsBridge {
    pub(crate) fn disconnected() -> Self {
        Self::default()
    }

    pub(crate) fn connect_background(
        extension_runtime_dir: Option<PathBuf>,
        signal: UiSignal,
    ) -> Self {
        let Some(dir) = extension_runtime_dir else {
            return Self::disconnected();
        };
        Self::spawn_worker(dir, signal, false, None)
    }

    pub(crate) fn connect_sdk(
        extension_runtime_dir: PathBuf,
        signal: UiSignal,
    ) -> (Self, watch::Receiver<Option<AgentSnapshot>>) {
        let (snapshot_tx, snapshot_rx) = watch::channel(None);
        let bridge = Self::spawn_worker(extension_runtime_dir, signal, true, Some(snapshot_tx));
        (bridge, snapshot_rx)
    }

    fn spawn_worker(
        extension_runtime_dir: PathBuf,
        signal: UiSignal,
        quit_on_retire: bool,
        snapshot_tx: Option<watch::Sender<Option<AgentSnapshot>>>,
    ) -> Self {
        let (resolve_tx, resolve_rx) = mpsc::sync_channel::<(Option<String>, i32)>(64);
        let bridge = Self {
            state: Arc::new(Mutex::new(AiAgentsBridgeState::default())),
            resolve_tx: Some(resolve_tx),
            snapshot_tx: snapshot_tx.clone(),
        };
        let state = Arc::clone(&bridge.state);
        let resolver_state = Arc::clone(&bridge.state);
        let resolver_signal = signal.clone();
        if let Err(err) = std::thread::Builder::new()
            .name("corvid-agent-deck-ai-agents".into())
            .spawn(move || {
                run_bridge_loop(
                    &extension_runtime_dir,
                    state,
                    signal,
                    quit_on_retire,
                    snapshot_tx,
                );
            })
        {
            eprintln!("corvid-agent-deck: failed to start ai.agents.v1 bridge thread: {err}");
        }
        if let Err(err) = std::thread::Builder::new()
            .name("corvid-agent-deck-provider-resolve".into())
            .spawn(move || run_provider_resolver(resolve_rx, resolver_state, resolver_signal))
        {
            eprintln!("corvid-agent-deck: failed to start provider resolver thread: {err}");
        }
        bridge
    }

    #[cfg(test)]
    pub(crate) fn is_connected(&self) -> bool {
        self.state
            .lock()
            .expect("ai_agents bridge lock")
            .client
            .is_some()
    }

    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Option<AgentSnapshot> {
        self.state
            .lock()
            .expect("ai_agents bridge lock")
            .snapshot
            .clone()
    }

    fn client(&self) -> Result<HostClient> {
        self.state
            .lock()
            .expect("ai_agents bridge lock")
            .client
            .clone()
            .context("ExtensionHost connection is unavailable")
    }

    pub(crate) fn focus_target(&self, target: FocusTarget) -> Result<()> {
        Ok(self.client()?.focus_target(target)?)
    }

    pub(crate) fn acknowledge_attention(&self, key: AttentionKey) -> Result<()> {
        Ok(self.client()?.hub_acknowledge_attention(key)?)
    }

    pub(crate) fn set_pinned(&self, key: AgentKey, pinned: bool) -> Result<bool> {
        let method = if pinned { "pin_agent" } else { "unpin_agent" };
        let resp: serde_json::Value = self.client()?.call_service_json(
            AI_AGENTS_SERVICE_ID,
            method,
            &PinAgentRequest { key },
        )?;
        Ok(resp["changed"].as_bool().unwrap_or(false))
    }

    pub(crate) fn refresh_snapshot(&self) -> Result<AgentSnapshot> {
        let snapshot: AgentSnapshot =
            self.client()?
                .call_service_json(AI_AGENTS_SERVICE_ID, "get_snapshot", &())?;
        {
            let mut guard = self.state.lock().expect("ai_agents bridge lock");
            cache_snapshot_providers(&mut guard, &snapshot);
        }
        if let Some(tx) = &self.snapshot_tx {
            tx.send_replace(Some(snapshot.clone()));
        }
        Ok(snapshot)
    }

    pub(crate) fn provider_display_name(
        &self,
        provider_id: Option<&str>,
        wire_provider: i32,
    ) -> Option<String> {
        let key = provider_cache_key(provider_id, wire_provider);
        let should_queue = {
            let mut guard = self.state.lock().expect("ai_agents bridge lock");
            if let Some(cached) = guard.provider_names.get(&key) {
                return cached.clone();
            }
            guard.client.is_some() && guard.pending_resolves.insert(key.clone())
        };
        if should_queue
            && let Some(tx) = &self.resolve_tx
            && tx
                .try_send((provider_id.map(str::to_owned), wire_provider))
                .is_err()
        {
            self.state
                .lock()
                .expect("ai_agents bridge lock")
                .pending_resolves
                .remove(&key);
        }
        None
    }

    pub(crate) fn claim_notifications(
        &self,
        keys: Vec<NotificationKey>,
    ) -> Option<Result<Vec<NotificationKey>>> {
        let client = self
            .state
            .lock()
            .expect("ai_agents bridge lock")
            .client
            .clone()?;
        let result = client
            .call_service_json::<_, ClaimNotificationsResponse>(
                AI_AGENTS_SERVICE_ID,
                "claim_notifications",
                &ClaimNotificationsRequest { keys },
            )
            .map(|resp| resp.claimed)
            .map_err(anyhow::Error::from);
        Some(result)
    }
}

fn cache_snapshot_providers(state: &mut AiAgentsBridgeState, snapshot: &AgentSnapshot) {
    for agent in &snapshot.agents {
        let name = agent.provider_display_name.trim();
        if !name.is_empty() {
            state.provider_names.insert(
                provider_cache_key(Some(&agent.provider_id), 0),
                Some(name.to_owned()),
            );
        }
    }
    for att in &snapshot.attention {
        let name = att.provider_display_name.trim();
        if !name.is_empty() {
            state.provider_names.insert(
                provider_cache_key(Some(&att.provider_id), 0),
                Some(name.to_owned()),
            );
        }
    }
    state.snapshot = Some(snapshot.clone());
}

fn run_provider_resolver(
    rx: mpsc::Receiver<(Option<String>, i32)>,
    state: Arc<Mutex<AiAgentsBridgeState>>,
    signal: UiSignal,
) {
    while let Ok((provider_id, wire_provider)) = rx.recv() {
        let key = provider_cache_key(provider_id.as_deref(), wire_provider);
        let client = {
            let guard = state.lock().expect("ai_agents bridge lock");
            if guard.provider_names.contains_key(&key) {
                drop(guard);
                state
                    .lock()
                    .expect("ai_agents bridge lock")
                    .pending_resolves
                    .remove(&key);
                continue;
            }
            guard.client.clone()
        };
        let resolved = client.and_then(|client| {
            client
                .call_service_json::<_, ResolvedProviderMetadata>(
                    AI_AGENTS_SERVICE_ID,
                    "resolve_provider",
                    &ResolveProviderRequest {
                        provider_id,
                        wire_provider: Some(wire_provider),
                    },
                )
                .ok()
                .map(|meta| meta.display_name.trim().to_owned())
                .filter(|name| !name.is_empty())
        });
        {
            let mut guard = state.lock().expect("ai_agents bridge lock");
            guard.pending_resolves.remove(&key);
            if guard.client.is_some() {
                guard.provider_names.insert(key, resolved);
            }
        }
        signal.notify();
    }
}

fn sleep_until_quit(signal: &UiSignal, total: Duration) -> bool {
    let step = Duration::from_millis(100);
    let mut elapsed = Duration::ZERO;
    while elapsed < total {
        if signal.quitting() {
            return true;
        }
        let chunk = step.min(total - elapsed);
        std::thread::sleep(chunk);
        elapsed += chunk;
    }
    signal.quitting()
}

enum BridgeEventOutcome {
    Updated(AgentSnapshot),
    Disconnected,
    Retired,
}

fn run_bridge_loop(
    extension_runtime_dir: &Path,
    state: Arc<Mutex<AiAgentsBridgeState>>,
    signal: UiSignal,
    quit_on_retire: bool,
    snapshot_tx: Option<watch::Sender<Option<AgentSnapshot>>>,
) {
    let mut backoff = Duration::from_millis(200);
    while !signal.quitting() {
        let mut retired = false;
        match connect_bridge_session(extension_runtime_dir) {
            Ok((client, events, initial_snapshot)) => {
                backoff = Duration::from_millis(200);
                {
                    let mut guard = state.lock().expect("ai_agents bridge lock");
                    guard.client = Some(client.clone());
                    guard.pending_resolves.clear();
                    guard.provider_names.retain(|_, v| v.is_some());
                    if let Some(snapshot) = initial_snapshot.as_ref() {
                        cache_snapshot_providers(&mut guard, snapshot);
                    }
                }
                if let Some(snapshot) = initial_snapshot
                    && let Some(tx) = &snapshot_tx
                {
                    tx.send_replace(Some(snapshot));
                }
                signal.notify();

                while !signal.quitting() {
                    match next_bridge_event(&client, &events, &signal) {
                        Ok(BridgeEventOutcome::Updated(snapshot)) => {
                            {
                                let mut guard = state.lock().expect("ai_agents bridge lock");
                                cache_snapshot_providers(&mut guard, &snapshot);
                            }
                            if let Some(tx) = &snapshot_tx {
                                tx.send_replace(Some(snapshot));
                            }
                            signal.notify();
                        }
                        Ok(BridgeEventOutcome::Disconnected) => break,
                        Ok(BridgeEventOutcome::Retired) => {
                            if quit_on_retire {
                                signal.quit();
                            }
                            retired = true;
                            break;
                        }
                        Err(err) => {
                            eprintln!("corvid-agent-deck: ai.agents.v1 event error: {err:#}");
                            break;
                        }
                    }
                }
                {
                    let mut guard = state.lock().expect("ai_agents bridge lock");
                    guard.client = None;
                }
            }
            Err(err) => {
                eprintln!(
                    "corvid-agent-deck: ExtensionHost connection unavailable, retrying: {err:#}"
                );
            }
        }
        if retired && quit_on_retire {
            break;
        }
        if sleep_until_quit(&signal, backoff) {
            break;
        }
        backoff = (backoff * 2).min(Duration::from_secs(10));
    }
}

fn connect_bridge_session(
    extension_runtime_dir: &Path,
) -> Result<(HostClient, HostEventReceiver, Option<AgentSnapshot>)> {
    let (client, events) = HostClient::connect(
        extension_runtime_dir,
        "corvid.agent-deck",
        env!("CARGO_PKG_VERSION"),
        AGENT_DECK_PERMISSIONS,
    )?;
    client.subscribe_service(AI_AGENTS_SERVICE_ID, &[TOPIC_AGENTS_UPDATED])?;
    let initial = client
        .call_service_json::<_, AgentSnapshot>(AI_AGENTS_SERVICE_ID, "get_snapshot", &())
        .ok();
    Ok((client, events, initial))
}

fn next_bridge_event(
    client: &HostClient,
    events: &HostEventReceiver,
    signal: &UiSignal,
) -> Result<BridgeEventOutcome> {
    while let Some(event) = events.next() {
        match event {
            HostEvent::ServiceEvent(ev)
                if ev.service_id == AI_AGENTS_SERVICE_ID && ev.topic == TOPIC_AGENTS_UPDATED =>
            {
                let snapshot: AgentSnapshot = serde_json::from_slice(&ev.payload_json)?;
                return Ok(BridgeEventOutcome::Updated(snapshot));
            }
            HostEvent::ServiceProviderChanged {
                service_id,
                available: true,
                ..
            } if service_id == AI_AGENTS_SERVICE_ID => {
                let snapshot: AgentSnapshot =
                    client.call_service_json(AI_AGENTS_SERVICE_ID, "get_snapshot", &())?;
                return Ok(BridgeEventOutcome::Updated(snapshot));
            }
            HostEvent::ActionInvoked { action_id } if action_id == "open_surface" => {
                signal.open();
            }
            HostEvent::OpenSurface { .. } => {
                signal.open();
            }
            HostEvent::Retire { .. } => return Ok(BridgeEventOutcome::Retired),
            _ => {}
        }
    }
    Ok(BridgeEventOutcome::Disconnected)
}

#[cfg(test)]
pub(crate) struct AiAgentsSession {
    client: HostClient,
    events: HostEventReceiver,
    snapshot: AgentSnapshot,
}

#[cfg(test)]
impl AiAgentsSession {
    pub(crate) fn connect(extension_runtime_dir: &Path) -> Result<Self> {
        let (client, events) = HostClient::connect(
            extension_runtime_dir,
            "corvid.agent-deck",
            env!("CARGO_PKG_VERSION"),
            AGENT_DECK_PERMISSIONS,
        )?;
        client.subscribe_service(AI_AGENTS_SERVICE_ID, &[TOPIC_AGENTS_UPDATED])?;
        let snapshot: AgentSnapshot =
            client.call_service_json(AI_AGENTS_SERVICE_ID, "get_snapshot", &())?;
        Ok(Self {
            client,
            events,
            snapshot,
        })
    }

    fn handle_event(&mut self, event: HostEvent) -> Result<Option<bool>> {
        match event {
            HostEvent::ServiceEvent(ev)
                if ev.service_id == AI_AGENTS_SERVICE_ID && ev.topic == TOPIC_AGENTS_UPDATED =>
            {
                self.snapshot = serde_json::from_slice(&ev.payload_json)?;
                Ok(Some(true))
            }
            HostEvent::ServiceProviderChanged {
                service_id,
                available: true,
                ..
            } if service_id == AI_AGENTS_SERVICE_ID => {
                let snapshot =
                    self.client
                        .call_service_json(AI_AGENTS_SERVICE_ID, "get_snapshot", &())?;
                self.snapshot = snapshot;
                Ok(Some(true))
            }
            HostEvent::Retire { .. } => Ok(Some(false)),
            _ => Ok(None),
        }
    }

    #[cfg(test)]
    pub(crate) fn next_event_within(&mut self, timeout: Duration) -> Result<bool> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Some(event) = self.events.try_next() {
                if let Some(res) = self.handle_event(event)? {
                    return Ok(res);
                }
                continue;
            }
            if std::time::Instant::now() >= deadline {
                anyhow::bail!("timed out after {timeout:?} waiting for ai.agents.v1 event");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> &AgentSnapshot {
        &self.snapshot
    }

    #[cfg(test)]
    pub(crate) fn pin_agent(&self, key: AgentKey) -> Result<bool> {
        let resp: serde_json::Value = self.client.call_service_json(
            AI_AGENTS_SERVICE_ID,
            "pin_agent",
            &PinAgentRequest { key },
        )?;
        Ok(resp["changed"].as_bool().unwrap_or(false))
    }

    #[cfg(test)]
    pub(crate) fn unpin_agent(&self, key: AgentKey) -> Result<bool> {
        let resp: serde_json::Value = self.client.call_service_json(
            AI_AGENTS_SERVICE_ID,
            "unpin_agent",
            &PinAgentRequest { key },
        )?;
        Ok(resp["changed"].as_bool().unwrap_or(false))
    }

    #[cfg(test)]
    pub(crate) fn claim_notifications(
        &self,
        keys: Vec<NotificationKey>,
    ) -> Result<Vec<NotificationKey>> {
        let resp: ClaimNotificationsResponse = self.client.call_service_json(
            AI_AGENTS_SERVICE_ID,
            "claim_notifications",
            &ClaimNotificationsRequest { keys },
        )?;
        Ok(resp.claimed)
    }

    #[cfg(test)]
    pub(crate) fn resolve_provider(
        &self,
        provider_id: Option<String>,
        wire_provider: Option<i32>,
    ) -> Result<ResolvedProviderMetadata> {
        Ok(self.client.call_service_json(
            AI_AGENTS_SERVICE_ID,
            "resolve_provider",
            &ResolveProviderRequest {
                provider_id,
                wire_provider,
            },
        )?)
    }

    #[cfg(test)]
    pub(crate) fn presented_runs(&self) -> Vec<PresentedRun> {
        self.snapshot
            .agents
            .iter()
            .map(|agent| PresentedRun {
                key: Some(PresentedRunKey {
                    host_id: agent.key.host_id.to_string(),
                    remote_epoch: agent.key.epoch.to_string(),
                    agent_run_id: agent.key.agent_run_id.to_string(),
                }),
                availability: match agent.availability {
                    NormalizedAvailability::Available => RunAvailability::Available as i32,
                    NormalizedAvailability::Historical => RunAvailability::Historical as i32,
                    NormalizedAvailability::Offline => RunAvailability::Offline as i32,
                    NormalizedAvailability::CheckNeeded => RunAvailability::CheckNeeded as i32,
                },
                last_badge: to_wire_badge(agent.badge) as i32,
                provider: 4,
                provider_id: Some(agent.provider_id.clone()),
                confidence: EvidenceConfidence::Confirmed as i32,
                collection: AgentCollection::Healthy as i32,
                pending_requests: agent.pending_requests,
                unverified_requests: agent.unverified_requests,
                unseen_attention: agent.unseen_attention,
                latest_unseen_attention_id: agent.latest_unseen_attention_id.clone(),
                last_response_unix_ms: agent.response_observed_unix_ms,
                last_observed_unix_ms: agent.last_observed_unix_ms,
                session_title: agent.session_title.clone(),
                ..Default::default()
            })
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn presented_attention(&self) -> Vec<PresentedAttention> {
        self.snapshot
            .attention
            .iter()
            .map(|att| PresentedAttention {
                run: Some(PresentedRunKey {
                    host_id: att.key.host_id.to_string(),
                    remote_epoch: att.key.epoch.to_string(),
                    agent_run_id: att.key.agent_run_id.to_string(),
                }),
                attention_id: att.key.attention_id.clone(),
                reason: match att.reason {
                    AttentionReason::Unknown => WireAttentionReason::Unspecified as i32,
                    AttentionReason::Input => WireAttentionReason::Input as i32,
                    AttentionReason::Response => WireAttentionReason::Response as i32,
                    AttentionReason::Failure => WireAttentionReason::Failure as i32,
                },
                created_unix_ms: att.created_unix_ms,
                provider: 4,
                provider_id: Some(att.provider_id.clone()),
                request_status: None,
                request_kind: None,
                session_title: att.session_title.clone(),
            })
            .collect()
    }
}

#[cfg(test)]
fn to_wire_badge(badge: AgentBadge) -> WireAgentBadge {
    match badge {
        AgentBadge::Unknown => WireAgentBadge::Unspecified,
        AgentBadge::Ended => WireAgentBadge::Ended,
        AgentBadge::NeedsInput => WireAgentBadge::NeedsInput,
        AgentBadge::Working => WireAgentBadge::Working,
        AgentBadge::Ready => WireAgentBadge::Ready,
        AgentBadge::ResponseObserved => WireAgentBadge::ResponseObserved,
        AgentBadge::Interrupted => WireAgentBadge::Interrupted,
        AgentBadge::Error => WireAgentBadge::Error,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use corvid_ai_agents::{REQUIRED_PERMISSIONS, run_with_client_and_hub};
    use corvid_extension_host::{
        ExtensionHostEvent, ExtensionRegistry, ExtensionServer, discover_in_dirs,
    };
    use corvid_hub::{
        HostConnectionState, HostSnapshot, HubAgentKey, HubAgentRecord, HubAttentionKey,
        HubAttentionRecord, HubServer, UnavailableActions,
    };
    use uuid::Uuid;

    use super::*;

    #[test]
    fn agent_deck_consumes_ai_agents_v1_via_service_bus_and_survives_reload() {
        let dir = tempfile::tempdir().unwrap();
        let hub_dir = dir.path().join("hub");
        let ext_dir = dir.path().join("ext");
        let plugins_dir = dir.path().join("plugins");
        let providers_dir = dir.path().join("providers");
        std::fs::create_dir_all(plugins_dir.join("ai-agents")).unwrap();
        std::fs::create_dir_all(plugins_dir.join("agent-deck")).unwrap();
        std::fs::create_dir_all(&providers_dir).unwrap();

        std::fs::write(
            plugins_dir.join("ai-agents/plugin.json"),
            include_str!("../../../ai-agents/plugin.json"),
        )
        .unwrap();
        std::fs::write(
            plugins_dir.join("agent-deck/plugin.json"),
            include_str!("../../plugin.json"),
        )
        .unwrap();
        std::fs::write(
            providers_dir.join("aider.json"),
            r#"{
                "id": "aider",
                "display_name": "Aider",
                "osc_app_names": ["aider"],
                "command_names": ["aider"],
                "launchable": true
            }"#,
        )
        .unwrap();

        let (hub_server, hub_handle) = HubServer::new(
            &hub_dir,
            Uuid::new_v4(),
            Uuid::new_v4(),
            Arc::new(UnavailableActions),
        )
        .unwrap();
        let (hub_stop_tx, hub_stop_rx) = async_channel::bounded(1);
        let (hub_ready_tx, hub_ready_rx) = async_channel::bounded(1);
        let hub_thread = std::thread::spawn(move || {
            compio::runtime::Runtime::new()
                .unwrap()
                .block_on(hub_server.run(hub_stop_rx, Some(hub_ready_tx)))
        });
        hub_ready_rx.recv_blocking().unwrap();

        let host_a = Uuid::new_v4();
        let epoch_a = Uuid::new_v4();
        let run_a = Uuid::new_v4();
        let key_a = HubAgentKey {
            host_id: host_a,
            epoch: epoch_a,
            agent_run_id: run_a,
        };
        let agent_a = HubAgentRecord {
            key: key_a,
            terminal_id: Uuid::new_v4(),
            workspace_id: Uuid::new_v4(),
            tab_id: Uuid::new_v4(),
            pane_id: Uuid::new_v4(),
            provider: 4,
            provider_id: Some("aider".to_owned()),
            badge: 3,
            pending_requests: 1,
            unverified_requests: 0,
            terminal_available: true,
            session_title: Some("Aider".to_owned()),
            program_status: None,
            program_resume: None,
            last_observed_unix_ms: Some(1_000_000),
            response_observed_unix_ms: None,
        };
        let att_a = HubAttentionRecord {
            key: HubAttentionKey {
                host_id: host_a,
                epoch: epoch_a,
                agent_run_id: run_a,
                attention_id: "att-1".to_owned(),
            },
            reason: 1,
            created_unix_ms: 1_000_000,
            provider: 4,
            provider_id: Some("aider".to_owned()),
            session_title: Some("Aider".to_owned()),
            acknowledged: false,
        };
        hub_handle.upsert_host_snapshot(
            host_a,
            "alpha".to_owned(),
            HostSnapshot {
                epoch: epoch_a,
                sequence: 1,
                agents: BTreeMap::from([(key_a, agent_a)]),
                attention: BTreeMap::from([(att_a.key.clone(), att_a)]),
                terminals: BTreeMap::new(),
            },
        );

        let registry = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
        let (ext_server, ext_handle, ext_events) =
            ExtensionServer::new(&ext_dir, registry, Uuid::new_v4(), Uuid::new_v4()).unwrap();
        let (ext_stop_tx, ext_stop_rx) = async_channel::bounded(1);
        let (ext_ready_tx, ext_ready_rx) = async_channel::bounded(1);
        let ext_thread = std::thread::spawn(move || {
            compio::runtime::Runtime::new()
                .unwrap()
                .block_on(ext_server.run(ext_stop_rx, Some(ext_ready_tx)))
        });
        ext_ready_rx.recv_blocking().unwrap();

        let (ai_client, ai_events) = HostClient::connect(
            &ext_dir,
            "corvid.ai-agents",
            env!("CARGO_PKG_VERSION"),
            REQUIRED_PERMISSIONS,
        )
        .unwrap();
        let providers_clone = providers_dir.clone();
        let hub_clone = hub_dir.clone();
        let ai_thread = std::thread::spawn(move || {
            run_with_client_and_hub(ai_client, ai_events, Some(providers_clone), Some(hub_clone))
                .unwrap();
        });

        loop {
            if matches!(
                ext_events.recv_blocking().unwrap(),
                ExtensionHostEvent::PluginConnected { ref plugin_id, .. } if plugin_id == "corvid.ai-agents"
            ) {
                break;
            }
        }

        let connect_deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut session = loop {
            match AiAgentsSession::connect(&ext_dir) {
                Ok(session) => break session,
                Err(_) if std::time::Instant::now() < connect_deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(err) => panic!("AiAgentsSession::connect failed: {err:#}"),
            }
        };
        assert_eq!(session.snapshot().agents.len(), 1);
        assert_eq!(session.snapshot().agents[0].provider_display_name, "Aider");
        assert_eq!(session.snapshot().agents[0].unseen_attention, 1);
        assert_eq!(session.presented_runs().len(), 1);
        assert_eq!(session.presented_attention().len(), 1);

        // Live Hub update streams through corvid.ai-agents -> agents.updated.
        let host_b = Uuid::new_v4();
        let epoch_b = Uuid::new_v4();
        let run_b = Uuid::new_v4();
        let key_b = HubAgentKey {
            host_id: host_b,
            epoch: epoch_b,
            agent_run_id: run_b,
        };
        hub_handle.upsert_host_snapshot(
            host_b,
            "beta".to_owned(),
            HostSnapshot {
                epoch: epoch_b,
                sequence: 1,
                agents: BTreeMap::from([(
                    key_b,
                    HubAgentRecord {
                        key: key_b,
                        terminal_id: Uuid::new_v4(),
                        workspace_id: Uuid::new_v4(),
                        tab_id: Uuid::new_v4(),
                        pane_id: Uuid::new_v4(),
                        provider: 1,
                        provider_id: Some("claude".to_owned()),
                        badge: 4,
                        pending_requests: 0,
                        unverified_requests: 0,
                        terminal_available: true,
                        session_title: Some("Claude".to_owned()),
                        program_status: None,
                        program_resume: None,
                        last_observed_unix_ms: Some(1_000_000),
                        response_observed_unix_ms: None,
                    },
                )]),
                attention: BTreeMap::new(),
                terminals: BTreeMap::new(),
            },
        );
        while session.snapshot().hosts.len() < 2 || session.snapshot().agents.len() < 2 {
            assert!(
                session
                    .next_event_within(Duration::from_secs(15))
                    .expect("host B agents.updated event")
            );
        }

        // Pinning agent B moves it to index 0; unpinning succeeds cleanly.
        assert!(session.pin_agent(key_b.into()).unwrap());
        while session.snapshot().agents[0].key != key_b.into() {
            assert!(
                session
                    .next_event_within(Duration::from_secs(15))
                    .expect("pin agents.updated event")
            );
        }
        assert!(session.unpin_agent(key_b.into()).unwrap());
        while session.snapshot().agents[0].key != key_a.into() {
            assert!(
                session
                    .next_event_within(Duration::from_secs(15))
                    .expect("unpin agents.updated event")
            );
        }

        // Claiming notifications deduplicates across calls.
        let nkey = NotificationKey {
            host_id: host_a,
            epoch: epoch_a,
            agent_run_id: run_a,
            attention_id: "att-1".to_owned(),
        };
        assert_eq!(
            session.claim_notifications(vec![nkey.clone()]).unwrap(),
            vec![nkey.clone()]
        );
        assert!(session.claim_notifications(vec![nkey]).unwrap().is_empty());

        // Provider resolution RPC works for builtin and custom providers.
        let meta = session
            .resolve_provider(Some("aider".into()), None)
            .unwrap();
        assert_eq!(meta.display_name, "Aider");
        assert!(meta.known);

        // Retire corvid.ai-agents and reconnect it; Agent Deck resynchronizes via ServiceProviderChanged.
        ext_handle.retire_plugin("corvid.ai-agents", None).unwrap();
        ai_thread.join().unwrap();

        let (ai_client_2, ai_events_2) = HostClient::connect(
            &ext_dir,
            "corvid.ai-agents",
            env!("CARGO_PKG_VERSION"),
            REQUIRED_PERMISSIONS,
        )
        .unwrap();
        let ai_thread_2 = std::thread::spawn(move || {
            let _ = run_with_client_and_hub(
                ai_client_2,
                ai_events_2,
                Some(providers_dir),
                Some(hub_dir),
            );
        });
        assert!(
            session
                .next_event_within(Duration::from_secs(15))
                .expect("reload ServiceProviderChanged resync")
        );
        assert_eq!(session.snapshot().agents.len(), 2);

        // Cleanup.
        let _ = hub_handle;
        ext_handle.retire_plugin("corvid.ai-agents", None).unwrap();
        ai_thread_2.join().unwrap();
        drop(session);
        drop(ext_stop_tx);
        ext_thread.join().unwrap().unwrap();
        drop(hub_stop_tx);
        hub_thread.join().unwrap().unwrap();
        let _ = HostConnectionState::Ready;
    }

    #[test]
    fn bridge_connects_in_background_and_handles_disconnected_fallback() {
        let disconnected = AiAgentsBridge::disconnected();
        assert!(!disconnected.is_connected());
        assert!(disconnected.snapshot().is_none());
        assert!(
            disconnected
                .provider_display_name(Some("aider"), 4)
                .is_none()
        );
        assert!(disconnected.claim_notifications(Vec::new()).is_none());

        let dir = tempfile::tempdir().unwrap();
        let hub_dir = dir.path().join("hub");
        let ext_dir = dir.path().join("ext");
        let plugins_dir = dir.path().join("plugins");
        let providers_dir = dir.path().join("providers");
        std::fs::create_dir_all(plugins_dir.join("ai-agents")).unwrap();
        std::fs::create_dir_all(plugins_dir.join("agent-deck")).unwrap();
        std::fs::create_dir_all(&providers_dir).unwrap();
        std::fs::write(
            plugins_dir.join("ai-agents/plugin.json"),
            include_str!("../../../ai-agents/plugin.json"),
        )
        .unwrap();
        std::fs::write(
            plugins_dir.join("agent-deck/plugin.json"),
            include_str!("../../plugin.json"),
        )
        .unwrap();
        std::fs::write(
            providers_dir.join("aider.json"),
            r#"{
                "id": "aider",
                "display_name": "Aider",
                "osc_app_names": ["aider"],
                "command_names": ["aider"],
                "launchable": true
            }"#,
        )
        .unwrap();

        let (hub_server, _hub_handle) = HubServer::new(
            &hub_dir,
            Uuid::new_v4(),
            Uuid::new_v4(),
            Arc::new(UnavailableActions),
        )
        .unwrap();
        let (hub_stop_tx, hub_stop_rx) = async_channel::bounded(1);
        let (hub_ready_tx, hub_ready_rx) = async_channel::bounded(1);
        let hub_thread = std::thread::spawn(move || {
            compio::runtime::Runtime::new()
                .unwrap()
                .block_on(hub_server.run(hub_stop_rx, Some(hub_ready_tx)))
        });
        hub_ready_rx.recv_blocking().unwrap();

        let registry = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
        let (ext_server, ext_handle, ext_events) =
            ExtensionServer::new(&ext_dir, registry, Uuid::new_v4(), Uuid::new_v4()).unwrap();
        let (ext_stop_tx, ext_stop_rx) = async_channel::bounded(1);
        let (ext_ready_tx, ext_ready_rx) = async_channel::bounded(1);
        let ext_thread = std::thread::spawn(move || {
            compio::runtime::Runtime::new()
                .unwrap()
                .block_on(ext_server.run(ext_stop_rx, Some(ext_ready_tx)))
        });
        ext_ready_rx.recv_blocking().unwrap();

        let (ai_client, ai_events) = HostClient::connect(
            &ext_dir,
            "corvid.ai-agents",
            env!("CARGO_PKG_VERSION"),
            REQUIRED_PERMISSIONS,
        )
        .unwrap();
        let ai_thread = std::thread::spawn(move || {
            run_with_client_and_hub(ai_client, ai_events, Some(providers_dir), Some(hub_dir))
                .unwrap();
        });
        loop {
            if matches!(
                ext_events.recv_blocking().unwrap(),
                ExtensionHostEvent::PluginConnected { ref plugin_id, .. } if plugin_id == "corvid.ai-agents"
            ) {
                break;
            }
        }

        let signal = UiSignal::default();
        let bridge = AiAgentsBridge::connect_background(Some(ext_dir), signal.clone());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !bridge.is_connected() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(bridge.is_connected());
        // First call is non-blocking and triggers background resolution.
        let _ = bridge.provider_display_name(Some("aider"), 4);
        let resolve_deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut resolved = None;
        while std::time::Instant::now() < resolve_deadline {
            resolved = bridge.provider_display_name(Some("aider"), 4);
            if resolved.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(resolved.as_deref(), Some("Aider"));

        let nkey = NotificationKey {
            host_id: Uuid::new_v4(),
            epoch: Uuid::new_v4(),
            agent_run_id: Uuid::new_v4(),
            attention_id: "att-bridge".to_owned(),
        };
        assert_eq!(
            bridge
                .claim_notifications(vec![nkey.clone()])
                .unwrap()
                .unwrap(),
            vec![nkey.clone()]
        );
        assert!(
            bridge
                .claim_notifications(vec![nkey])
                .unwrap()
                .unwrap()
                .is_empty()
        );

        ext_handle.retire_plugin("corvid.ai-agents", None).unwrap();
        ai_thread.join().unwrap();
        signal.quit();
        drop(ext_stop_tx);
        ext_thread.join().unwrap().unwrap();
        drop(hub_stop_tx);
        hub_thread.join().unwrap().unwrap();
    }

    struct RecordingHubActions {
        acked_tx: std::sync::mpsc::Sender<HubAttentionKey>,
    }

    impl corvid_hub::HubActionHandler for RecordingHubActions {
        fn focus_agent(&self, _key: HubAgentKey) -> std::result::Result<(), (String, String)> {
            Ok(())
        }

        fn acknowledge_attention(
            &self,
            key: HubAttentionKey,
        ) -> std::result::Result<(), (String, String)> {
            self.acked_tx
                .send(key)
                .map_err(|_| ("Internal".to_owned(), "channel closed".to_owned()))
        }
    }

    #[test]
    fn sdk_catalog_projects_snapshots_routes_focus_pins_acknowledges_and_honors_retire() {
        let dir = tempfile::tempdir().unwrap();
        let hub_dir = dir.path().join("hub");
        let ext_dir = dir.path().join("ext");
        let plugins_dir = dir.path().join("plugins");
        let providers_dir = dir.path().join("providers");
        std::fs::create_dir_all(plugins_dir.join("ai-agents")).unwrap();
        std::fs::create_dir_all(plugins_dir.join("agent-deck")).unwrap();
        std::fs::create_dir_all(&providers_dir).unwrap();

        std::fs::write(
            plugins_dir.join("ai-agents/plugin.json"),
            include_str!("../../../ai-agents/plugin.json"),
        )
        .unwrap();
        std::fs::write(
            plugins_dir.join("agent-deck/plugin.json"),
            include_str!("../../plugin.json"),
        )
        .unwrap();
        std::fs::write(
            providers_dir.join("aider.json"),
            r#"{
                "id": "aider",
                "display_name": "Aider",
                "osc_app_names": ["aider"],
                "command_names": ["aider"],
                "launchable": true
            }"#,
        )
        .unwrap();

        let (acked_tx, acked_rx) = std::sync::mpsc::channel();
        let hub_id = Uuid::new_v4();
        let hub_epoch = Uuid::new_v4();
        let (hub_server, hub_handle) = HubServer::new(
            &hub_dir,
            hub_id,
            hub_epoch,
            Arc::new(RecordingHubActions {
                acked_tx: acked_tx.clone(),
            }),
        )
        .unwrap();
        let (hub_stop_tx, hub_stop_rx) = async_channel::bounded(1);
        let (hub_ready_tx, hub_ready_rx) = async_channel::bounded(1);
        let hub_thread = std::thread::spawn(move || {
            compio::runtime::Runtime::new()
                .unwrap()
                .block_on(hub_server.run(hub_stop_rx, Some(hub_ready_tx)))
        });
        hub_ready_rx.recv_blocking().unwrap();

        let host_a = Uuid::new_v4();
        let epoch_a = Uuid::new_v4();
        let run_a = Uuid::new_v4();
        let pane_a = Uuid::new_v4();
        let att_uuid = Uuid::new_v4().to_string();
        let key_a = HubAgentKey {
            host_id: host_a,
            epoch: epoch_a,
            agent_run_id: run_a,
        };
        let agent_a = HubAgentRecord {
            key: key_a,
            terminal_id: Uuid::new_v4(),
            workspace_id: Uuid::new_v4(),
            tab_id: Uuid::new_v4(),
            pane_id: pane_a,
            provider: 4,
            provider_id: Some("aider".to_owned()),
            badge: 3,
            pending_requests: 1,
            unverified_requests: 0,
            terminal_available: true,
            session_title: Some("Aider SDK Session".to_owned()),
            program_status: None,
            program_resume: None,
            last_observed_unix_ms: Some(1_000_000),
            response_observed_unix_ms: None,
        };
        let att_a = HubAttentionRecord {
            key: HubAttentionKey {
                host_id: host_a,
                epoch: epoch_a,
                agent_run_id: run_a,
                attention_id: att_uuid.clone(),
            },
            reason: 1,
            created_unix_ms: 1_000_000,
            provider: 4,
            provider_id: Some("aider".to_owned()),
            session_title: Some("Aider SDK Session".to_owned()),
            acknowledged: false,
        };
        hub_handle.upsert_host_snapshot(
            host_a,
            "alpha".to_owned(),
            HostSnapshot {
                epoch: epoch_a,
                sequence: 1,
                agents: BTreeMap::from([(key_a, agent_a)]),
                attention: BTreeMap::from([(att_a.key.clone(), att_a)]),
                terminals: BTreeMap::new(),
            },
        );

        let registry = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
        let (ext_server, ext_handle, ext_events) =
            ExtensionServer::new(&ext_dir, registry, Uuid::new_v4(), Uuid::new_v4()).unwrap();
        ext_handle.set_hub(
            hub_handle.clone(),
            Arc::new(RecordingHubActions {
                acked_tx: acked_tx.clone(),
            }),
        );

        let (ext_stop_tx, ext_stop_rx) = async_channel::bounded(1);
        let (ext_ready_tx, ext_ready_rx) = async_channel::bounded(1);
        let ext_thread = std::thread::spawn(move || {
            compio::runtime::Runtime::new()
                .unwrap()
                .block_on(ext_server.run(ext_stop_rx, Some(ext_ready_tx)))
        });
        ext_ready_rx.recv_blocking().unwrap();

        let (ai_client, ai_events) = HostClient::connect(
            &ext_dir,
            "corvid.ai-agents",
            env!("CARGO_PKG_VERSION"),
            REQUIRED_PERMISSIONS,
        )
        .unwrap();
        let ai_thread = std::thread::spawn(move || {
            run_with_client_and_hub(ai_client, ai_events, Some(providers_dir), Some(hub_dir))
                .unwrap();
        });
        loop {
            if matches!(
                ext_events.recv_blocking().unwrap(),
                ExtensionHostEvent::PluginConnected { ref plugin_id, .. } if plugin_id == "corvid.ai-agents"
            ) {
                break;
            }
        }

        let signal = UiSignal::default();
        let (ai_agents, snapshots) = AiAgentsBridge::connect_sdk(ext_dir, signal.clone());
        let (updates, _update_rx) = corvid_async::mpsc::channel(32);
        let catalog = crate::runtime::catalog::Catalog::start_sdk(
            ai_agents.clone(),
            snapshots,
            signal.clone(),
            updates,
        )
        .unwrap();

        // 1. Initial AgentSnapshot propagates into Catalog.views.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let snapshot = loop {
            if let Some(snap) = catalog
                .views
                .borrow()
                .hosts
                .get(&host_a)
                .and_then(|h| h.pages.first())
                .cloned()
                && snap.data.slots[0].run.is_some()
            {
                break snap;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for projected SDK snapshot"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        let run = snapshot.data.slots[0].run.as_ref().unwrap();
        assert_eq!(run.session_title.as_deref(), Some("Aider SDK Session"));
        assert_eq!(
            ai_agents.provider_display_name(Some("aider"), 4).as_deref(),
            Some("Aider")
        );

        // 2. Catalog::focus delivers ExtensionHostEvent::FocusRequested with exact pane_id.
        let focus_id = Uuid::new_v4();
        assert!(catalog.focus(focus_id, snapshot.clone(), run.key.clone().unwrap(), true,));
        let focus_deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(comp) = catalog.try_completion() {
                assert_eq!(comp.id, focus_id);
                assert!(!comp.failed, "focus completion failed: {}", comp.message);
                break;
            }
            assert!(std::time::Instant::now() < focus_deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        loop {
            if let Ok(ExtensionHostEvent::FocusRequested {
                plugin_id,
                host_id,
                remote_epoch,
                agent_run_id,
                pane_id,
            }) = ext_events.try_recv()
            {
                assert_eq!(plugin_id, "corvid.agent-deck");
                assert_eq!(host_id, host_a);
                assert_eq!(remote_epoch, epoch_a);
                assert_eq!(agent_run_id, Some(run_a));
                assert_eq!(pane_id, Some(pane_a));
                break;
            }
            assert!(std::time::Instant::now() < focus_deadline);
            std::thread::sleep(Duration::from_millis(10));
        }

        // 3. Pin via Catalog::submit updates projected slot.pinned == true.
        let pin_id = Uuid::new_v4();
        let pin_body = snapshot.pin(&snapshot.data.slots[0]).unwrap();
        assert!(catalog.submit(pin_id, snapshot.clone(), pin_body));
        let pin_deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if catalog
                .views
                .borrow()
                .hosts
                .get(&host_a)
                .and_then(|h| h.pages.first())
                .is_some_and(|s| s.data.slots[0].pinned)
            {
                break;
            }
            assert!(std::time::Instant::now() < pin_deadline);
            std::thread::sleep(Duration::from_millis(20));
        }

        // 4. Acknowledge via Catalog::submit routes to HubActionHandler::acknowledge_attention.
        let ack_id = Uuid::new_v4();
        let ack_body = snapshot.acknowledge(run).unwrap();
        assert!(catalog.submit(ack_id, snapshot, ack_body));
        let acked = acked_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("hub acknowledge_attention event");
        assert_eq!(acked.host_id, host_a);
        assert_eq!(acked.epoch, epoch_a);
        assert_eq!(acked.agent_run_id, run_a);
        assert_eq!(acked.attention_id, att_uuid);

        // 5. invoke_or_queue_action("open_surface") triggers signal.take_presentation() == Open.
        let _ = signal.take_presentation();
        assert!(
            ext_handle
                .invoke_or_queue_action("corvid.agent-deck", "open_surface".to_owned())
                .unwrap()
        );
        let open_deadline = std::time::Instant::now() + Duration::from_secs(5);
        while signal.take_presentation() != Some(crate::app::signal::Presentation::Open) {
            assert!(std::time::Instant::now() < open_deadline);
            std::thread::sleep(Duration::from_millis(10));
        }

        // 6. retire_plugin triggers signal.quitting() == true.
        ext_handle.retire_plugin("corvid.agent-deck", None).unwrap();
        let retire_deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !signal.quitting() {
            assert!(std::time::Instant::now() < retire_deadline);
            std::thread::sleep(Duration::from_millis(10));
        }

        ext_handle.retire_plugin("corvid.ai-agents", None).unwrap();
        ai_thread.join().unwrap();
        drop(ext_stop_tx);
        ext_thread.join().unwrap().unwrap();
        drop(hub_stop_tx);
        hub_thread.join().unwrap().unwrap();
    }
}
