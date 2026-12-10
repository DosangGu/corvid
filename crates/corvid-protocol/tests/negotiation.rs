use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    Attach, AttachRole, FocusAgentRequest, FocusSlot, GetCapabilities, GetPresentationAttention,
    GetPresentationRuns, GetPresentationSlots, InputChunk, ListHosts, OpenAgentDeck, Ping,
    ProviderAdapter, ProviderExecutionMode, ProviderProfile, StopAgentMonitor, UpgradeDaemon,
};
use corvid_protocol::{
    PeerRole, accept_hello, accept_hello_with_profiles, check_hello_result, decode_envelope, hello,
};
use prost::Message;
use prost::encoding::{WireType, encode_key, encode_varint};

#[test]
fn agent_restore_requires_interactive_role_capability_and_current_epoch() {
    let greeting = hello("hello".into(), Some("controller".into()), vec![]);
    let body = Body::RestoreWorkspace(corvid_protocol::wire::RestoreWorkspace {
        workspace_id: "workspace".into(),
        mode: corvid_protocol::wire::AgentRestoreMode::Resume as i32,
        ..Default::default()
    });
    for role in [
        PeerRole::Control,
        PeerRole::Presentation,
        PeerRole::Collector,
        PeerRole::Upgrade,
    ] {
        let (session, _) = accept_hello(
            &greeting,
            role,
            "host",
            "epoch",
            &[corvid_protocol::RESTORE_AGENTS_CAPABILITY],
        )
        .unwrap();
        assert_eq!(
            session
                .validate_request(&session.envelope(Some("restore".into()), body.clone()))
                .unwrap_err()
                .code,
            "UnsupportedCapability"
        );
    }
    let (session, _) = accept_hello(&greeting, PeerRole::Tui, "host", "epoch", &[]).unwrap();
    assert!(
        session
            .validate_request(&session.envelope(Some("restore".into()), body.clone()))
            .is_err()
    );
    let (session, _) = accept_hello(
        &greeting,
        PeerRole::Tui,
        "host",
        "epoch",
        &[corvid_protocol::RESTORE_AGENTS_CAPABILITY],
    )
    .unwrap();
    let mut request = session.envelope(Some("restore".into()), body);
    assert!(session.validate_request(&request).is_ok());
    request.server_epoch = Some("previous".into());
    assert_eq!(
        session.validate_request(&request).unwrap_err().code,
        "EpochMismatch"
    );
}

#[test]
fn tab_reorder_requires_a_capable_interactive_connection() {
    use corvid_protocol::REORDER_TAB_CAPABILITY;
    use corvid_protocol::wire::ReorderTab;

    let greeting = hello("hello".into(), Some("controller".into()), vec![]);
    for (role, capabilities) in [
        (PeerRole::Control, &[REORDER_TAB_CAPABILITY][..]),
        (PeerRole::Tui, &[]),
        (PeerRole::Tui, &[REORDER_TAB_CAPABILITY]),
    ] {
        let (session, _) = accept_hello(&greeting, role, "host", "epoch", capabilities).unwrap();
        let request = session.envelope(
            Some("reorder".into()),
            Body::ReorderTab(ReorderTab::default()),
        );
        assert_eq!(
            session.validate_request(&request).is_ok(),
            role == PeerRole::Tui && !capabilities.is_empty()
        );
    }
}

#[test]
fn newer_client_negotiates_supported_version_and_capabilities() {
    let mut request = hello(
        "req".into(),
        Some("controller".into()),
        vec!["ping.v1".into()],
    );
    request.protocol_minor = 8;
    let (server, reply) = accept_hello(
        &request,
        PeerRole::Control,
        "host",
        "epoch",
        &["ping.v1", "host.v1"],
    )
    .unwrap();
    assert_eq!(reply.protocol_minor, 0);
    let client = check_hello_result(&request, &reply, PeerRole::Control).unwrap();
    assert_eq!(client, server);
    assert_eq!(client.protocol_minor, reply.protocol_minor);

    let mut ping = client.envelope(Some("ping".into()), Body::Ping(Ping {}));
    assert!(server.validate_request(&ping).is_ok());
    ping.protocol_minor = request.protocol_minor;
    assert_eq!(
        server.validate_request(&ping).unwrap_err().code,
        "ProtocolMismatch"
    );
    ping.protocol_minor = client.protocol_minor;
    ping.server_epoch = Some("old-epoch".into());
    assert_eq!(
        server.validate_request(&ping).unwrap_err().code,
        "EpochMismatch"
    );
}

