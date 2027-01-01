use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use corvid_ai_agents::{AI_AGENTS_PLUGIN_ID, REQUIRED_PERMISSIONS, run_with_client};
use corvid_extension_host::{
    ExtensionRegistry, ExtensionServer, ExtensionServerHandle, PluginScope, ServiceEventReceiver,
    ServiceStreamItem,
};
use corvid_hub::{
    HostSnapshot, HubActionHandler, HubServer, HubServiceBridge, HubServiceEvent, HubServiceFuture,
    HubServiceRecvFuture, HubServiceStream, HubTerminalKey, HubTerminalRecord, HubTerminalTarget,
    UnavailableActions,
};
use corvid_plugin_sdk::HostClient;
use corvid_protocol::ProtocolFault;
use corvid_protocol::wire::{ProgramPhase, ProgramStatus};
use corvid_stream_deck::protocol::{
    ACTION_AGENT_SLOT, ACTION_FOCUS_NEXT, ACTION_HOSTS_STATUS, ACTION_QUEUE_PAGE, LaunchArgs,
};
use corvid_stream_deck::runtime::run_plugin;
use tungstenite::Message;
use uuid::Uuid;

struct RecordingActions {
    focused: Arc<Mutex<Vec<HubTerminalTarget>>>,
}

impl HubActionHandler for RecordingActions {
    fn focus_terminal(&self, target: HubTerminalTarget) -> Result<(), (String, String)> {
        self.focused.lock().unwrap().push(target);
        Ok(())
    }
}

struct ExtServiceStream(ServiceEventReceiver);

impl HubServiceStream for ExtServiceStream {
    fn recv(&mut self) -> HubServiceRecvFuture<'_> {
        Box::pin(async move {
            match self.0.recv().await? {
                ServiceStreamItem::Events(batch) => Some(HubServiceEvent::Events(batch)),
                ServiceStreamItem::ProviderChanged(changed) => {
                    Some(HubServiceEvent::ProviderChanged(changed))
                }
            }
        })
    }
}

struct TestHubServiceBridge {
    extension_handle: ExtensionServerHandle,
}

impl HubServiceBridge for TestHubServiceBridge {
    fn call_service(
        &self,
        service_id: &str,
        method: &str,
        payload_json: Vec<u8>,
    ) -> HubServiceFuture {
        let handle = self.extension_handle.clone();
        let service_id = service_id.to_owned();
        let method = method.to_owned();
        Box::pin(async move {
            handle
                .call_service_from_host("corvid.hub-external", &service_id, &method, payload_json)
                .await
        })
    }

    fn subscribe_service(
        &self,
        service_id: &str,
        topics: Vec<String>,
    ) -> Result<Box<dyn HubServiceStream>, ProtocolFault> {
        let rx = self
            .extension_handle
            .subscribe_service_stream(service_id, topics)?;
        Ok(Box::new(ExtServiceStream(rx)))
    }
}

fn make_terminal(
    host_id: Uuid,
    epoch: Uuid,
    terminal_id: Uuid,
    pane_id: Uuid,
    title: &str,
    phase: ProgramPhase,
    observed_ms: u64,
) -> (HubTerminalKey, HubTerminalRecord) {
    let key = HubTerminalKey {
        host_id,
        epoch,
        pane_id,
    };
    let record = HubTerminalRecord {
        key,
        terminal_id: Some(terminal_id),
        workspace_id: Uuid::new_v4(),
        tab_id: Uuid::new_v4(),
        workspace_label: None,
        pane_title: Some(title.to_owned()),
        is_live: true,
        program_status: Some(ProgramStatus {
            phase: phase as i32,
            app: "claude".into(),
            osc_7501: true,
            ..Default::default()
        }),
        program_resume: None,
        reported_directory: None,
        execution_context: None,
        user_vars: Vec::new(),
        program_status_observed_unix_ms: Some(observed_ms),
        last_input_unix_ms: None,
        last_notification: None,
        process: None,
    };
    (key, record)
}

fn decode_svg(msg: &serde_json::Value) -> String {
    let uri = msg["payload"]["image"].as_str().expect("image data uri");
    let encoded = uri
        .strip_prefix("data:image/svg+xml;base64,")
        .expect("svg base64 prefix");
    let bytes = BASE64_STANDARD.decode(encoded).expect("valid base64");
    String::from_utf8(bytes).expect("utf-8 svg")
}

