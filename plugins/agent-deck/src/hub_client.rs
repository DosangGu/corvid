#![allow(dead_code)]

use std::path::Path;

use anyhow::Result;
use corvid_agent_deck_core::hub_projection::HubDeckProjection;
use corvid_hub::{HubClient, HubEventStream};
use corvid_protocol::wire::HubTopic;

pub(crate) struct HubDeckSession {
    stream: HubEventStream,
    projection: HubDeckProjection,
}

impl HubDeckSession {
    pub(crate) async fn connect(runtime_dir: &Path) -> Result<Self> {
        let client = HubClient::connect(runtime_dir, "corvid-agent-deck").await?;
        let (initial, stream) = client
            .subscribe_events(
                vec![HubTopic::Hosts, HubTopic::Agents, HubTopic::Attention],
                true,
            )
            .await?;
        let mut projection = HubDeckProjection::default();
        projection.apply_events(&initial);
        Ok(Self { stream, projection })
    }

    pub(crate) async fn next_update(&mut self) -> Result<bool> {
        let Some(batch) = self.stream.next_batch().await? else {
            return Ok(false);
        };
        self.projection.apply_events(&batch);
        Ok(true)
    }

    pub(crate) fn projection(&self) -> &HubDeckProjection {
        &self.projection
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;

    use corvid_agent_deck_core::provider::known_display_name_with_id;
    use corvid_hub::{
        HostConnectionState, HostSnapshot, HubAgentKey, HubAgentRecord, HubServer,
        UnavailableActions,
    };
    use uuid::Uuid;

    use super::*;

    #[compio::test]
    async fn hub_deck_session_replays_initial_and_receives_live_multi_host_updates() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("run");
        std::fs::create_dir(&runtime).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();

        let (server, handle) = HubServer::new(
            &runtime,
            Uuid::new_v4(),
            Uuid::new_v4(),
            Arc::new(UnavailableActions),
        )
        .unwrap();
        let (stop_tx, stop_rx) = async_channel::bounded(1);
        let (ready_tx, ready_rx) = async_channel::bounded(1);
        let server_task =
            compio::runtime::spawn(async move { server.run(stop_rx, Some(ready_tx)).await });
        ready_rx.recv().await.unwrap();

        let host_a = Uuid::new_v4();
        let epoch_a = Uuid::new_v4();
        let run_a = Uuid::new_v4();
        let agent_a = HubAgentRecord {
            key: HubAgentKey {
                host_id: host_a,
                epoch: epoch_a,
                agent_run_id: run_a,
            },
            terminal_id: Uuid::new_v4(),
            workspace_id: Uuid::new_v4(),
            tab_id: Uuid::new_v4(),
            pane_id: Uuid::new_v4(),
            provider: 4,
            provider_id: Some("aider".to_owned()),
            badge: 4,
            pending_requests: 0,
            unverified_requests: 0,
            terminal_available: true,
            session_title: Some("Aider".to_owned()),
            program_status: None,
            last_observed_unix_ms: Some(100),
            response_observed_unix_ms: None,
        };
        handle.upsert_host_snapshot(
            host_a,
            "alpha".to_owned(),
            HostSnapshot {
                epoch: epoch_a,
                sequence: 1,
                agents: BTreeMap::from([(agent_a.key, agent_a)]),
                attention: BTreeMap::new(),
            },
        );

        let mut session = HubDeckSession::connect(&runtime).await.unwrap();
        let runs = session.projection().presented_runs();
        assert_eq!(runs.len(), 1);
        assert_eq!(
            known_display_name_with_id(runs[0].provider_id.as_deref(), runs[0].provider),
            Some("aider")
        );

        let host_b = Uuid::new_v4();
        handle.set_host_connection(host_b, "beta".to_owned(), HostConnectionState::Connecting);
        assert!(session.next_update().await.unwrap());
        assert_eq!(session.projection().hosts().count(), 2);

        drop(stop_tx);
        server_task.await.unwrap().unwrap();
    }

    #[test]
    fn sdk_hub_client_dogfoods_agent_deck_events() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("sdk-run");
        std::fs::create_dir(&runtime).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();

        let (server, handle) = HubServer::new(
            &runtime,
            Uuid::new_v4(),
            Uuid::new_v4(),
            Arc::new(UnavailableActions),
        )
        .unwrap();
        let (stop_tx, stop_rx) = async_channel::bounded(1);
        let (ready_tx, ready_rx) = async_channel::bounded(1);
        let server_thread = std::thread::spawn(move || {
            compio::runtime::Runtime::new()
                .unwrap()
                .block_on(server.run(stop_rx, Some(ready_tx)))
        });
        ready_rx.recv_blocking().unwrap();

        let host_id = Uuid::new_v4();
        handle.set_host_connection(host_id, "dogfood".into(), HostConnectionState::Ready);

        let sdk = corvid_plugin_sdk::HubClient::connect(&runtime, "corvid-agent-deck").unwrap();
        let sub = sdk
            .subscribe(&[corvid_plugin_sdk::HubTopic::Hosts], true)
            .unwrap();
        assert_eq!(sub.initial_events().len(), 1);

        drop(stop_tx);
        server_thread.join().unwrap().unwrap();
    }
}