#[test]
fn a_hello_result_above_the_offered_minor_is_rejected() {
    let request = hello("hello".into(), None, vec![]);
    let (_, mut reply) = accept_hello(&request, PeerRole::Tui, "host", "epoch", &[]).unwrap();
    reply.protocol_minor = request.protocol_minor + 1;
    let fault = check_hello_result(&request, &reply, PeerRole::Tui).unwrap_err();
    assert_eq!(fault.code, "ProtocolMismatch");
}

#[test]
fn hello_preserves_an_additive_profile_and_rejects_duplicate_profile_identity() {
    let request = hello("hello".into(), Some("controller".into()), vec![]);
    let profile = ProviderProfile {
        provider: 101,
        version: "1.2.3".into(),
        adapter: Some(ProviderAdapter {
            mode: ProviderExecutionMode::InteractiveCli as i32,
            schema_revision: 1,
            ..Default::default()
        }),
    };
    let (_, mut reply) = accept_hello_with_profiles(
        &request,
        PeerRole::Control,
        "host",
        "epoch",
        &[],
        std::slice::from_ref(&profile),
        Some("1.2.3"),
    )
    .unwrap();
    let session = check_hello_result(&request, &reply, PeerRole::Control).unwrap();
    assert_eq!(session.daemon_version.as_deref(), Some("1.2.3"));
    assert_eq!(
        session.provider_profiles.as_slice(),
        std::slice::from_ref(&profile)
    );

    let Some(Body::HelloResult(description)) = &mut reply.body else {
        unreachable!()
    };
    description.provider_profiles.push(profile);
    assert_eq!(
        check_hello_result(&request, &reply, PeerRole::Control)
            .unwrap_err()
            .code,
        "InvalidMessage"
    );
}

#[test]
fn only_the_control_role_can_query_capabilities() {
    let request = hello("hello".into(), Some("controller".into()), vec![]);
    for role in [
        PeerRole::Control,
        PeerRole::Tui,
        PeerRole::Presentation,
        PeerRole::Collector,
    ] {
        let (session, _) = accept_hello(&request, role, "host", "epoch", &[]).unwrap();
        let request = session.envelope(
            Some("query".into()),
            Body::GetCapabilities(GetCapabilities {}),
        );
        assert_eq!(
            session.validate_request(&request).is_ok(),
            role == PeerRole::Control
        );
    }
}

#[test]
fn reports_missing_capability_and_version_without_granting_a_session() {
    let mut request = hello("req".into(), None, vec!["render.v1".into()]);
    let error = accept_hello(&request, PeerRole::Tui, "host", "epoch", &["ping.v1"]).unwrap_err();
    assert_eq!(error.code, "UnsupportedCapability");

    let Some(Body::Hello(body)) = &mut request.body else {
        unreachable!()
    };
    request.protocol_major = 2;
    body.supported_major_versions = vec![2];
    let error = accept_hello(&request, PeerRole::Tui, "host", "epoch", &["render.v1"]).unwrap_err();
    assert_eq!(error.code, "ProtocolMismatch");
    assert_eq!(error.supported_major_versions, [1]);
}

#[test]
fn unknown_body_and_attach_enum_cannot_select_a_default_action() {
    let request = hello("hello".into(), None, vec![]);
    let (session, _) = accept_hello(&request, PeerRole::Tui, "host", "epoch", &[]).unwrap();
    let mut attach = session.envelope(
        Some("attach".into()),
        Body::Attach(Attach {
            requested_role: 2000,
            ..Default::default()
        }),
    );
    assert_eq!(
        session.validate_request(&attach).unwrap_err().code,
        "UnsupportedCapability"
    );

    attach.body = None;
    let mut encoded = attach.encode_to_vec();
    encode_key(120, WireType::LengthDelimited, &mut encoded);
    encode_varint(0, &mut encoded);
    let decoded = decode_envelope(&encoded).unwrap();
    assert_eq!(
        session.validate_request(&decoded).unwrap_err().code,
        "UnsupportedCapability"
    );
}

