mod common;

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Stdio;

use corvid_async::io::{AsyncReadExt, AsyncWriteExt};
use corvid_async::time::timeout;
use corvid_protocol::snapshot::{SnapshotAssembler, WATCH_CAPABILITY};
#[cfg(unix)]
use corvid_protocol::unix::{RuntimeDir, SocketRole};
#[cfg(windows)]
use corvid_protocol::windows::{DaemonPipe, StateDirectory};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    Attach, AttachRole, Detach, FrameApplied, GetCapabilities, GetHost, HostInfo, LaunchCommand,
    Ping, ReadTerminalHistory, SnapshotWatch, Viewport,
};
use corvid_protocol::{
    CAPABILITY_QUERY, CLIPBOARD_WRITE_CAPABILITY, FRAME_PREAMBLE, Frame, FrameRole, PROTOCOL_MAJOR,
    PeerRole, TERMINAL_HISTORY_CAPABILITY, check_hello_result, decode_envelope, hello,
};
use uuid::Uuid;

use common::{WAIT, command, daemon, spawn_relay, start_daemon, temp_fixture_dir};

#[compio::test]
async fn relays_daemon_terminal_frames_without_an_outer_tty() {
    let temporary = temp_fixture_dir().unwrap();
    let runtime = temporary.path().join("runtime");
    let _daemon = daemon(&runtime, &temporary.path().join("state")).await;

    timeout(WAIT, async {
        let mut relay_cmd = command(&runtime);
        relay_cmd.arg("terminal-relay");
        let (mut relay, mut writer, mut reader) =
            spawn_relay(relay_cmd, FrameRole::StructuredOnly, FrameRole::TuiOutput)
                .await
                .unwrap();
        let greeting = hello(
            "greeting".into(),
            None,
            vec!["attach.v1".into(), "render.v1".into()],
        );
        writer.envelope(&greeting).await.unwrap();
        let session = check_hello_result(
            &greeting,
            &reader.next_envelope().await.unwrap().unwrap(),
            PeerRole::Tui,
        )
        .unwrap();
        #[cfg(not(windows))]
        let launch_argv = vec![
            b"/bin/sh".to_vec(),
            b"-c".to_vec(),
            b"printf '\\033[?1049h\\033[?1000h\\033[?1006hDAEMON-RELAY-READY\\n'; read answer; printf '\\033]52;c;aGVsbG8K7ZWc6riA\\007'; read again".to_vec(),
        ];
        #[cfg(windows)]
        let launch_argv = vec![
            b"powershell.exe".to_vec(),
            b"-NoLogo".to_vec(),
            b"-NoProfile".to_vec(),
            b"-Command".to_vec(),
            b"Add-Type -Name K -Namespace W -MemberDefinition '[DllImport(\"kernel32.dll\")]public static extern IntPtr GetStdHandle(int h);[DllImport(\"kernel32.dll\")]public static extern bool SetConsoleMode(IntPtr h,int m);'; [void][W.K]::SetConsoleMode([W.K]::GetStdHandle(-10),0x0203); [void][W.K]::SetConsoleMode([W.K]::GetStdHandle(-11),0x0005); $e=[char]27; $b=[char]7; [Console]::Write($e+'[?1049h'+$e+'[?1000h'+$e+'[?1006h'+('DAEMON-RELAY-'+'READY')+\"`r`n\"); $null=[Console]::ReadLine(); [Console]::Write($e+']52;c;aGVsbG8K7ZWc6riA'+$b); $null=[Console]::ReadLine()".to_vec(),
        ];
        let request = session.envelope(
            Some("attach".into()),
            Body::Attach(Attach {
                viewport: Some(Viewport {
                    rows: 24,
                    cols: 80,
                    cell_width_px: None,
                    cell_height_px: None,
                }),
                terminal_capabilities: vec!["legacy_vt.v1".into(), CLIPBOARD_WRITE_CAPABILITY.into()],
                requested_role: AttachRole::Writer as i32,
                launch: Some(LaunchCommand {
                    argv: launch_argv,
                    ..Default::default()
                }),
                ..Default::default()
            }),
        );
        writer.envelope(&request).await.unwrap();
        let reply = reader.next_envelope().await.unwrap().unwrap();
        let Some(Body::Attached(attached)) = reply.body else {
            panic!("expected attachment");
        };
        let mut rendered = Vec::new();
        loop {
            let Frame::Render(frame) = reader.next_frame().await.unwrap().unwrap() else {
                panic!("expected ANSI render")
            };
            rendered.extend_from_slice(&frame.ansi);
            let applied = corvid_protocol::wire::FrameApplied {
                render_generation: frame.header.render_generation,
                frame_id: frame.header.frame_id,
            };
            writer
                .envelope(&session.envelope(Some("applied".into()), Body::FrameApplied(applied)))
                .await
                .unwrap();
            if rendered
                .windows(b"DAEMON-RELAY-READY".len())
                .any(|w| w == b"DAEMON-RELAY-READY")
            {
                assert!(frame.header.alternate_screen.is_some());
                assert_eq!(frame.header.wheel_encoding(), corvid_protocol::wire::WheelEncoding::Sgr);
                break;
            }
        }
        #[cfg(not(windows))]
        let copy_input = b"copy\n".to_vec();
        #[cfg(windows)]
        let copy_input = b"copy\r\n".to_vec();
        writer
            .envelope(&session.envelope(
                Some("copy".into()),
                Body::InputChunk(corvid_protocol::wire::InputChunk {
                    route_token: attached.route_token.clone(),
                    input_sequence: 1,
                    data: copy_input,
                }),
            ))
            .await
            .unwrap();
        loop {
            match reader.next_frame().await.unwrap().unwrap() {
                Frame::Render(frame) => {
                    assert!(!frame.ansi.windows(4).any(|bytes| bytes == b"\x1b]52"));
                }
                Frame::Structured(bytes) => {
                    let envelope = corvid_protocol::decode_envelope(&bytes).unwrap();
                    let Some(Body::ClipboardWrite(write)) = envelope.body else {
                        panic!("expected clipboard write");
                    };
                    assert_eq!(write.route_token, attached.route_token);
                    assert_eq!(write.text, "hello\n한글");
                    break;
                }
            }
        }
        writer
            .envelope(&session.envelope(Some("detach".into()), Body::Detach(Detach {})))
            .await
            .unwrap();
        writer.shutdown().await.unwrap();
        drop(writer);
        assert!(relay.status().await.unwrap().success());
        let status = corvid_client::status(&runtime).await.unwrap();
        assert!(status.terminal_live);
    })
    .await
    .unwrap();
}