fn read_until_image<F>(
    ws: &mut tungstenite::WebSocket<std::net::TcpStream>,
    context: &str,
    predicate: F,
    timeout: Duration,
) -> String
where
    F: Fn(&str) -> bool,
{
    let deadline = Instant::now() + timeout;
    let mut seen: Vec<String> = Vec::new();
    while Instant::now() < deadline {
        match ws.read() {
            Ok(Message::Text(text)) => {
                let value: serde_json::Value = serde_json::from_str(text.as_str()).unwrap();
                if value["event"] == "setImage" && value["context"] == context {
                    let svg = decode_svg(&value);
                    if predicate(&svg) {
                        return svg;
                    }
                    seen.push(svg);
                } else {
                    seen.push(text.as_str().to_owned());
                }
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(err))
                if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(err) => panic!("unexpected mock WS read error: {err}"),
        }
    }
    panic!("timed out waiting for matching setImage on {context}; seen={seen:#?}");
}

#[test]
fn stream_deck_e2e_registers_projects_focuses_pins_and_pages_over_hub_bridge() {
    let dir = tempfile::tempdir().unwrap();
    // Do not pre-create hub_dir or ext_dir so Windows private directory creation succeeds.
    let hub_dir = dir.path().join("hub");
    let ext_dir = dir.path().join("ext");
    let plugins_dir = dir.path().join("plugins");
    let ai_dir = plugins_dir.join("ai-agents");
    std::fs::create_dir_all(&ai_dir).unwrap();
    std::fs::write(
        ai_dir.join("plugin.json"),
        include_str!("../../ai-agents/plugin.json"),
    )
    .unwrap();

    let registry = ExtensionRegistry::discover_in_dirs_for_scope(
        &[plugins_dir],
        &[],
        None,
        PluginScope::Local,
    );

    let focused = Arc::new(Mutex::new(Vec::new()));
    let (hub_server, hub_handle) = HubServer::new(
        &hub_dir,
        Uuid::new_v4(),
        Uuid::new_v4(),
        Arc::new(RecordingActions {
            focused: focused.clone(),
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
    let term_1 = Uuid::new_v4();
    let pane_1 = Uuid::new_v4();
    let term_2 = Uuid::new_v4();
    let pane_2 = Uuid::new_v4();
    let term_3 = Uuid::new_v4();
    let pane_3 = Uuid::new_v4();

    let (k1, r1) = make_terminal(
        host_a,
        epoch_a,
        term_1,
        pane_1,
        "Alpha",
        ProgramPhase::Blocked,
        1_000,
    );
    let (k2, r2) = make_terminal(
        host_a,
        epoch_a,
        term_2,
        pane_2,
        "Beta",
        ProgramPhase::Working,
        2_000,
    );
    hub_handle.upsert_host_snapshot(
        host_a,
        "local".to_owned(),
        HostSnapshot {
            epoch: epoch_a,
            sequence: 1,
            terminals: BTreeMap::from([(k1, r1.clone()), (k2, r2.clone())]),
        },
    );

    let (ext_server, ext_handle, _ext_events) =
        ExtensionServer::new(&ext_dir, registry, Uuid::new_v4(), Uuid::new_v4()).unwrap();
    ext_handle.set_hub(hub_handle.clone(), Arc::new(UnavailableActions));
    hub_handle.set_service_bridge(Arc::new(TestHubServiceBridge {
        extension_handle: ext_handle.clone(),
    }));
    let (ext_stop_tx, ext_stop_rx) = async_channel::bounded(1);
    let (ext_ready_tx, ext_ready_rx) = async_channel::bounded(1);
    let ext_thread = std::thread::spawn(move || {
        compio::runtime::Runtime::new()
            .unwrap()
            .block_on(ext_server.run(ext_stop_rx, Some(ext_ready_tx)))
    });
    ext_ready_rx.recv_blocking().unwrap();

    let (ai_client, ai_events) =
        HostClient::connect(&ext_dir, AI_AGENTS_PLUGIN_ID, "0.1.0", REQUIRED_PERMISSIONS).unwrap();
    let ai_thread = std::thread::spawn(move || {
        let _ = run_with_client(ai_client, ai_events, None);
    });

    // Bind a mock Elgato Stream Deck WebSocket host on loopback.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let hub_dir_for_plugin = hub_dir.clone();
    let plugin_thread = std::thread::spawn(move || {
        run_plugin(LaunchArgs {
            port,
            plugin_uuid: "test-plugin-uuid".to_owned(),
            register_event: "registerPlugin".to_owned(),
            info: "{}".to_owned(),
            runtime_dir: Some(hub_dir_for_plugin),
        })
    });

    let (stream, _) = listener.accept().unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let mut ws = tungstenite::accept(stream).unwrap();

    // 1. Expect registerPlugin handshake.
    let reg_msg: serde_json::Value = match ws.read().unwrap() {
        Message::Text(text) => serde_json::from_str(text.as_str()).unwrap(),
        other => panic!("expected register text message, got {other:?}"),
    };
    assert_eq!(reg_msg["event"], "registerPlugin");
    assert_eq!(reg_msg["uuid"], "test-plugin-uuid");

    // 2. Send a burst of willAppear events (capacity = 2 Agent Slots + Queue + Focus Next + Hosts).
    for (action, context, col) in [
        (ACTION_AGENT_SLOT, "slot-0", 0),
        (ACTION_AGENT_SLOT, "slot-1", 1),
        (ACTION_QUEUE_PAGE, "queue-0", 2),
        (ACTION_FOCUS_NEXT, "next-0", 3),
        (ACTION_HOSTS_STATUS, "hosts-0", 4),
    ] {
        let msg = serde_json::json!({
            "action": action,
            "event": "willAppear",
            "context": context,
            "device": "dev-1",
            "payload": {
                "coordinates": { "column": col, "row": 0 },
                "settings": {}
            }
        });
        ws.send(Message::Text(msg.to_string().into())).unwrap();
    }

    // 3. Wait for Alpha to appear in slot-0 via Hub bridge + ai-agents projection.
    let slot0_svg = read_until_image(
        &mut ws,
        "slot-0",
        |svg| svg.contains("Alpha") && svg.contains("Needs input"),
        Duration::from_secs(10),
    );
    assert!(!slot0_svg.contains(r#"data-role="pin""#));

    // 4. Short press slot-0 -> focuses exact terminal (host_a, epoch_a, term_1).
    for event in ["keyDown", "keyUp"] {
        let msg = serde_json::json!({
            "action": ACTION_AGENT_SLOT,
            "event": event,
            "context": "slot-0",
            "device": "dev-1",
            "payload": {}
        });
        ws.send(Message::Text(msg.to_string().into())).unwrap();
    }
    let focus_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let recorded = focused.lock().unwrap().clone();
        if !recorded.is_empty() {
            assert_eq!(recorded[0].host_id, host_a);
            assert_eq!(recorded[0].epoch, epoch_a);
            assert_eq!(recorded[0].terminal_id, term_1);
            break;
        }
        assert!(
            Instant::now() < focus_deadline,
            "timed out waiting for focus_terminal"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // 5. Long press slot-0 (550ms) -> pins Alpha via hub bridge and re-renders pin badge.
    ws.send(Message::Text(
        serde_json::json!({
            "action": ACTION_AGENT_SLOT,
            "event": "keyDown",
            "context": "slot-0",
            "device": "dev-1",
            "payload": {}
        })
        .to_string()
        .into(),
    ))
    .unwrap();
    std::thread::sleep(Duration::from_millis(550));
    ws.send(Message::Text(
        serde_json::json!({
            "action": ACTION_AGENT_SLOT,
            "event": "keyUp",
            "context": "slot-0",
            "device": "dev-1",
            "payload": {}
        })
        .to_string()
        .into(),
    ))
    .unwrap();
    let pinned_svg = read_until_image(
        &mut ws,
        "slot-0",
        |svg| svg.contains("Alpha") && svg.contains(r#"data-role="pin""#),
        Duration::from_secs(10),
    );
    assert!(pinned_svg.contains(r#"data-role="pin""#));

    // 6. Add a 3rd live agent -> Queue shows +1 overflow; pressing Queue cycles to Page 2 showing Gamma.
    let (k3, r3) = make_terminal(
        host_a,
        epoch_a,
        term_3,
        pane_3,
        "Gamma",
        ProgramPhase::Idle,
        3_000,
    );
    hub_handle.upsert_host_snapshot(
        host_a,
        "local".to_owned(),
        HostSnapshot {
            epoch: epoch_a,
            sequence: 2,
            terminals: BTreeMap::from([(k1, r1), (k2, r2), (k3, r3)]),
        },
    );
    let queue_svg = read_until_image(
        &mut ws,
        "queue-0",
        |svg| svg.contains(">+1<"),
        Duration::from_secs(10),
    );
    assert!(queue_svg.contains(">+1<"));

    for event in ["keyDown", "keyUp"] {
        ws.send(Message::Text(
            serde_json::json!({
                "action": ACTION_QUEUE_PAGE,
                "event": event,
                "context": "queue-0",
                "device": "dev-1",
                "payload": {}
            })
            .to_string()
            .into(),
        ))
        .unwrap();
    }
    // Ready (Gamma, score 2.0) outranks Working (Beta, score 1.0), so Beta overflows to Page 2.
    let page2_svg = read_until_image(
        &mut ws,
        "slot-0",
        |svg| svg.contains("Beta") && svg.contains("Working"),
        Duration::from_secs(10),
    );
    assert!(page2_svg.contains("Beta"));

    // 7. Close WS -> plugin exits cleanly.
    let _ = ws.close(None);
    plugin_thread.join().unwrap().unwrap();

    let _ = ext_stop_tx.send_blocking(());
    let _ = hub_stop_tx.send_blocking(());
    let _ = ai_thread.join();
    let _ = ext_thread.join();
    let _ = hub_thread.join();
}