#[test]
fn control_session_cannot_attach_submit_input_or_close_views() {
    let request = hello("hello".into(), Some("controller".into()), vec![]);
    let (session, _) = accept_hello(&request, PeerRole::Control, "host", "epoch", &[]).unwrap();
    let attach = session.envelope(
        Some("attach".into()),
        Body::Attach(Attach {
            requested_role: AttachRole::Writer as i32,
            ..Default::default()
        }),
    );
    assert_eq!(
        session.validate_request(&attach).unwrap_err().code,
        "UnsupportedCapability"
    );

    let input = session.envelope(
        Some("input".into()),
        Body::InputChunk(InputChunk {
            data: b"hello".to_vec(),
            ..Default::default()
        }),
    );
    assert_eq!(
        session.validate_request(&input).unwrap_err().code,
        "UnsupportedCapability"
    );
    let close = session.envelope(
        Some("close".into()),
        Body::CloseView(corvid_protocol::wire::CloseView::default()),
    );
    assert_eq!(
        session.validate_request(&close).unwrap_err().code,
        "UnsupportedCapability"
    );
}

#[test]
fn only_the_local_upgrade_role_accepts_daemon_upgrade() {
    let request = hello("hello".into(), Some("controller".into()), vec![]);
    for role in [
        PeerRole::Upgrade,
        PeerRole::Control,
        PeerRole::Tui,
        PeerRole::Collector,
        PeerRole::Presentation,
    ] {
        let (session, _) = accept_hello(&request, role, "host", "epoch", &[]).unwrap();
        let request = session.envelope(
            Some("upgrade".into()),
            Body::UpgradeDaemon(UpgradeDaemon::default()),
        );
        assert_eq!(
            session.validate_request(&request).is_ok(),
            role == PeerRole::Upgrade
        );
    }
}

#[test]
fn presentation_accepts_host_and_slot_requests_without_remote_control_or_terminal_input() {
    let request = hello("hello".into(), None, vec![]);
    let (session, _) =
        accept_hello(&request, PeerRole::Presentation, "host", "local-epoch", &[]).unwrap();
    for body in [
        Body::ListHosts(ListHosts {}),
        Body::GetPresentationSlots(GetPresentationSlots::default()),
        Body::GetPresentationRuns(GetPresentationRuns::default()),
        Body::WaitPresentationChange(corvid_protocol::wire::WaitPresentationChange::default()),
        Body::GetPresentationAttention(GetPresentationAttention {}),
        Body::FocusSlot(FocusSlot::default()),
        Body::StopAgentMonitor(StopAgentMonitor {}),
        Body::ReconnectAgentMonitor(corvid_protocol::wire::ReconnectAgentMonitor {}),
    ] {
        let request = session.envelope(Some("presentation".into()), body);
        assert!(session.validate_request(&request).is_ok());
    }
    for body in [
        Body::FocusAgent(FocusAgentRequest::default()),
        Body::InputChunk(InputChunk::default()),
        Body::OpenAgentDeck(OpenAgentDeck::default()),
    ] {
        let request = session.envelope(Some("presentation".into()), body);
        assert_eq!(
            session.validate_request(&request).unwrap_err().code,
            "UnsupportedCapability"
        );
    }

    let request = hello("hello".into(), Some("controller".into()), vec![]);
    let (session, _) =
        accept_hello(&request, PeerRole::Control, "host", "remote-epoch", &[]).unwrap();
    for body in [
        Body::ListHosts(ListHosts {}),
        Body::StopAgentMonitor(StopAgentMonitor {}),
        Body::ReconnectAgentMonitor(corvid_protocol::wire::ReconnectAgentMonitor {}),
        Body::FocusSlot(FocusSlot::default()),
        Body::GetPresentationAttention(GetPresentationAttention {}),
        Body::OpenAgentDeck(OpenAgentDeck::default()),
    ] {
        let request = session.envelope(Some("presentation".into()), body);
        assert_eq!(
            session.validate_request(&request).unwrap_err().code,
            "UnsupportedCapability"
        );
    }
}