async fn local_host(runtime: &Path) -> String {
    let output = timeout(WAIT, command(runtime).args(["control", "host"]).output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[compio::test]
async fn daemon_restart_preserves_host_identity_and_changes_epoch() {
    let temporary = temp_fixture_dir().unwrap();
    let runtime = temporary.path().join("runtime");
    let state = temporary.path().join("state/corvid");
    let mut first = daemon(&runtime, &state).await;
    let first_identity = local_host(&runtime).await;

    let identity_file = state.join("identity.json");
    #[cfg(unix)]
    {
        let permissions = fs::metadata(&identity_file).unwrap().permissions().mode();
        assert_eq!(permissions & 0o777, 0o600);
    }
    #[cfg(windows)]
    assert!(
        StateDirectory::open(&state)
            .unwrap()
            .read_private_file("identity.json", 64 * 1024)
            .unwrap()
            .is_some()
    );
    let duplicate = command(&runtime)
        .arg("daemon")
        .arg("--state-dir")
        .arg(&state)
        .output()
        .await
        .unwrap();
    assert!(!duplicate.status.success());
    assert_eq!(first_identity, local_host(&runtime).await);

    common::stop_daemon(&mut first, &runtime).await;
    let mut second = daemon(&runtime, &state).await;
    let second_identity = local_host(&runtime).await;
    assert_eq!(
        first_identity.lines().next(),
        second_identity.lines().next()
    );
    assert_ne!(
        first_identity.lines().nth(1),
        second_identity.lines().nth(1)
    );
    common::stop_daemon(&mut second, &runtime).await;

    fs::write(&identity_file, b"{incomplete").unwrap();
    let result = command(&runtime)
        .arg("daemon")
        .arg("--state-dir")
        .arg(&state)
        .output()
        .await
        .unwrap();
    assert!(!result.status.success());
    assert_eq!(fs::read(identity_file).unwrap(), b"{incomplete");
}

#[compio::test]
async fn relays_real_control_session_over_binary_stdio() {
    let temporary = temp_fixture_dir().unwrap();
    let runtime = temporary.path().join("runtime");
    let probe = temporary.path().join("provider-launched");
    for provider in ["claude", "codex"] {
        #[cfg(not(windows))]
        {
            let executable = temporary.path().join(provider);
            fs::write(
                &executable,
                b"#!/bin/sh\nprintf 'launched\\n' > \"$CORVID_TEST_PROBE\"\nexit 1\n",
            )
            .unwrap();
            fs::set_permissions(executable, fs::Permissions::from_mode(0o700)).unwrap();
        }
        #[cfg(windows)]
        {
            let executable = temporary.path().join(format!("{provider}.cmd"));
            fs::write(
                &executable,
                b"@echo launched > \"%CORVID_TEST_PROBE%\"\r\n@exit /b 1\r\n",
            )
            .unwrap();
        }
    }
    let mut daemon_command = command(&runtime);
    daemon_command
        .env("PATH", temporary.path())
        .env("CORVID_TEST_PROBE", &probe);
    let _daemon = start_daemon(daemon_command, &runtime, &temporary.path().join("state")).await;

    timeout(WAIT, async {
        let mut relay_cmd = command(&runtime);
        relay_cmd.args(["control", "--stdio"]);
        let (mut relay, mut writer, mut reader) = spawn_relay(
            relay_cmd,
            FrameRole::StructuredOnly,
            FrameRole::StructuredOnly,
        )
        .await
        .unwrap();

        let hello = hello(
            "greeting".into(),
            Some("test-controller".into()),
            vec!["host.v1".into(), CAPABILITY_QUERY.into()],
        );
        writer.envelope(&hello).await.unwrap();
        let reply = reader.next_envelope().await.unwrap().unwrap();
        let session = check_hello_result(&hello, &reply, PeerRole::Control).unwrap();
        let request = session.envelope(
            Some("features".into()),
            Body::GetCapabilities(GetCapabilities {}),
        );
        writer.envelope(&request).await.unwrap();
        let reply = reader.next_envelope().await.unwrap().unwrap();
        session.validate_scope(&reply).unwrap();
        assert_eq!(reply.request_id.as_deref(), Some("features"));
        assert_eq!(reply.body, Some(Body::Capabilities(session.description())));

        let request = session.envelope(Some("host".into()), Body::GetHost(GetHost {}));
        writer.envelope(&request).await.unwrap();
        writer.shutdown().await.unwrap();
        drop(writer);
        let reply = reader.next_envelope().await.unwrap().unwrap();
        assert_eq!(reply.request_id.as_deref(), Some("host"));
        assert_eq!(
            reply.body,
            Some(Body::HostInfo(HostInfo {
                host_id: session.host_id,
                server_epoch: session.server_epoch,
            }))
        );
        assert!(reader.next_envelope().await.unwrap().is_none());
        assert!(relay.status().await.unwrap().success());

        #[cfg(not(windows))]
        let output = command(&runtime)
            .args(["control", "capabilities"])
            .output()
            .await
            .unwrap();
        #[cfg(windows)]
        let output = command(&runtime)
            .args(["control", "ping"])
            .output()
            .await
            .unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        let snap = corvid_client::snapshot(&runtime).await.unwrap();
        assert!(snap.snapshot().entities().all(|entity| !matches!(
            &entity.body,
            Some(corvid_protocol::wire::snapshot_entity::Body::Terminal(_))
                | Some(corvid_protocol::wire::snapshot_entity::Body::Attention(_))
        )));
        assert!(
            !probe.exists(),
            "capability discovery launched a provider executable"
        );
    })
    .await
    .unwrap();
}

#[compio::test]
async fn relays_a_complete_watch_setup_and_heartbeat_over_stdio() {
    let temporary = temp_fixture_dir().unwrap();
    let runtime = temporary.path().join("runtime");
    let _daemon = daemon(&runtime, &temporary.path().join("state")).await;

    timeout(WAIT, async {
        let mut relay_cmd = command(&runtime);
        relay_cmd.args(["control", "--stdio"]);
        let (mut relay, mut writer, mut reader) = spawn_relay(
            relay_cmd,
            FrameRole::StructuredOnly,
            FrameRole::StructuredOnly,
        )
        .await
        .unwrap();
        let greeting = hello(
            "hello".into(),
            Some("watch-controller".into()),
            vec![WATCH_CAPABILITY.into()],
        );
        writer.envelope(&greeting).await.unwrap();
        let reply = reader.next_envelope().await.unwrap().unwrap();
        let session = check_hello_result(&greeting, &reply, PeerRole::Control).unwrap();

        let mut assembler = SnapshotAssembler::new(session.clone(), "watch".to_owned(), true);
        let request = session.envelope(
            Some("watch".into()),
            Body::SnapshotWatch(SnapshotWatch::default()),
        );
        writer.envelope(&request).await.unwrap();
        let snapshot = loop {
            let frame = reader.next_envelope().await.unwrap().unwrap();
            if let Some(snapshot) = assembler.push(frame).unwrap() {
                break snapshot;
            }
        };
        assert_eq!(snapshot.snapshot().sequence(), 0);
        assert_eq!(snapshot.snapshot().entities().count(), 1);
        assert!(snapshot.subscription_id().is_some());

        let ping = session.envelope(Some("ping".into()), Body::Ping(Ping {}));
        writer.envelope(&ping).await.unwrap();
        let pong = reader.next_envelope().await.unwrap().unwrap();
        assert!(matches!(pong.body, Some(Body::Pong(_))));
        assert_eq!(pong.request_id, ping.request_id);
        assert!(pong.subscription_id.is_none());

        writer.shutdown().await.unwrap();
        drop(writer);
        assert!(reader.next_envelope().await.unwrap().is_none());
        assert!(relay.status().await.unwrap().success());
    })
    .await
    .unwrap();
}

#[compio::test]
async fn terminal_relay_exits_cleanly_on_client_eof() {
    let temporary = temp_fixture_dir().unwrap();
    let runtime = temporary.path().join("runtime");
    let _daemon = daemon(&runtime, &temporary.path().join("state")).await;

    timeout(WAIT, async {
        let mut relay_cmd = command(&runtime);
        relay_cmd.arg("terminal-relay");
        let (mut relay, mut writer, mut reader) =
            spawn_relay(relay_cmd, FrameRole::StructuredOnly, FrameRole::TuiOutput)
                .await
                .unwrap();
        let greeting = hello("tui-eof".into(), None, vec!["attach.v1".into()]);
        writer.envelope(&greeting).await.unwrap();
        let reply = reader.next_envelope().await.unwrap().unwrap();
        let session = check_hello_result(&greeting, &reply, PeerRole::Tui).unwrap();

        let browse = session.envelope(
            Some("browse".into()),
            Body::BrowseDirectories(corvid_protocol::wire::BrowseDirectories {
                path: temporary.path().to_string_lossy().into_owned(),
                complete: false,
                show_hidden: false,
                validate_only: true,
            }),
        );
        writer.envelope(&browse).await.unwrap();
        let listing = reader.next_envelope().await.unwrap().unwrap();
        assert!(matches!(listing.body, Some(Body::DirectoryListing(_))));
        assert_eq!(listing.request_id, browse.request_id);

        writer.shutdown().await.unwrap();
        drop(writer);
        assert!(reader.next_envelope().await.unwrap().is_none());
        assert!(relay.status().await.unwrap().success());
        assert!(corvid_client::ping(&runtime).await.is_ok());
    })
    .await
    .unwrap();
}

#[compio::test]
async fn relay_reports_unavailable_without_creating_runtime_directory() {
    let temporary = temp_fixture_dir().unwrap();
    let runtime = temporary.path().join("missing");
    timeout(WAIT, async {
        let mut relay_cmd = command(&runtime);
        relay_cmd.args(["control", "--stdio"]).stderr(Stdio::null());
        let (mut relay, mut writer, mut reader) = spawn_relay(
            relay_cmd,
            FrameRole::StructuredOnly,
            FrameRole::StructuredOnly,
        )
        .await
        .unwrap();
        let greeting = hello(
            "unavailable".into(),
            Some("test-controller".into()),
            Vec::new(),
        );
        writer.envelope(&greeting).await.unwrap();
        let reply = reader.next_envelope().await.unwrap().unwrap();
        let error = check_hello_result(&greeting, &reply, PeerRole::Control).unwrap_err();
        assert_eq!(error.code, "DaemonUnavailable");
        assert!(!relay.status().await.unwrap().success());
        assert!(!runtime.exists());
    })
    .await
    .unwrap();
}

#[compio::test]
async fn incompatible_daemon_framing_is_reported_locally_and_through_the_relay() {
    let temporary = temp_fixture_dir().unwrap();
    let runtime = temporary.path().join("runtime");
    #[cfg(unix)]
    let directory = RuntimeDir::create(&runtime).unwrap();
    #[cfg(unix)]
    let _instance = directory.lock_instance().unwrap();
    #[cfg(unix)]
    let socket = _instance.bind(SocketRole::Control).await.unwrap();
    #[cfg(windows)]
    let (mut socket, _instance) = {
        let directory = StateDirectory::create_all(&runtime).unwrap();
        let instance = directory.lock_instance().unwrap();
        let socket = DaemonPipe::Control.bind_compio(&directory).unwrap();
        (socket, instance)
    };
    let legacy = async {
        for _ in 0..2 {
            #[cfg(unix)]
            let peer = socket.accept().await.unwrap().unwrap();
            #[cfg(windows)]
            let peer = socket.accept().await.unwrap();
            let mut peer = corvid_async::io::adapt(peer);
            peer.write_all(b"CRV0").await.unwrap();
            peer.flush().await.unwrap();

            let mut received = Vec::new();
            peer.read_to_end(&mut received).await.unwrap();
            assert_eq!(received, FRAME_PREAMBLE);
        }
    };

    let client = async {
        let local = command(&runtime)
            .args(["control", "host"])
            .output()
            .await
            .unwrap();
        assert!(!local.status.success());
        assert!(local.stdout.is_empty());
        let stderr = String::from_utf8(local.stderr).unwrap();
        assert!(stderr.contains("ProtocolMismatch") && stderr.contains("unsupported framing"));

        let mut relay_cmd = command(&runtime);
        relay_cmd.args(["control", "--stdio"]).stderr(Stdio::null());
        let (mut relay, mut writer, mut reader) = spawn_relay(
            relay_cmd,
            FrameRole::StructuredOnly,
            FrameRole::StructuredOnly,
        )
        .await
        .unwrap();
        let greeting = hello("legacy".into(), Some("test-controller".into()), vec![]);
        writer.envelope(&greeting).await.unwrap();
        let reply = reader.next_envelope().await.unwrap().unwrap();
        let fault = check_hello_result(&greeting, &reply, PeerRole::Control).unwrap_err();
        assert_eq!(fault.code, "ProtocolMismatch");
        assert_eq!(fault.supported_major_versions, [PROTOCOL_MAJOR]);
        assert!(!fault.retryable);
        assert!(reader.next_envelope().await.unwrap().is_none());
        assert!(!relay.status().await.unwrap().success());
    };
    timeout(WAIT, async { corvid_async::join!(legacy, client) })
        .await
        .unwrap();
}

#[compio::test]
async fn plain_tui_falls_back_to_default_runtime_when_saved_runtime_is_unreachable() {
    use corvid_client::view_state::{Target, ViewStore};
    use corvid_protocol::wire::ViewSelection;

    let temporary = temp_fixture_dir().unwrap();
    let root = temporary.path();
    let xdg_runtime = root.join("xdg-run");
    let xdg_state = root.join("xdg-state");
    let home = root.join("home");
    let local_app_data = root.join("local-app-data");
    let views = root.join("views");
    fs::create_dir_all(&xdg_runtime).unwrap();
    fs::create_dir_all(&xdg_state).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&local_app_data).unwrap();

    #[cfg(target_os = "linux")]
    let default_runtime = xdg_runtime.join("corvid");
    #[cfg(target_os = "macos")]
    let default_runtime = {
        let boot = corvid_protocol::macos::boot_session().unwrap();
        let runtime = home.join(".corvid").join(format!("r-{}", &boot[..16]));
        RuntimeDir::create_all(runtime.parent().unwrap()).unwrap();
        runtime
    };
    #[cfg(windows)]
    let default_runtime = local_app_data.join("Corvid").join("runtime");

    #[cfg(target_os = "linux")]
    let default_state = xdg_state.join("corvid");
    #[cfg(target_os = "macos")]
    let default_state = home.join("Library/Application Support/Corvid/daemon");
    #[cfg(windows)]
    let default_state = local_app_data.join("Corvid").join("daemon");

    let _default_daemon = daemon(&default_runtime, &default_state).await;

    let save_tui_runtime = |runtime: &Path| {
        let store = ViewStore::new(views.join("tui"));
        let recorder = store.recorder().unwrap();
        recorder.record(
            Target::Tui {
                runtime: runtime.to_path_buf(),
            },
            &Uuid::new_v4().to_string(),
            &ViewSelection {
                workspace_id: Uuid::new_v4().to_string(),
                tab_id: Uuid::new_v4().to_string(),
                pane_id: Uuid::new_v4().to_string(),
            },
        );
        drop(recorder);
    };

    let run_plain_corvid = |args: &[&str]| {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_corvid"));
        cmd.args(args)
            .env("HOME", &home)
            .env("XDG_RUNTIME_DIR", &xdg_runtime)
            .env("XDG_STATE_HOME", &xdg_state)
            .env("LOCALAPPDATA", &local_app_data)
            .env("CORVID_VIEW_STATE_DIR", &views)
            .env_remove("CORVID_RUNTIME_DIR")
            .stdin(Stdio::null());
        cmd.output().unwrap()
    };

    // 1. Deleted saved runtime (and its parent directory) must not be recreated or fail.
    let stale_parent = root.join("deleted-parent");
    let stale_runtime = stale_parent.join("stale-run");
    fs::create_dir_all(&stale_runtime).unwrap();
    save_tui_runtime(&stale_runtime);
    fs::remove_dir_all(&stale_parent).unwrap();

    let output = run_plain_corvid(&["list"]);
    assert!(
        output.status.success(),
        "plain corvid list failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!stale_parent.exists());
    assert!(!stale_runtime.exists());

    // 2. Existing but dead runtime directory must also fall back to the default daemon.
    let dead_runtime = root.join("dead-run");
    fs::create_dir_all(&dead_runtime).unwrap();
    save_tui_runtime(&dead_runtime);
    let output = run_plain_corvid(&["list"]);
    assert!(
        output.status.success(),
        "plain corvid list failed for dead runtime: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // 3. Authoritative overrides (--runtime-dir and CORVID_RUNTIME_DIR) must not fall back.
    let missing_override = root.join("missing-override");
    let cli_override = std::process::Command::new(env!("CARGO_BIN_EXE_corvid"))
        .arg("--runtime-dir")
        .arg(&missing_override)
        .arg("list")
        .env("HOME", &home)
        .env("XDG_RUNTIME_DIR", &xdg_runtime)
        .env("XDG_STATE_HOME", &xdg_state)
        .env("LOCALAPPDATA", &local_app_data)
        .env("CORVID_VIEW_STATE_DIR", &views)
        .env_remove("CORVID_RUNTIME_DIR")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!cli_override.status.success());
    assert!(!missing_override.exists());

    let env_override = std::process::Command::new(env!("CARGO_BIN_EXE_corvid"))
        .arg("list")
        .env("HOME", &home)
        .env("XDG_RUNTIME_DIR", &xdg_runtime)
        .env("XDG_STATE_HOME", &xdg_state)
        .env("LOCALAPPDATA", &local_app_data)
        .env("CORVID_VIEW_STATE_DIR", &views)
        .env("CORVID_RUNTIME_DIR", &missing_override)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!env_override.status.success());
    assert!(!missing_override.exists());

    // 4. Reachable remembered runtime continues to be selected by plain corvid.
    let custom_runtime = root.join("custom-run");
    let custom_state = root.join("custom-state");
    let custom_daemon = daemon(&custom_runtime, &custom_state).await;
    save_tui_runtime(&custom_runtime);
    let output = run_plain_corvid(&["list"]);
    assert!(
        output.status.success(),
        "plain corvid list failed for reachable remembered runtime: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    drop(custom_daemon);
}

#[compio::test]
async fn cold_snapshots_cli_and_hosted_daemon_round_trip() {
    let temporary = temp_fixture_dir().unwrap();
    let runtime = temporary.path().join("runtime");
    let state = temporary.path().join("state");

    let mut first_cmd = command(&runtime);
    first_cmd
        .args(["daemon", "--state-dir"])
        .arg(&state)
        .arg("--autostarted");
    let mut first_daemon = common::wait_for_daemon(first_cmd.spawn().unwrap(), &runtime).await;

    let initial: serde_json::Value = timeout(WAIT, run_snapshots_json(&runtime, &["status"]))
        .await
        .unwrap();
    assert_eq!(initial["enabled"], serde_json::json!(false));
    assert_eq!(initial["stored_panes"], serde_json::json!(0));

    let enabled: serde_json::Value = timeout(
        WAIT,
        run_snapshots_json(
            &runtime,
            &[
                "enable",
                "--ttl-hours",
                "48",
                "--checkpoint-interval-secs",
                "15",
            ],
        ),
    )
    .await
    .unwrap();
    assert_eq!(enabled["enabled"], serde_json::json!(true));
    assert_eq!(enabled["ttl_hours"], serde_json::json!(48));
    assert_eq!(enabled["checkpoint_interval_secs"], serde_json::json!(15));

    #[cfg(not(windows))]
    let first_argv = vec![
        b"/bin/sh".to_vec(),
        b"-c".to_vec(),
        b"printf 'HOSTED_SNAPSHOT_MARKER\\n'; sleep 30".to_vec(),
    ];
    #[cfg(windows)]
    let first_argv = vec![
        b"powershell.exe".to_vec(),
        b"-NoLogo".to_vec(),
        b"-NoProfile".to_vec(),
        b"-Command".to_vec(),
        b"[Console]::WriteLine('HOSTED_SNAPSHOT_' + 'MARKER'); Start-Sleep -Seconds 60".to_vec(),
    ];

    let selection = timeout(WAIT, async {
        let (mut relay, mut writer, mut reader, session, attached) =
            attach_relay(&runtime, None, first_argv, "first-attach").await;
        let selection = attached
            .selection
            .expect("first attach should report view selection");
        let mut route = attached.route_token.expect("missing initial route token");
        wait_for_rendered_marker(
            &mut writer,
            &mut reader,
            &session,
            &mut route,
            b"HOSTED_SNAPSHOT_MARKER",
        )
        .await;
        writer
            .envelope(&session.envelope(Some("detach".into()), Body::Detach(Detach {})))
            .await
            .unwrap();
        writer.shutdown().await.unwrap();
        drop(writer);
        assert!(relay.status().await.unwrap().success());
        selection
    })
    .await
    .unwrap();

    #[cfg(unix)]
    {
        let pid = i32::try_from(first_daemon.id()).unwrap();
        assert_ne!(unsafe { nix::libc::kill(pid, nix::libc::SIGTERM) }, -1);
        let first_exit = timeout(WAIT, first_daemon.status()).await.unwrap().unwrap();
        assert!(first_exit.success(), "first daemon exit: {first_exit}");
    }
    #[cfg(windows)]
    {
        let endpoint = corvid_client::ControlEndpoint::Local(runtime.clone());
        timeout(WAIT, async {
            loop {
                if let Ok(snap) = endpoint.current_snapshot(None).await
                    && pane_saved_snapshot_unix_secs(snap.snapshot(), &selection.pane_id).is_some()
                {
                    break;
                }
                corvid_async::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        })
        .await
        .unwrap();
        first_daemon.kill().unwrap();
        let _ = timeout(WAIT, first_daemon.status()).await;
    }

    let mut second_cmd = command(&runtime);
    second_cmd
        .args(["daemon", "--state-dir"])
        .arg(&state)
        .arg("--autostarted");
    let mut second_daemon = common::wait_for_daemon(second_cmd.spawn().unwrap(), &runtime).await;

    let endpoint = corvid_client::ControlEndpoint::Local(runtime.clone());
    let after_restart = timeout(WAIT, endpoint.current_snapshot(None))
        .await
        .unwrap()
        .unwrap();
    let saved_secs = pane_saved_snapshot_unix_secs(after_restart.snapshot(), &selection.pane_id);
    assert!(
        saved_secs.is_some(),
        "expected saved_snapshot_unix_secs on pane {} after cold restart",
        selection.pane_id
    );

    let after_status: serde_json::Value = timeout(WAIT, run_snapshots_json(&runtime, &["status"]))
        .await
        .unwrap();
    assert_eq!(after_status["stored_panes"], serde_json::json!(1));
    assert!(after_status["stored_bytes"].as_u64().unwrap_or(0) > 0);

    #[cfg(not(windows))]
    let second_argv = vec![
        b"/bin/sh".to_vec(),
        b"-c".to_vec(),
        b"printf 'HOSTED_AFTER_REBOOT\\n'; sleep 30".to_vec(),
    ];
    #[cfg(windows)]
    let second_argv = vec![
        b"powershell.exe".to_vec(),
        b"-NoLogo".to_vec(),
        b"-NoProfile".to_vec(),
        b"-Command".to_vec(),
        b"[Console]::WriteLine('HOSTED_AFTER_' + 'REBOOT'); Start-Sleep -Seconds 30".to_vec(),
    ];

    timeout(WAIT, async {
        let (mut relay, mut writer, mut reader, session, attached) =
            attach_relay(&runtime, Some(&selection), second_argv, "second-attach").await;
        let mut route = attached.route_token.expect("missing resumed route token");
        wait_for_rendered_marker(
            &mut writer,
            &mut reader,
            &session,
            &mut route,
            b"HOSTED_AFTER_REBOOT",
        )
        .await;
        writer
            .envelope(&session.envelope(
                Some("history".into()),
                Body::ReadTerminalHistory(ReadTerminalHistory {
                    expected_view_revision: Some(route.view_revision),
                    shell_only: false,
                }),
            ))
            .await
            .unwrap();
        let history = loop {
            match reader.next_frame().await.unwrap().unwrap() {
                Frame::Structured(payload) => {
                    let env = decode_envelope(&payload).unwrap();
                    if env.request_id.as_deref() == Some("history") {
                        let Some(Body::TerminalHistory(history)) = env.body else {
                            panic!("unexpected history reply: {:?}", env.body);
                        };
                        break history;
                    }
                }
                Frame::Render(_) => {}
            }
        };
        let joined = history.lines.join("\n");
        assert!(
            joined.contains("HOSTED_SNAPSHOT_MARKER"),
            "missing pre-reboot marker in history: {joined}"
        );
        assert!(
            joined.contains("Restored scrollback"),
            "missing divider in history: {joined}"
        );
        assert!(
            joined.contains("HOSTED_AFTER_REBOOT"),
            "missing post-reboot marker in history: {joined}"
        );

        writer
            .envelope(&session.envelope(Some("detach-2".into()), Body::Detach(Detach {})))
            .await
            .unwrap();
        writer.shutdown().await.unwrap();
        drop(writer);
        assert!(relay.status().await.unwrap().success());
    })
    .await
    .unwrap();

    let cleared: serde_json::Value = timeout(
        WAIT,
        run_snapshots_json(&runtime, &["clear", "--pane", &selection.pane_id]),
    )
    .await
    .unwrap();
    assert_eq!(cleared["removed_count"], serde_json::json!(1));
    assert!(cleared["freed_bytes"].as_u64().unwrap_or(0) > 0);

    let disabled: serde_json::Value = timeout(WAIT, run_snapshots_json(&runtime, &["disable"]))
        .await
        .unwrap();
    assert_eq!(disabled["enabled"], serde_json::json!(false));
    assert_eq!(disabled["stored_panes"], serde_json::json!(0));

    let after_clear = timeout(WAIT, endpoint.current_snapshot(None))
        .await
        .unwrap()
        .unwrap();
    assert!(
        pane_saved_snapshot_unix_secs(after_clear.snapshot(), &selection.pane_id).is_none(),
        "saved_snapshot_unix_secs should clear after clearing snapshot and disabling policy"
    );

    second_daemon.kill().unwrap();
    let _ = second_daemon.status().await;
}

async fn run_snapshots_json(runtime: &Path, args: &[&str]) -> serde_json::Value {
    let mut cmd = command(runtime);
    cmd.arg("snapshots").args(args).arg("--json");
    let output = cmd.output().await.unwrap();
    assert!(
        output.status.success(),
        "corvid snapshots {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

async fn attach_relay(
    runtime: &Path,
    selection: Option<&corvid_protocol::wire::ViewSelection>,
    argv: Vec<Vec<u8>>,
    request_id: &str,
) -> (
    async_process::Child,
    corvid_protocol::CompioFrameWriter<common::RelayPipe>,
    corvid_protocol::CompioFrameReader<common::RelayPipe>,
    corvid_protocol::Session,
    corvid_protocol::wire::Attached,
) {
    let mut relay_cmd = command(runtime);
    relay_cmd.arg("terminal-relay");
    let (relay, mut writer, mut reader) =
        spawn_relay(relay_cmd, FrameRole::StructuredOnly, FrameRole::TuiOutput)
            .await
            .unwrap();
    let greeting = hello(
        format!("{request_id}-hello"),
        None,
        vec![
            "attach.v1".into(),
            "render.v1".into(),
            TERMINAL_HISTORY_CAPABILITY.into(),
        ],
    );
    writer.envelope(&greeting).await.unwrap();
    let session = check_hello_result(
        &greeting,
        &reader.next_envelope().await.unwrap().unwrap(),
        PeerRole::Tui,
    )
    .unwrap();
    let request = session.envelope(
        Some(request_id.into()),
        Body::Attach(Attach {
            workspace_id: selection.map(|sel| sel.workspace_id.clone()),
            tab_id: selection.map(|sel| sel.tab_id.clone()),
            pane_id: selection.map(|sel| sel.pane_id.clone()),
            viewport: Some(Viewport {
                rows: 24,
                cols: 80,
                cell_width_px: None,
                cell_height_px: None,
            }),
            terminal_capabilities: vec!["legacy_vt.v1".into(), TERMINAL_HISTORY_CAPABILITY.into()],
            requested_role: AttachRole::Writer as i32,
            launch: Some(LaunchCommand {
                argv,
                ..Default::default()
            }),
            ..Default::default()
        }),
    );
    writer.envelope(&request).await.unwrap();
    let reply = reader.next_envelope().await.unwrap().unwrap();
    let Some(Body::Attached(attached)) = reply.body else {
        panic!("expected Attached response, got {:?}", reply.body);
    };
    (relay, writer, reader, session, attached)
}

async fn wait_for_rendered_marker(
    writer: &mut corvid_protocol::CompioFrameWriter<common::RelayPipe>,
    reader: &mut corvid_protocol::CompioFrameReader<common::RelayPipe>,
    session: &corvid_protocol::Session,
    route: &mut corvid_protocol::wire::RouteToken,
    marker: &[u8],
) {
    let mut rendered = Vec::new();
    loop {
        match reader.next_frame().await.unwrap().unwrap() {
            Frame::Render(frame) => {
                rendered.extend_from_slice(&frame.ansi);
                let applied = FrameApplied {
                    render_generation: frame.header.render_generation,
                    frame_id: frame.header.frame_id,
                };
                writer
                    .envelope(&session.envelope(
                        Some(format!("applied-{}", frame.header.frame_id)),
                        Body::FrameApplied(applied),
                    ))
                    .await
                    .unwrap();
                if rendered.windows(marker.len()).any(|w| w == marker) {
                    break;
                }
            }
            Frame::Structured(payload) => {
                let env = decode_envelope(&payload).unwrap();
                session.validate_scope(&env).unwrap();
                match env.body {
                    Some(Body::ViewChanged(view)) => {
                        route.view_revision = view.view_revision;
                    }
                    Some(Body::Error(error)) => {
                        panic!(
                            "relay error before marker: {} {}",
                            error.code, error.message
                        );
                    }
                    _ => {}
                }
            }
        }
    }
}

fn pane_saved_snapshot_unix_secs(
    snapshot: &corvid_protocol::snapshot::Snapshot,
    pane_id: &str,
) -> Option<u64> {
    use corvid_protocol::wire::layout_node_state::Body as NodeBody;
    use corvid_protocol::wire::snapshot_entity::Body as EntityBody;

    snapshot.entities().find_map(|entity| match &entity.body {
        Some(EntityBody::Workspace(ws)) => ws
            .tabs
            .iter()
            .flat_map(|tab| tab.nodes.iter())
            .find_map(|node| match &node.body {
                Some(NodeBody::PaneId(id)) if id == pane_id => node.saved_snapshot_unix_secs,
                _ => None,
            }),
        _ => None,
    })
}
