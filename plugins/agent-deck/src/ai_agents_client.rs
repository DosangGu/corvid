#![allow(dead_code)]

use std::path::Path;

use anyhow::Result;
use corvid_ai_agents::AI_AGENTS_SERVICE_ID;
use corvid_ai_agents::intelligence::{
    AgentSnapshot, ClaimNotificationsRequest, ClaimNotificationsResponse, NormalizedAvailability,
    NotificationKey, PinAgentRequest, ResolveProviderRequest, ResolvedProviderMetadata,
    TOPIC_AGENTS_UPDATED,
};
use corvid_plugin_sdk::{
    AgentBadge, AgentKey, AttentionReason, HostClient, HostEvent, HostEventReceiver,
    PluginPermission,
};
use corvid_protocol::wire::{
    AgentBadge as WireAgentBadge, AgentCollection, AttentionReason as WireAttentionReason,
    EvidenceConfidence, PresentedAttention, PresentedRun, PresentedRunKey, RunAvailability,
};

pub(crate) const AGENT_DECK_PERMISSIONS: &[PluginPermission] = &[
    PluginPermission::ServiceConsume,
    PluginPermission::ActionFocus,
    PluginPermission::ActionAckAttention,
    PluginPermission::UiToolbar,
    PluginPermission::UiSettings,
    PluginPermission::UiCommands,
    PluginPermission::UiSurface,
];

pub(crate) struct AiAgentsSession {
    client: HostClient,
    events: HostEventReceiver,
    snapshot: AgentSnapshot,
}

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

    pub(crate) fn next_event(&mut self) -> Result<bool> {
        while let Some(event) = self.events.next() {
            match event {
                HostEvent::ServiceEvent(ev)
                    if ev.service_id == AI_AGENTS_SERVICE_ID
                        && ev.topic == TOPIC_AGENTS_UPDATED =>
                {
                    self.snapshot = serde_json::from_slice(&ev.payload_json)?;
                    return Ok(true);
                }
                HostEvent::ServiceProviderChanged {
                    service_id,
                    available: true,
                    ..
                } if service_id == AI_AGENTS_SERVICE_ID => {
                    self.snapshot =
                        self.client
                            .call_service_json(AI_AGENTS_SERVICE_ID, "get_snapshot", &())?;
                    return Ok(true);
                }
                HostEvent::Retire { .. } => return Ok(false),
                _ => {}
            }
        }
        Ok(false)
    }

    pub(crate) fn snapshot(&self) -> &AgentSnapshot {
        &self.snapshot
    }

    pub(crate) fn pin_agent(&self, key: AgentKey) -> Result<bool> {
        let resp: serde_json::Value = self.client.call_service_json(
            AI_AGENTS_SERVICE_ID,
            "pin_agent",
            &PinAgentRequest { key },
        )?;
        Ok(resp["changed"].as_bool().unwrap_or(false))
    }

    pub(crate) fn unpin_agent(&self, key: AgentKey) -> Result<bool> {
        let resp: serde_json::Value = self.client.call_service_json(
            AI_AGENTS_SERVICE_ID,
            "unpin_agent",
            &PinAgentRequest { key },
        )?;
        Ok(resp["changed"].as_bool().unwrap_or(false))
    }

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
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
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
        std::fs::create_dir_all(&hub_dir).unwrap();
        std::fs::create_dir_all(plugins_dir.join("ai-agents")).unwrap();
        std::fs::create_dir_all(plugins_dir.join("agent-deck")).unwrap();
        std::fs::create_dir_all(&providers_dir).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&hub_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        std::fs::write(
            plugins_dir.join("ai-agents/plugin.json"),
            include_str!("../../ai-agents/plugin.json"),
        )
        .unwrap();
        std::fs::write(
            plugins_dir.join("agent-deck/plugin.json"),
            include_str!("../plugin.json"),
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

        let mut session = AiAgentsSession::connect(&ext_dir).unwrap();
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
                        last_observed_unix_ms: Some(1_000_000),
                        response_observed_unix_ms: None,
                    },
                )]),
                attention: BTreeMap::new(),
            },
        );
        while session.snapshot().hosts.len() < 2 || session.snapshot().agents.len() < 2 {
            assert!(session.next_event().unwrap());
        }

        // Pinning agent B moves it to index 0.
        assert!(session.pin_agent(key_b.into()).unwrap());
        while session.snapshot().agents[0].key != key_b.into() {
            assert!(session.next_event().unwrap());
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
            run_with_client_and_hub(ai_client_2, ai_events_2, Some(providers_dir), Some(hub_dir))
                .unwrap();
        });
        assert!(session.next_event().unwrap());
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
}