#[test]
fn current_run_pages_are_only_available_to_presentation_peers() {
    for role in [
        PeerRole::Tui,
        PeerRole::Control,
        PeerRole::Collector,
        PeerRole::Upgrade,
    ] {
        let greeting = hello("hello".into(), Some("controller".into()), vec![]);
        let (session, _) = accept_hello(&greeting, role, "host", "epoch", &[]).unwrap();
        let body = Body::GetPresentationRuns(GetPresentationRuns::default());
        let request = session.envelope(Some("runs".into()), body);
        assert_eq!(
            session.validate_request(&request).unwrap_err().code,
            "UnsupportedCapability"
        );
    }
}

#[test]
fn handshake_exchanges_client_version_and_min_compatible_client_version() {
    let request = corvid_protocol::hello_with_version(
        "hello".into(),
        Some("controller".into()),
        vec![],
        Some("0.10.1".into()),
    );
    let (server, reply) = corvid_protocol::accept_hello_with_compatibility(
        &request,
        PeerRole::Control,
        "host",
        "epoch",
        &[],
        &[],
        Some("0.11.0"),
        Some("0.10.0"),
    )
    .unwrap();
    let client = check_hello_result(&request, &reply, PeerRole::Control).unwrap();

    assert_eq!(server.client_version.as_deref(), Some("0.10.1"));
    assert_eq!(
        server.min_compatible_client_version.as_deref(),
        Some("0.10.0")
    );
    assert_eq!(client.client_version.as_deref(), Some("0.10.1"));
    assert_eq!(client.daemon_version.as_deref(), Some("0.11.0"));
    assert_eq!(
        client.min_compatible_client_version.as_deref(),
        Some("0.10.0")
    );
}

#[test]
fn daemon_rejects_client_below_min_compatible_version() {
    let request =
        corvid_protocol::hello_with_version("hello".into(), None, vec![], Some("0.9.0".into()));
    let fault = corvid_protocol::accept_hello_with_compatibility(
        &request,
        PeerRole::Tui,
        "host",
        "epoch",
        &[],
        &[],
        Some("0.11.0"),
        Some("0.10.0"),
    )
    .unwrap_err();

    assert_eq!(fault.code, corvid_protocol::CLIENT_UPGRADE_REQUIRED_CODE);
    assert_eq!(fault.daemon_version(), Some("0.11.0"));
    assert_eq!(fault.min_compatible_client_version(), Some("0.10.0"));

    // Wire round-trip preserves version metadata on RpcError.
    let wire = fault.clone().into_wire();
    let decoded = corvid_protocol::ProtocolFault::from_wire(&wire);
    assert_eq!(decoded, fault);
}

#[test]
fn legacy_client_omitting_client_version_respects_cutoff() {
    let legacy = corvid_protocol::hello_with_version("hello".into(), None, vec![], None);

    let accepted = corvid_protocol::accept_hello_with_compatibility(
        &legacy,
        PeerRole::Tui,
        "host",
        "epoch",
        &[],
        &[],
        Some("0.10.1"),
        Some("0.1.4"),
    );
    assert!(accepted.is_ok());

    let rejected = corvid_protocol::accept_hello_with_compatibility(
        &legacy,
        PeerRole::Tui,
        "host",
        "epoch",
        &[],
        &[],
        Some("0.12.0"),
        Some("0.11.0"),
    )
    .unwrap_err();
    assert_eq!(rejected.code, corvid_protocol::CLIENT_UPGRADE_REQUIRED_CODE);
}

