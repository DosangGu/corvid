use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use corvid_hub::{
    HostConnectionState, HostSnapshot, HubActionHandler, HubAgentKey, HubAgentRecord,
    HubAttentionKey, HubAttentionRecord, HubClient, HubEvent, HubServer, HubTerminalKey,
    HubTerminalRecord,
};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{HubTopic, ProgramResumeInfo};
use uuid::Uuid;

#[derive(Default)]
struct RecordingActions {
    focused: Mutex<Vec<HubAgentKey>>,
    acked: Mutex<Vec<HubAttentionKey>>,
}

impl HubActionHandler for RecordingActions {
    fn focus_agent(&self, key: HubAgentKey) -> std::result::Result<(), (String, String)> {
        self.focused.lock().unwrap().push(key);
        Ok(())
    }

    fn acknowledge_attention(
        &self,
        key: HubAttentionKey,
    ) -> std::result::Result<(), (String, String)> {
        self.acked.lock().unwrap().push(key);
        Ok(())
    }
}

fn sample_agent(host_id: Uuid, epoch: Uuid, run_id: Uuid, provider_id: &str) -> HubAgentRecord {
    HubAgentRecord {
        key: HubAgentKey {
            host_id,
            epoch,
            agent_run_id: run_id,
        },
        terminal_id: Uuid::new_v4(),
        workspace_id: Uuid::new_v4(),
        tab_id: Uuid::new_v4(),
        pane_id: Uuid::new_v4(),
        provider: 4,
        provider_id: Some(provider_id.to_owned()),
        badge: 4,
        pending_requests: 1,
        unverified_requests: 0,
        terminal_available: true,
        session_title: Some("Aider Session".to_owned()),
        program_status: None,
        program_resume: None,
        last_observed_unix_ms: Some(1234),
        response_observed_unix_ms: None,
    }
}

