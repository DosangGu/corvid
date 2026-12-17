use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use corvid_hub::{
    HostConnectionState, HostSnapshot, HubActionHandler, HubAttentionKey, HubAttentionRecord,
    HubClient, HubEvent, HubServer, HubTerminalKey, HubTerminalRecord, HubTerminalTarget,
};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{HubTopic, ProgramResumeInfo, ProgramStatus};
use uuid::Uuid;

#[derive(Default)]
struct RecordingActions {
    focused: Mutex<Vec<HubTerminalTarget>>,
    acked: Mutex<Vec<HubAttentionKey>>,
}

impl HubActionHandler for RecordingActions {
    fn focus_terminal(
        &self,
        target: HubTerminalTarget,
    ) -> std::result::Result<(), (String, String)> {
        self.focused.lock().unwrap().push(target);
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

fn sample_terminal(
    host_id: Uuid,
    epoch: Uuid,
    pane_id: Uuid,
    terminal_id: Uuid,
    app: &str,
) -> HubTerminalRecord {
    HubTerminalRecord {
        key: HubTerminalKey {
            host_id,
            epoch,
            pane_id,
        },
        terminal_id: Some(terminal_id),
        workspace_id: Uuid::new_v4(),
        tab_id: Uuid::new_v4(),
        pane_title: Some("Aider Session".to_owned()),
        is_live: true,
        program_status: Some(ProgramStatus {
            app: app.to_owned(),
            ..Default::default()
        }),
        program_resume: None,
        reported_directory: None,
        execution_context: None,
        user_vars: Vec::new(),
        program_observed_unix_ms: Some(1234),
        response_observed_unix_ms: None,
        response_pending: false,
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
    let live_pane_a = Uuid::new_v4();
    let live_term_id = Uuid::new_v4();
    let live_term_a = sample_terminal(host_a, epoch_a, live_pane_a, live_term_id, "aider");
    let att_key = HubAttentionKey {
        host_id: host_a,
        epoch: epoch_a,
        terminal_id: live_term_id,
        attention_id: "att-1".to_owned(),
    };
    let att_a = HubAttentionRecord {
        key: att_key.clone(),
        reason: 1,
        created_unix_ms: 999,
        app_id: Some("aider".to_owned()),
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
            arg_count: 2,
            osc_7577: true,
        }),
        reported_directory: None,
        execution_context: None,
        user_vars: Vec::new(),
        program_observed_unix_ms: None,
        response_observed_unix_ms: None,
        response_pending: false,
    };
    handle.upsert_host_snapshot(
        host_a,
        "alpha".to_owned(),
        HostSnapshot {
            epoch: epoch_a,
            sequence: 1,
            attention: BTreeMap::from([(att_a.key.clone(), att_a.clone())]),
            terminals: BTreeMap::from([
                (live_term_a.key, live_term_a.clone()),
                (term_key, term_a.clone()),
            ]),
        },
    );

    let mut client = HubClient::connect(&runtime, "test-plugin").await.unwrap();
    assert_eq!(client.list_hosts().await.unwrap().len(), 1);
    assert_eq!(client.list_attention(None).await.unwrap(), vec![att_a]);
    assert_eq!(client.list_terminals(Some(host_a)).await.unwrap().len(), 2);

    // Safe actions succeed and reach HubActionHandler.
    client
        .focus_terminal(HubTerminalTarget {
            host_id: host_a,
            epoch: epoch_a,
            terminal_id: live_term_id,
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
            vec![HubTopic::Hosts, HubTopic::Attention, HubTopic::Terminals],
            true,
        )
        .await
        .unwrap();
    assert_eq!(initial.len(), 4);
    assert!(initial.iter().any(|ev| matches!(
        ev,
        HubEvent::TerminalUpserted(t) if t.key == term_key && !t.is_live
    )));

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
    let mut bulk_terminals = BTreeMap::new();
    for i in 0..300 {
        let term = sample_terminal(
            bulk_host,
            bulk_epoch,
            Uuid::new_v4(),
            Uuid::new_v4(),
            &format!("p-{i}"),
        );
        bulk_terminals.insert(term.key, term);
    }
    handle.upsert_host_snapshot(
        bulk_host,
        "bulk".to_owned(),
        HostSnapshot {
            epoch: bulk_epoch,
            sequence: 1,
            attention: BTreeMap::new(),
            terminals: bulk_terminals,
        },
    );
    let bulk_sub_client = HubClient::connect(&runtime, "bulk-sub").await.unwrap();
    let (bulk_initial, mut bulk_stream) = bulk_sub_client
        .subscribe_events(vec![HubTopic::Terminals], true)
        .await
        .unwrap();
    assert_eq!(bulk_initial.len(), 256);
    let rest = bulk_stream.next_batch().await.unwrap().unwrap();
    assert_eq!(
        bulk_initial.len() + rest.len(),
        258,
        "initial={} rest={}",
        bulk_initial.len(),
        rest.len()
    );

    drop(stop_tx);
    server_task.await.unwrap().unwrap();
}

#[compio::test]
async fn rebinds_hub_server_immediately_after_stop_in_same_process() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("run");

    let (stop1_tx, stop1_rx) = async_channel::bounded(1);
    let (ready1_tx, ready1_rx) = async_channel::bounded(1);
    let rt1 = runtime.clone();
    let worker1 = std::thread::spawn(move || {
        let actions = Arc::new(RecordingActions::default());
        let (server, _handle) =
            HubServer::new(&rt1, Uuid::new_v4(), Uuid::new_v4(), actions).unwrap();
        compio::runtime::Runtime::new()
            .unwrap()
            .block_on(server.run(stop1_rx, Some(ready1_tx)))
            .unwrap();
    });
    ready1_rx.recv().await.unwrap();
    drop(stop1_tx);
    worker1.join().unwrap();

    let (stop2_tx, stop2_rx) = async_channel::bounded(1);
    let (ready2_tx, ready2_rx) = async_channel::bounded(1);
    let rt2 = runtime.clone();
    let worker2 = std::thread::spawn(move || {
        let actions = Arc::new(RecordingActions::default());
        let (server, _handle) =
            HubServer::new(&rt2, Uuid::new_v4(), Uuid::new_v4(), actions).unwrap();
        compio::runtime::Runtime::new()
            .unwrap()
            .block_on(server.run(stop2_rx, Some(ready2_tx)))
            .unwrap();
    });
    ready2_rx.recv().await.unwrap();

    let mut client = HubClient::connect(&runtime, "rebind-check").await.unwrap();
    assert!(client.list_hosts().await.unwrap().is_empty());
    drop(client);
    drop(stop2_tx);
    worker2.join().unwrap();
}

#[compio::test]
async fn stops_hub_server_cleanly_with_active_event_subscriber() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("run");

    let (stop_tx, stop_rx) = async_channel::bounded(1);
    let (ready_tx, ready_rx) = async_channel::bounded(1);
    let (done_tx, done_rx) = async_channel::bounded(1);
    let rt = runtime.clone();
    let worker = std::thread::spawn(move || {
        let actions = Arc::new(RecordingActions::default());
        let (server, _handle) =
            HubServer::new(&rt, Uuid::new_v4(), Uuid::new_v4(), actions).unwrap();
        let res = compio::runtime::Runtime::new()
            .unwrap()
            .block_on(server.run(stop_rx, Some(ready_tx)));
        let _ = done_tx.try_send(res);
    });
    ready_rx.recv().await.unwrap();

    let client = HubClient::connect(&runtime, "active-sub").await.unwrap();
    let (_initial, _stream) = client
        .subscribe_events(vec![HubTopic::Hosts], true)
        .await
        .unwrap();

    drop(stop_tx);
    let result = compio::time::timeout(std::time::Duration::from_secs(1), done_rx.recv())
        .await
        .expect("Hub server should exit promptly despite active subscriber")
        .unwrap();
    result.unwrap();
    worker.join().unwrap();
}