#[test]
fn evaluate_compatibility_covers_all_four_outcomes() {
    let base_request = hello("hello".into(), None, vec![]);
    let (mut session, _) =
        accept_hello(&base_request, PeerRole::Tui, "host", "epoch", &[]).unwrap();

    // 1. Same version or newer daemon -> CompatibleCurrent (no downgrade)
    session.daemon_version = Some("0.10.1".into());
    assert_eq!(
        corvid_protocol::evaluate_compatibility("0.10.1", "0.9.0", &session),
        corvid_protocol::CompatibilityStatus::CompatibleCurrent
    );
    session.daemon_version = Some("0.12.0".into());
    assert_eq!(
        corvid_protocol::evaluate_compatibility("0.10.1", "0.9.0", &session),
        corvid_protocol::CompatibilityStatus::CompatibleCurrent
    );

    // 2. Older daemon within compatibility range -> CompatibleUpgradeAvailable
    session.daemon_version = Some("0.9.5".into());
    assert_eq!(
        corvid_protocol::evaluate_compatibility("0.10.1", "0.9.0", &session),
        corvid_protocol::CompatibilityStatus::CompatibleUpgradeAvailable {
            running_version: "0.9.5".into(),
            target_version: "0.10.1".into(),
        }
    );

    // 3. Daemon below min_compatible_daemon_version -> IncompatibleDaemonTooOld
    session.daemon_version = Some("0.8.9".into());
    assert_eq!(
        corvid_protocol::evaluate_compatibility("0.10.1", "0.9.0", &session),
        corvid_protocol::CompatibilityStatus::IncompatibleDaemonTooOld {
            running_version: Some("0.8.9".into()),
            min_compatible_version: "0.9.0".into(),
        }
    );

    // 4. Client below daemon's min_compatible_client_version -> IncompatibleClientTooOld
    session.daemon_version = Some("0.12.0".into());
    session.min_compatible_client_version = Some("0.11.0".into());
    assert_eq!(
        corvid_protocol::evaluate_compatibility("0.10.1", "0.9.0", &session),
        corvid_protocol::CompatibilityStatus::IncompatibleClientTooOld {
            client_version: "0.10.1".into(),
            daemon_version: Some("0.12.0".into()),
            min_compatible_version: "0.11.0".into(),
        }
    );
}

#[test]
fn hub_role_accepts_hub_queries_and_rejects_tui_input_and_attach() {
    let request = hello(
        "hub-hello".into(),
        Some("plugin-test".into()),
        vec![
            corvid_protocol::HUB_EVENTS_CAPABILITY.into(),
            corvid_protocol::HUB_ACTIONS_CAPABILITY.into(),
        ],
    );
    let (session, reply) = accept_hello(
        &request,
        PeerRole::Hub,
        "hub-host",
        "hub-epoch",
        &[
            corvid_protocol::HUB_EVENTS_CAPABILITY,
            corvid_protocol::HUB_ACTIONS_CAPABILITY,
        ],
    )
    .unwrap();
    let client_session = check_hello_result(&request, &reply, PeerRole::Hub).unwrap();
    assert_eq!(session.role, PeerRole::Hub);
    assert_eq!(client_session.role, PeerRole::Hub);

    assert!(
        session
            .validate_request(&session.envelope(
                Some("q1".into()),
                Body::ListHubHosts(corvid_protocol::wire::ListHubHosts {}),
            ))
            .is_ok()
    );
    assert!(
        session
            .validate_request(&session.envelope(
                Some("sub1".into()),
                Body::SubscribeHubEvents(corvid_protocol::wire::SubscribeHubEvents {
                    topics: vec![corvid_protocol::wire::HubTopic::Agents as i32],
                    replay_initial: true,
                }),
            ))
            .is_ok()
    );
    assert!(
        session
            .validate_request(&session.envelope(
                Some("bad-input".into()),
                Body::InputChunk(corvid_protocol::wire::InputChunk::default()),
            ))
            .is_err()
    );
    assert!(
        session
            .validate_request(&session.envelope(
                Some("bad-attach".into()),
                Body::Attach(corvid_protocol::wire::Attach::default()),
            ))
            .is_err()
    );
}