#[compio::test]
async fn hub_server_serves_queries_event_bus_and_safe_actions_while_rejecting_input() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("run");

    let actions = Arc::new(RecordingActions::default());
    let hub_id = Uuid::new_v4();
    let hub_epoch = Uuid::new_v4();
    let (server, handle) =
        HubServer::new(&runtime, hub_id, hub_epoch, Arc::clone(&actions) as _).unwrap();
    let (stop_tx, stop_rx) = async_channel::bounded(1);
    let (ready_tx, ready_rx) = async_channel::bounded(1);
    let server_task =
        compio::runtime::spawn(async move { server.run(stop_rx, Some(ready_tx)).await });
    ready_rx.recv().await.unwrap();

    let host_a = Uuid::new_v4();
    let epoch_a = Uuid::new_v4();
    let run_a = Uuid::new_v4();
    let agent_a = sample_agent(host_a, epoch_a, run_a, "aider");
    let att_key = HubAttentionKey {
        host_id: host_a,
        epoch: epoch_a,
        agent_run_id: run_a,
        attention_id: "att-1".to_owned(),
    };
    let att_a = HubAttentionRecord {
        key: att_key.clone(),
        reason: 1,
        created_unix_ms: 999,
        provider: 4,
        provider_id: Some("aider".to_owned()),
        session_title: Some("Aider Session".to_owned()),
        acknowledged: false,
    };
    let term_pane = Uuid::new_v4();
    let term_key = HubTerminalKey {
        host_id: host_a,
        epoch: epoch_a,
        pane_id: term_pane,
    };
    let term_a = HubTerminalRecord {
        key: term_key,
        terminal_id: None,
        workspace_id: Uuid::new_v4(),
        tab_id: Uuid::new_v4(),
        pane_title: Some("Saved Claude".to_owned()),
        is_live: false,
        program_status: None,
        program_resume: Some(ProgramResumeInfo {
            program: "claude".to_owned(),
            cwd: Some("/work/repo".to_owned()),
            reported_unix_secs: 1_700_000_000,
            provider_id: Some("claude".to_owned()),
            arg_count: 2,
            osc_7577: true,
        }),
        reported_directory: None,
        execution_context: None,
        user_vars: Vec::new(),
    };
    handle.upsert_host_snapshot(
        host_a,
        "alpha".to_owned(),
        HostSnapshot {
            epoch: epoch_a,
            sequence: 1,
            agents: BTreeMap::from([(agent_a.key, agent_a.clone())]),
            attention: BTreeMap::from([(att_a.key.clone(), att_a.clone())]),
            terminals: BTreeMap::from([(term_key, term_a.clone())]),
        },
    );

    let mut client = HubClient::connect(&runtime, "test-plugin").await.unwrap();
    assert_eq!(client.list_hosts().await.unwrap().len(), 1);
    assert_eq!(
        client.list_agents(Some(host_a)).await.unwrap(),
        vec![agent_a]
    );
    assert_eq!(client.list_attention(None).await.unwrap(), vec![att_a]);
    assert_eq!(
        client.list_terminals(Some(host_a)).await.unwrap(),
        vec![term_a]
    );

    // Safe actions succeed and reach HubActionHandler.
    client
        .focus_agent(HubAgentKey {
            host_id: host_a,
            epoch: epoch_a,
            agent_run_id: run_a,
        })
        .await
        .unwrap();
    client.acknowledge_attention(att_key.clone()).await.unwrap();
    assert_eq!(actions.focused.lock().unwrap().len(), 1);
    assert_eq!(actions.acked.lock().unwrap().as_slice(), &[att_key]);

    // PTY input must be rejected on PeerRole::Hub.
    let err = client
        .raw_call(Body::InputChunk(
            corvid_protocol::wire::InputChunk::default(),
        ))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("UnsupportedCapability"));

    // Subscribe on a second client with initial replay + live second-host event.
    let sub_client = HubClient::connect(&runtime, "sub-plugin").await.unwrap();
    let (initial, mut stream) = sub_client
        .subscribe_events(
            vec![
                HubTopic::Hosts,
                HubTopic::Agents,
                HubTopic::Attention,
                HubTopic::Terminals,
            ],
            true,
        )
        .await
        .unwrap();
    assert_eq!(initial.len(), 4);
    assert!(matches!(
        &initial[3],
        HubEvent::TerminalUpserted(t) if t.key == term_key && !t.is_live
    ));

    let host_b = Uuid::new_v4();
    handle.set_host_connection(host_b, "beta".to_owned(), HostConnectionState::Connecting);
    let batch = stream.next_batch().await.unwrap().unwrap();
    assert!(matches!(
        batch.as_slice(),
        [HubEvent::HostStateChanged(rec)] if rec.host_id == host_b && rec.connection == HostConnectionState::Connecting
    ));

    drop(stream);

    // Subscribing with >256 initial events chunks replay across multiple HubEventBatch frames.
    let bulk_host = Uuid::new_v4();
    let bulk_epoch = Uuid::new_v4();
    let mut bulk_agents = BTreeMap::new();
    for i in 0..300 {
        let ag = sample_agent(bulk_host, bulk_epoch, Uuid::new_v4(), &format!("p-{i}"));
        bulk_agents.insert(ag.key, ag);
    }
    handle.upsert_host_snapshot(
        bulk_host,
        "bulk".to_owned(),
        HostSnapshot {
            epoch: bulk_epoch,
            sequence: 1,
            agents: bulk_agents,
            attention: BTreeMap::new(),
            terminals: BTreeMap::new(),
        },
    );
    let bulk_sub_client = HubClient::connect(&runtime, "bulk-sub").await.unwrap();
    let (bulk_initial, mut bulk_stream) = bulk_sub_client
        .subscribe_events(vec![HubTopic::Agents], true)
        .await
        .unwrap();
    assert_eq!(bulk_initial.len(), 256);
    let rest = bulk_stream.next_batch().await.unwrap().unwrap();
    assert_eq!(
        bulk_initial.len() + rest.len(),
        257,
        "initial={} rest={}",
        bulk_initial.len(),
        rest.len()
    );

    drop(stop_tx);
    server_task.await.unwrap().unwrap();
}
