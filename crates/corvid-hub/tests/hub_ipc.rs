use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use corvid_hub::{
    HostConnectionState, HostSnapshot, HubActionHandler, HubClient, HubEvent, HubServer,
    HubServiceBridge, HubServiceEvent, HubServiceFuture, HubServiceRecvFuture, HubServiceStream,
    HubTerminalKey, HubTerminalRecord, HubTerminalTarget,
};
use corvid_protocol::ProtocolFault;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    HubTopic, ProgramResumeInfo, ProgramStatus, ServiceEventBatch, ServiceEventItem,
    ServiceProviderChanged, ServiceResponse,
};
use uuid::Uuid;

#[derive(Default)]
struct RecordingActions {
    focused: Mutex<Vec<HubTerminalTarget>>,
}

impl HubActionHandler for RecordingActions {
    fn focus_terminal(
        &self,
        target: HubTerminalTarget,
    ) -> std::result::Result<(), (String, String)> {
        self.focused.lock().unwrap().push(target);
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
        workspace_label: None,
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
        program_status_observed_unix_ms: Some(1234),
        last_input_unix_ms: None,
        last_notification: None,
        process: None,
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
        workspace_label: None,
        pane_title: Some("Saved Claude".to_owned()),
        is_live: false,
        program_status: None,
        program_resume: Some(ProgramResumeInfo {
            program: "claude".to_owned(),
            cwd: Some("/work/repo".to_owned()),
            reported_unix_secs: 1_700_000_000,
            arg_count: 2,
            osc_7577: true,
            source_plugin_id: None,
        }),
        reported_directory: None,
        execution_context: None,
        user_vars: Vec::new(),
        program_status_observed_unix_ms: None,
        last_input_unix_ms: None,
        last_notification: None,
        process: None,
    };
    handle.upsert_host_snapshot(
        host_a,
        "alpha".to_owned(),
        HostSnapshot {
            epoch: epoch_a,
            sequence: 1,
            terminals: BTreeMap::from([
                (live_term_a.key, live_term_a.clone()),
                (term_key, term_a.clone()),
            ]),
        },
    );

    let mut client = HubClient::connect(&runtime, "test-plugin").await.unwrap();
    assert_eq!(client.list_hosts().await.unwrap().len(), 1);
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
    assert_eq!(actions.focused.lock().unwrap().len(), 1);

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
        .subscribe_events(vec![HubTopic::Hosts, HubTopic::Terminals], true)
        .await
        .unwrap();
    assert_eq!(initial.len(), 3);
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

struct MockServiceStream {
    rx: async_channel::Receiver<HubServiceEvent>,
    dropped: Arc<AtomicBool>,
}

impl HubServiceStream for MockServiceStream {
    fn recv(&mut self) -> HubServiceRecvFuture<'_> {
        let rx = self.rx.clone();
        Box::pin(async move { rx.recv().await.ok() })
    }
}

impl Drop for MockServiceStream {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::Release);
    }
}

struct ChannelServiceBridge {
    rx: Mutex<Option<async_channel::Receiver<HubServiceEvent>>>,
    stream_dropped: Arc<AtomicBool>,
}

impl HubServiceBridge for ChannelServiceBridge {
    fn call_service(
        &self,
        service_id: &str,
        method: &str,
        payload_json: Vec<u8>,
    ) -> HubServiceFuture {
        let service_id = service_id.to_owned();
        let method = method.to_owned();
        Box::pin(async move {
            if service_id != "ai.agents.v1" || method != "get_snapshot" {
                return Err(ProtocolFault::new("PermissionDenied", "not allowlisted"));
            }
            Ok(ServiceResponse {
                call_id: "mock-call".to_owned(),
                ok: true,
                payload_json,
                error_code: None,
                error_message: None,
            })
        })
    }

    fn subscribe_service(
        &self,
        service_id: &str,
        topics: Vec<String>,
    ) -> std::result::Result<Box<dyn HubServiceStream>, ProtocolFault> {
        if service_id != "ai.agents.v1" || topics.iter().any(|topic| topic != "agents.updated") {
            return Err(ProtocolFault::new("PermissionDenied", "not allowlisted"));
        }
        let rx = self
            .rx
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| ProtocolFault::new("Busy", "already subscribed"))?;
        Ok(Box::new(MockServiceStream {
            rx,
            dropped: Arc::clone(&self.stream_dropped),
        }))
    }
}