#[test]
fn extension_role_accepts_extension_rpcs_and_rejects_pty_input_and_attach() {
    let request = hello(
        "ext-hello".into(),
        Some("corvid.agent-deck".into()),
        vec![
            corvid_protocol::EXTENSION_HOST_CAPABILITY.into(),
            corvid_protocol::DESKTOP_FOCUS_TARGET_CAPABILITY.into(),
        ],
    );
    let (session, reply) = accept_hello(
        &request,
        PeerRole::Extension,
        "desktop-host",
        "desktop-epoch",
        &[
            corvid_protocol::EXTENSION_HOST_CAPABILITY,
            corvid_protocol::DESKTOP_FOCUS_TARGET_CAPABILITY,
        ],
    )
    .unwrap();
    let client_session = check_hello_result(&request, &reply, PeerRole::Extension).unwrap();
    assert_eq!(session.role, PeerRole::Extension);
    assert_eq!(client_session.role, PeerRole::Extension);

    assert!(
        session
            .validate_request(&session.envelope(
                Some("reg-1".into()),
                Body::RegisterPlugin(corvid_protocol::wire::RegisterPlugin {
                    plugin_id: "corvid.agent-deck".into(),
                    plugin_version: "0.13.3".into(),
                    requested_permissions: vec!["ui.toolbar".into()],
                    auth_token: None,
                }),
            ))
            .is_ok()
    );
    assert!(
        session
            .validate_request(&session.envelope(
                Some("tb-1".into()),
                Body::UpsertToolbarItem(corvid_protocol::wire::UpsertToolbarItem {
                    plugin_id: "corvid.agent-deck".into(),
                    item_id: "agents".into(),
                    label: "Agents".into(),
                    badge_count: 1,
                    highlighted: true,
                    action_id: "open_surface".into(),
                }),
            ))
            .is_ok()
    );
    assert!(
        session
            .validate_request(&session.envelope(
                Some("bad-input".into()),
                Body::InputChunk(corvid_protocol::wire::InputChunk::default()),
            ))
            .is_err()
    );
    assert!(
        session
            .validate_request(&session.envelope(
                Some("bad-attach".into()),
                Body::Attach(corvid_protocol::wire::Attach::default()),
            ))
            .is_err()
    );
}

#[test]
fn restart_terminal_is_tui_only_and_terminal_state_carries_host_outdated() {
    use prost::Message as _;

    let tui_req = hello(
        "tui-hello".into(),
        None,
        vec![corvid_protocol::TERMINAL_HOST_RESTART_CAPABILITY.into()],
    );
    let (tui_session, _) = accept_hello(
        &tui_req,
        PeerRole::Tui,
        "host-1",
        "epoch-1",
        &[corvid_protocol::TERMINAL_HOST_RESTART_CAPABILITY],
    )
    .unwrap();
    let restart_env = tui_session.envelope(
        Some("restart-1".into()),
        Body::RestartTerminal(corvid_protocol::wire::RestartTerminal {
            expected_view_revision: Some(1),
            location: Some(corvid_protocol::wire::ViewSelection {
                workspace_id: "w".into(),
                tab_id: "t".into(),
                pane_id: "p".into(),
            }),
        }),
    );
    assert!(tui_session.validate_request(&restart_env).is_ok());

    let ctrl_req = hello("ctrl-hello".into(), Some("ctrl-1".into()), Vec::new());
    let (ctrl_session, _) =
        accept_hello(&ctrl_req, PeerRole::Control, "host-1", "epoch-1", &[]).unwrap();
    let bad_ctrl = ctrl_session.envelope(
        Some("bad-restart".into()),
        Body::RestartTerminal(corvid_protocol::wire::RestartTerminal::default()),
    );
    assert!(ctrl_session.validate_request(&bad_ctrl).is_err());

    let state = corvid_protocol::wire::TerminalState {
        terminal_id: "term-1".into(),
        host_version: Some("0.8.2".into()),
        host_outdated: true,
        ..Default::default()
    };
    let decoded =
        corvid_protocol::wire::TerminalState::decode(state.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded.host_version.as_deref(), Some("0.8.2"));
    assert!(decoded.host_outdated);
}
