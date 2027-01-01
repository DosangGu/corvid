use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result};
use corvid_ai_agents::AI_AGENTS_SERVICE_ID;
use corvid_ai_agents::intelligence::{
    AcknowledgeAttentionRequest, AgentKey, AgentSnapshot, AttentionKey, PinAgentRequest,
    ResolveProviderRequest, ResolvedProviderMetadata, TOPIC_AGENTS_UPDATED,
};
use corvid_async::watch;
use corvid_plugin_sdk::{FocusTarget, HostClient, HostEvent, HostEventReceiver, PluginPermission};

use crate::app::signal::UiSignal;

pub(crate) const AGENT_DECK_PERMISSIONS: &[PluginPermission] = &[
    PluginPermission::ServiceConsume,
    PluginPermission::ActionFocus,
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

enum BridgeStateOp {
    #[cfg(test)]
    IsConnected(async_channel::Sender<bool>),
    #[cfg(test)]
    Snapshot(async_channel::Sender<Option<AgentSnapshot>>),
    Client(async_channel::Sender<Option<HostClient>>),
    CacheSnapshot(AgentSnapshot, async_channel::Sender<()>),
    LookupOrQueueResolve(String, async_channel::Sender<ResolveLookup>),
    RemovePendingResolve(String),
    BeginResolve(String, async_channel::Sender<Option<HostClient>>),
    FinishResolve {
        key: String,
        resolved: Option<String>,
    },
    SetConnected {
        client: HostClient,
        initial_snapshot: Option<AgentSnapshot>,
        reply: async_channel::Sender<()>,
    },
    ClearClient(async_channel::Sender<()>),
}

enum ResolveLookup {
    Cached(Option<String>),
    Queue,
    Skip,
}

#[derive(Clone)]
struct BridgeStateHandle {
    tx: async_channel::Sender<BridgeStateOp>,
}

impl BridgeStateHandle {
    fn spawn() -> Self {
        let (tx, rx) = async_channel::unbounded::<BridgeStateOp>();
        if let Err(err) = std::thread::Builder::new()
            .name("corvid-agent-deck-bridge-state".into())
            .spawn(move || run_state_actor(rx))
        {
            eprintln!("corvid-agent-deck: failed to start ai.agents.v1 state actor: {err}");
        }
        Self { tx }
    }

    fn call<R>(&self, build: impl FnOnce(async_channel::Sender<R>) -> BridgeStateOp) -> Option<R> {
        let (reply_tx, reply_rx) = async_channel::bounded(1);
        self.tx.try_send(build(reply_tx)).ok()?;
        reply_rx.recv_blocking().ok()
    }

    #[cfg(test)]
    fn is_connected(&self) -> bool {
        self.call(BridgeStateOp::IsConnected).unwrap_or(false)
    }

    #[cfg(test)]
    fn snapshot(&self) -> Option<AgentSnapshot> {
        self.call(BridgeStateOp::Snapshot).flatten()
    }

    fn client(&self) -> Option<HostClient> {
        self.call(BridgeStateOp::Client).flatten()
    }

    fn cache_snapshot(&self, snapshot: AgentSnapshot) {
        let _ = self.call(|reply| BridgeStateOp::CacheSnapshot(snapshot, reply));
    }

    fn lookup_or_queue_resolve(&self, key: String) -> ResolveLookup {
        self.call(|reply| BridgeStateOp::LookupOrQueueResolve(key, reply))
            .unwrap_or(ResolveLookup::Skip)
    }

    fn remove_pending_resolve(&self, key: String) {
        let _ = self.tx.try_send(BridgeStateOp::RemovePendingResolve(key));
    }

    fn begin_resolve(&self, key: String) -> Option<HostClient> {
        self.call(|reply| BridgeStateOp::BeginResolve(key, reply))
            .flatten()
    }

    fn finish_resolve(&self, key: String, resolved: Option<String>) {
        let _ = self
            .tx
            .try_send(BridgeStateOp::FinishResolve { key, resolved });
    }

    fn set_connected(&self, client: HostClient, initial_snapshot: Option<AgentSnapshot>) {
        let _ = self.call(|reply| BridgeStateOp::SetConnected {
            client,
            initial_snapshot,
            reply,
        });
    }

    fn clear_client(&self) {
        let _ = self.call(BridgeStateOp::ClearClient);
    }
}

fn run_state_actor(rx: async_channel::Receiver<BridgeStateOp>) {
    let mut state = AiAgentsBridgeState::default();
    while let Ok(op) = rx.recv_blocking() {
        match op {
            #[cfg(test)]
            BridgeStateOp::IsConnected(reply) => {
                let _ = reply.try_send(state.client.is_some());
            }
            #[cfg(test)]
            BridgeStateOp::Snapshot(reply) => {
                let _ = reply.try_send(state.snapshot.clone());
            }
            BridgeStateOp::Client(reply) => {
                let _ = reply.try_send(state.client.clone());
            }
            BridgeStateOp::CacheSnapshot(snapshot, reply) => {
                cache_snapshot_providers(&mut state, &snapshot);
                let _ = reply.try_send(());
            }
            BridgeStateOp::LookupOrQueueResolve(key, reply) => {
                let outcome = if let Some(cached) = state.provider_names.get(&key) {
                    ResolveLookup::Cached(cached.clone())
                } else if state.client.is_some() && state.pending_resolves.insert(key) {
                    ResolveLookup::Queue
                } else {
                    ResolveLookup::Skip
                };
                let _ = reply.try_send(outcome);
            }
            BridgeStateOp::RemovePendingResolve(key) => {
                state.pending_resolves.remove(&key);
            }
            BridgeStateOp::BeginResolve(key, reply) => {
                let client = if state.provider_names.contains_key(&key) {
                    state.pending_resolves.remove(&key);
                    None
                } else {
                    state.client.clone()
                };
                let _ = reply.try_send(client);
            }
            BridgeStateOp::FinishResolve { key, resolved } => {
                state.pending_resolves.remove(&key);
                if state.client.is_some() {
                    state.provider_names.insert(key, resolved);
                }
            }
            BridgeStateOp::SetConnected {
                client,
                initial_snapshot,
                reply,
            } => {
                state.client = Some(client);
                state.pending_resolves.clear();
                state.provider_names.retain(|_, v| v.is_some());
                if let Some(snapshot) = initial_snapshot.as_ref() {
                    cache_snapshot_providers(&mut state, snapshot);
                }
                let _ = reply.try_send(());
            }
            BridgeStateOp::ClearClient(reply) => {
                state.client = None;
                let _ = reply.try_send(());
            }
        }
    }
}

/// Live runtime bridge connecting `corvid-agent-deck` to `corvid.ai-agents` (`ai.agents.v1`)
/// and the ExtensionHost over `corvid-plugin-sdk`.
#[derive(Clone, Default)]
pub(crate) struct AiAgentsBridge {
    state: Option<BridgeStateHandle>,
    resolve_tx: Option<mpsc::SyncSender<String>>,
    snapshot_tx: Option<watch::Sender<Option<AgentSnapshot>>>,
}

impl AiAgentsBridge {
    #[cfg(test)]
    pub(crate) fn disconnected() -> Self {
        Self::default()
    }

    pub(crate) fn connect_sdk(
        extension_runtime_dir: PathBuf,
        signal: UiSignal,
    ) -> (Self, watch::Receiver<Option<AgentSnapshot>>) {
        let (snapshot_tx, snapshot_rx) = watch::channel(None);
        let bridge = Self::spawn_worker(extension_runtime_dir, signal, snapshot_tx);
        (bridge, snapshot_rx)
    }

    fn spawn_worker(
        extension_runtime_dir: PathBuf,
        signal: UiSignal,
        snapshot_tx: watch::Sender<Option<AgentSnapshot>>,
    ) -> Self {
        let (resolve_tx, resolve_rx) = mpsc::sync_channel::<String>(64);
        let state = BridgeStateHandle::spawn();
        let bridge = Self {
            state: Some(state.clone()),
            resolve_tx: Some(resolve_tx),
            snapshot_tx: Some(snapshot_tx.clone()),
        };
        let resolver_state = state.clone();
        let resolver_signal = signal.clone();
        if let Err(err) = std::thread::Builder::new()
            .name("corvid-agent-deck-ai-agents".into())
            .spawn(move || {
                run_bridge_loop(&extension_runtime_dir, state, signal, snapshot_tx);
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
            .as_ref()
            .is_some_and(BridgeStateHandle::is_connected)
    }

    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Option<AgentSnapshot> {
        self.state.as_ref().and_then(BridgeStateHandle::snapshot)
    }

    fn client(&self) -> Result<HostClient> {
        self.state
            .as_ref()
            .and_then(BridgeStateHandle::client)
            .context("ExtensionHost connection is unavailable")
    }

    #[cfg(any(target_os = "macos", windows))]
    pub(crate) fn host_pid(&self) -> Option<u32> {
        self.client().ok().and_then(|client| client.host_pid())
    }

    pub(crate) fn focus_target(&self, target: FocusTarget) -> Result<()> {
        Ok(self.client()?.focus_target(target)?)
    }

    pub(crate) fn acknowledge_attention(&self, key: AttentionKey) -> Result<()> {
        let _: serde_json::Value = self.client()?.call_service_json(
            AI_AGENTS_SERVICE_ID,
            "acknowledge_attention",
            &AcknowledgeAttentionRequest { key },
        )?;
        Ok(())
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
        if let Some(state) = &self.state {
            state.cache_snapshot(snapshot.clone());
        }
        if let Some(tx) = &self.snapshot_tx {
            tx.send_replace(Some(snapshot.clone()));
        }
        Ok(snapshot)
    }

    pub(crate) fn provider_display_name(&self, provider_id: Option<&str>) -> Option<String> {
        let state = self.state.as_ref()?;
        let key = provider_id
            .map(str::trim)
            .filter(|id| !id.is_empty())?
            .to_ascii_lowercase();
        let should_queue = match state.lookup_or_queue_resolve(key.clone()) {
            ResolveLookup::Cached(cached) => return cached,
            ResolveLookup::Queue => true,
            ResolveLookup::Skip => false,
        };
        if should_queue
            && let Some(tx) = &self.resolve_tx
            && tx.try_send(key.clone()).is_err()
        {
            state.remove_pending_resolve(key);
        }
        None
    }
}

fn cache_snapshot_providers(state: &mut AiAgentsBridgeState, snapshot: &AgentSnapshot) {
    for (provider_id, display_name) in snapshot
        .agents
        .iter()
        .map(|a| (a.provider_id.as_str(), a.provider_display_name.as_str()))
        .chain(
            snapshot
                .attention
                .iter()
                .map(|a| (a.provider_id.as_str(), a.provider_display_name.as_str())),
        )
    {
        let key = provider_id.trim().to_ascii_lowercase();
        let name = display_name.trim();
        if !key.is_empty() && !name.is_empty() {
            state.provider_names.insert(key, Some(name.to_owned()));
        }
    }
    state.snapshot = Some(snapshot.clone());
}

fn run_provider_resolver(rx: mpsc::Receiver<String>, state: BridgeStateHandle, signal: UiSignal) {
    while let Ok(provider_id) = rx.recv() {
        let key = provider_id.clone();
        let Some(client) = state.begin_resolve(key.clone()) else {
            state.remove_pending_resolve(key);
            continue;
        };
        let resolved = client
            .call_service_json::<_, ResolvedProviderMetadata>(
                AI_AGENTS_SERVICE_ID,
                "resolve_provider",
                &ResolveProviderRequest {
                    provider_id: Some(provider_id),
                },
            )
            .ok()
            .map(|meta| meta.display_name.trim().to_owned())
            .filter(|name| !name.is_empty());
        state.finish_resolve(key, resolved);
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
    state: BridgeStateHandle,
    signal: UiSignal,
    snapshot_tx: watch::Sender<Option<AgentSnapshot>>,
) {
    let mut backoff = Duration::from_millis(200);
    while !signal.quitting() {
        let mut retired = false;
        match connect_bridge_session(extension_runtime_dir) {
            Ok((client, events, initial_snapshot)) => {
                backoff = Duration::from_millis(200);
                state.set_connected(client.clone(), initial_snapshot.clone());
                if let Some(snapshot) = initial_snapshot {
                    snapshot_tx.send_replace(Some(snapshot));
                }
                signal.notify();

                while !signal.quitting() {
                    match next_bridge_event(&client, &events, &signal) {
                        Ok(BridgeEventOutcome::Updated(snapshot)) => {
                            state.cache_snapshot(snapshot.clone());
                            snapshot_tx.send_replace(Some(snapshot));
                            signal.notify();
                        }
                        Ok(BridgeEventOutcome::Disconnected) => break,
                        Ok(BridgeEventOutcome::Retired) => {
                            signal.quit();
                            retired = true;
                            break;
                        }
                        Err(err) => {
                            eprintln!("corvid-agent-deck: ai.agents.v1 event error: {err:#}");
                            break;
                        }
                    }
                }
                state.clear_client();
            }
            Err(err) => {
                eprintln!(
                    "corvid-agent-deck: ExtensionHost connection unavailable, retrying: {err:#}"
                );
            }
        }
        if retired {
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
            HostEvent::Retire => return Ok(BridgeEventOutcome::Retired),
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
            HostEvent::Retire => Ok(Some(false)),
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
    pub(crate) fn resolve_provider(
        &self,
        provider_id: Option<String>,
    ) -> Result<ResolvedProviderMetadata> {
        Ok(self.client.call_service_json(
            AI_AGENTS_SERVICE_ID,
            "resolve_provider",
            &ResolveProviderRequest { provider_id },
        )?)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use corvid_ai_agents::{REQUIRED_PERMISSIONS, run_with_client};
    use corvid_extension_host::{
        ExtensionHostEvent, ExtensionRegistry, ExtensionServer, discover_in_dirs,
    };
    use corvid_hub::{
        HostConnectionState, HostSnapshot, HubServer, HubTerminalKey, HubTerminalRecord,
        UnavailableActions,
    };
    use corvid_protocol::wire::{ProgramPhase, ProgramStatus};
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
        let term_a = Uuid::new_v4();
        let term_a_key = HubTerminalKey {
            host_id: host_a,
            epoch: epoch_a,
            pane_id: Uuid::new_v4(),
        };
        let key_a = AgentKey {
            host_id: host_a,
            epoch: epoch_a,
            terminal_id: term_a,
        };
        let rec_a = HubTerminalRecord {
            key: term_a_key,
            terminal_id: Some(term_a),
            workspace_id: Uuid::new_v4(),
            tab_id: Uuid::new_v4(),
            workspace_label: None,
            pane_title: Some("Aider".to_owned()),
            is_live: true,
            program_status: Some(ProgramStatus {
                phase: ProgramPhase::Blocked as i32,
                app: "aider".into(),
                osc_7501: true,
                ..Default::default()
            }),
            program_resume: None,
            reported_directory: None,
            execution_context: None,
            user_vars: Vec::new(),
            program_status_observed_unix_ms: Some(1_000_000),
            last_input_unix_ms: None,
            last_notification: None,
            process: None,
        };
        hub_handle.upsert_host_snapshot(
            host_a,
            "alpha".to_owned(),
            HostSnapshot {
                epoch: epoch_a,
                sequence: 1,
                terminals: BTreeMap::from([(term_a_key, rec_a)]),
            },
        );

        let registry = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
        let (ext_server, ext_handle, ext_events) =
            ExtensionServer::new(&ext_dir, registry, Uuid::new_v4(), Uuid::new_v4()).unwrap();
        ext_handle.set_hub(hub_handle.clone(), Arc::new(UnavailableActions));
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
        let ai_thread = std::thread::spawn(move || {
            run_with_client(ai_client, ai_events, Some(providers_clone)).unwrap();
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

        // Live Hub update streams through corvid.ai-agents -> agents.updated.
        let host_b = Uuid::new_v4();
        let epoch_b = Uuid::new_v4();
        let term_b = Uuid::new_v4();
        let term_b_key = HubTerminalKey {
            host_id: host_b,
            epoch: epoch_b,
            pane_id: Uuid::new_v4(),
        };
        let key_b = AgentKey {
            host_id: host_b,
            epoch: epoch_b,
            terminal_id: term_b,
        };
        hub_handle.upsert_host_snapshot(
            host_b,
            "beta".to_owned(),
            HostSnapshot {
                epoch: epoch_b,
                sequence: 1,
                terminals: BTreeMap::from([(
                    term_b_key,
                    HubTerminalRecord {
                        key: term_b_key,
                        terminal_id: Some(term_b),
                        workspace_id: Uuid::new_v4(),
                        tab_id: Uuid::new_v4(),
                        workspace_label: None,
                        pane_title: Some("Claude".to_owned()),
                        is_live: true,
                        program_status: Some(ProgramStatus {
                            phase: ProgramPhase::Working as i32,
                            app: "claude".into(),
                            osc_7501: true,
                            ..Default::default()
                        }),
                        program_resume: None,
                        reported_directory: None,
                        execution_context: None,
                        user_vars: Vec::new(),
                        program_status_observed_unix_ms: Some(1_000_000),
                        last_input_unix_ms: None,
                        last_notification: None,
                        process: None,
                    },
                )]),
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
        assert!(session.pin_agent(key_b).unwrap());
        while session.snapshot().agents[0].key != key_b {
            assert!(
                session
                    .next_event_within(Duration::from_secs(15))
                    .expect("pin agents.updated event")
            );
        }
        assert!(session.unpin_agent(key_b).unwrap());
        while session.snapshot().agents[0].key != key_a {
            assert!(
                session
                    .next_event_within(Duration::from_secs(15))
                    .expect("unpin agents.updated event")
            );
        }

        // Provider resolution RPC works for builtin and custom providers.
        let meta = session.resolve_provider(Some("aider".into())).unwrap();
        assert_eq!(meta.display_name, "Aider");
        assert!(meta.known);

        // Retire corvid.ai-agents and reconnect it; Agent Deck resynchronizes via ServiceProviderChanged.
        ext_handle.retire_plugin("corvid.ai-agents").unwrap();
        ai_thread.join().unwrap();

        let (ai_client_2, ai_events_2) = HostClient::connect(
            &ext_dir,
            "corvid.ai-agents",
            env!("CARGO_PKG_VERSION"),
            REQUIRED_PERMISSIONS,
        )
        .unwrap();
        let ai_thread_2 = std::thread::spawn(move || {
            let _ = run_with_client(ai_client_2, ai_events_2, Some(providers_dir));
        });
        assert!(
            session
                .next_event_within(Duration::from_secs(15))
                .expect("reload ServiceProviderChanged resync")
        );
        assert_eq!(session.snapshot().agents.len(), 2);

        // Cleanup.
        let _ = hub_handle;
        ext_handle.retire_plugin("corvid.ai-agents").unwrap();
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
        assert!(disconnected.provider_display_name(Some("aider")).is_none());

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

        let registry = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
        let (ext_server, ext_handle, ext_events) =
            ExtensionServer::new(&ext_dir, registry, Uuid::new_v4(), Uuid::new_v4()).unwrap();
        ext_handle.set_hub(hub_handle, Arc::new(UnavailableActions));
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
            run_with_client(ai_client, ai_events, Some(providers_dir)).unwrap();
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
        let (bridge, _rx) = AiAgentsBridge::connect_sdk(ext_dir, signal.clone());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !bridge.is_connected() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(bridge.is_connected());
        // First call is non-blocking and triggers background resolution.
        let _ = bridge.provider_display_name(Some("aider"));
        let resolve_deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut resolved = None;
        while std::time::Instant::now() < resolve_deadline {
            resolved = bridge.provider_display_name(Some("aider"));
            if resolved.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(resolved.as_deref(), Some("Aider"));

        ext_handle.retire_plugin("corvid.ai-agents").unwrap();
        ai_thread.join().unwrap();
        signal.quit();
        drop(ext_stop_tx);
        ext_thread.join().unwrap().unwrap();
        drop(hub_stop_tx);
        hub_thread.join().unwrap().unwrap();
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

        let hub_id = Uuid::new_v4();
        let hub_epoch = Uuid::new_v4();
        let (hub_server, hub_handle) =
            HubServer::new(&hub_dir, hub_id, hub_epoch, Arc::new(UnavailableActions)).unwrap();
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
        let term_a = Uuid::new_v4();
        let pane_a = Uuid::new_v4();
        let term_a_key = HubTerminalKey {
            host_id: host_a,
            epoch: epoch_a,
            pane_id: pane_a,
        };
        let rec_a = HubTerminalRecord {
            key: term_a_key,
            terminal_id: Some(term_a),
            workspace_id: Uuid::new_v4(),
            tab_id: Uuid::new_v4(),
            workspace_label: None,
            pane_title: Some("Aider SDK Session".to_owned()),
            is_live: true,
            program_status: Some(ProgramStatus {
                phase: ProgramPhase::Blocked as i32,
                app: "aider".into(),
                osc_7501: true,
                ..Default::default()
            }),
            program_resume: None,
            reported_directory: None,
            execution_context: None,
            user_vars: Vec::new(),
            program_status_observed_unix_ms: Some(1_000_000),
            last_input_unix_ms: None,
            last_notification: None,
            process: None,
        };
        hub_handle.upsert_host_snapshot(
            host_a,
            "alpha".to_owned(),
            HostSnapshot {
                epoch: epoch_a,
                sequence: 1,
                terminals: BTreeMap::from([(term_a_key, rec_a)]),
            },
        );

        let registry = ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[plugins_dir]));
        let (ext_server, ext_handle, ext_events) =
            ExtensionServer::new(&ext_dir, registry, Uuid::new_v4(), Uuid::new_v4()).unwrap();
        ext_handle.set_hub(hub_handle.clone(), Arc::new(UnavailableActions));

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
            run_with_client(ai_client, ai_events, Some(providers_dir)).unwrap();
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
        let catalog = crate::runtime::catalog::Catalog::start(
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
            ai_agents.provider_display_name(Some("aider")).as_deref(),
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
                terminal_id,
                pane_id,
                peer_pid: _,
            }) = ext_events.try_recv()
            {
                assert_eq!(plugin_id, "corvid.agent-deck");
                assert_eq!(host_id, host_a);
                assert_eq!(remote_epoch, epoch_a);
                assert_eq!(terminal_id, Some(term_a));
                assert_eq!(pane_id, Some(pane_a));
                break;
            }
            assert!(std::time::Instant::now() < focus_deadline);
            std::thread::sleep(Duration::from_millis(10));
        }

        // 3. Pin via Catalog::submit updates projected slot.pinned == true.
        let pin_id = Uuid::new_v4();
        let run_key = run.key.clone().unwrap();
        assert!(catalog.submit(
            pin_id,
            snapshot.clone(),
            crate::runtime::catalog::DeckAction::SetPinned {
                run: run_key.clone(),
                pinned: true,
            },
        ));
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

        // 4. Acknowledge via Catalog::submit routes to ai.agents.v1 acknowledge_attention and clears unseen_attention.
        let ack_id = Uuid::new_v4();
        let attention_id = run.latest_unseen_attention_id.clone().unwrap();
        assert!(catalog.submit(
            ack_id,
            snapshot,
            crate::runtime::catalog::DeckAction::AcknowledgeAttention {
                run: run_key,
                attention_id,
            },
        ));
        let ack_deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if catalog
                .views
                .borrow()
                .hosts
                .get(&host_a)
                .and_then(|h| h.pages.first())
                .and_then(|s| s.data.slots[0].run.as_ref())
                .is_some_and(|r| r.unseen_attention == 0)
            {
                break;
            }
            assert!(
                std::time::Instant::now() < ack_deadline,
                "timed out waiting for acknowledge_attention to clear unseen_attention"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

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
        ext_handle.retire_plugin("corvid.agent-deck").unwrap();
        let retire_deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !signal.quitting() {
            assert!(std::time::Instant::now() < retire_deadline);
            std::thread::sleep(Duration::from_millis(10));
        }

        ext_handle.retire_plugin("corvid.ai-agents").unwrap();
        ai_thread.join().unwrap();
        drop(ext_stop_tx);
        ext_thread.join().unwrap().unwrap();
        drop(hub_stop_tx);
        hub_thread.join().unwrap().unwrap();
    }
}