#[compio::test]
async fn hub_server_without_service_bridge_omits_capability_and_rejects_calls() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("run");
    let (server, _handle) = HubServer::new(
        &runtime,
        Uuid::new_v4(),
        Uuid::new_v4(),
        Arc::new(RecordingActions::default()),
    )
    .unwrap();
    let (stop_tx, stop_rx) = async_channel::bounded(1);
    let (ready_tx, ready_rx) = async_channel::bounded(1);
    let server_task =
        compio::runtime::spawn(async move { server.run(stop_rx, Some(ready_tx)).await });
    ready_rx.recv().await.unwrap();

    let mut client = HubClient::connect(&runtime, "no-bridge").await.unwrap();
    assert!(!client.supports_services());
    let err = client
        .call_service("ai.agents.v1", "get_snapshot", b"{}".to_vec())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("UnsupportedCapability"));

    drop(client);
    drop(stop_tx);
    server_task.await.unwrap().unwrap();
}

#[compio::test]
async fn hub_service_bridge_routes_calls_streams_events_and_cleans_up_on_disconnect() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("run");
    let (event_tx, event_rx) = async_channel::bounded(8);
    let stream_dropped = Arc::new(AtomicBool::new(false));
    let bridge = Arc::new(ChannelServiceBridge {
        rx: Mutex::new(Some(event_rx)),
        stream_dropped: Arc::clone(&stream_dropped),
    });

    let (server, handle) = HubServer::new(
        &runtime,
        Uuid::new_v4(),
        Uuid::new_v4(),
        Arc::new(RecordingActions::default()),
    )
    .unwrap();
    handle.set_service_bridge(bridge);
    let (stop_tx, stop_rx) = async_channel::bounded(1);
    let (ready_tx, ready_rx) = async_channel::bounded(1);
    let server_task =
        compio::runtime::spawn(async move { server.run(stop_rx, Some(ready_tx)).await });
    ready_rx.recv().await.unwrap();

    let mut client = HubClient::connect(&runtime, "bridge-client").await.unwrap();
    assert!(client.supports_services());

    // Allowed call round-trips payload.
    let resp = client
        .call_service("ai.agents.v1", "get_snapshot", br#"{"ok":true}"#.to_vec())
        .await
        .unwrap();
    assert!(resp.ok);
    assert_eq!(resp.payload_json, br#"{"ok":true}"#);

    // Denied call surfaces PermissionDenied.
    let err = client
        .call_service("code.guide.v1", "status", b"{}".to_vec())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("PermissionDenied"));

    // Subscribe streams ProviderChanged and Events, then drops stream on disconnect.
    let mut sub = client
        .subscribe_service("ai.agents.v1", vec!["agents.updated".to_owned()])
        .await
        .unwrap();

    let expected_prov = ServiceProviderChanged {
        service_id: "ai.agents.v1".to_owned(),
        available: true,
        provider_plugin_id: Some("corvid.ai-agents".to_owned()),
        host_id: None,
    };
    event_tx
        .send(HubServiceEvent::ProviderChanged(expected_prov.clone()))
        .await
        .unwrap();
    assert_eq!(
        sub.next_event().await.unwrap(),
        Some(HubServiceEvent::ProviderChanged(expected_prov))
    );

    let expected_batch = ServiceEventBatch {
        events: vec![ServiceEventItem {
            service_id: "ai.agents.v1".to_owned(),
            topic: "agents.updated".to_owned(),
            payload_json: br#"{"agents":[]}"#.to_vec(),
            sequence: 1,
            host_id: None,
        }],
    };
    event_tx
        .send(HubServiceEvent::Events(expected_batch.clone()))
        .await
        .unwrap();
    assert_eq!(
        sub.next_event().await.unwrap(),
        Some(HubServiceEvent::Events(expected_batch))
    );

    drop(sub);
    let mut cleaned = false;
    for _ in 0..50 {
        if stream_dropped.load(Ordering::Acquire) {
            cleaned = true;
            break;
        }
        compio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        cleaned,
        "service stream must be dropped after client disconnect"
    );

    drop(stop_tx);
    server_task.await.unwrap().unwrap();
}
