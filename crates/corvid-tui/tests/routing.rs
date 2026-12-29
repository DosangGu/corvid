#![cfg(any(target_os = "linux", target_os = "macos"))]

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use compio::io::{AsyncWrite, AsyncWriteExt, util::Splittable};
use compio::runtime::fd::AsyncFd;
use corvid_async::time::{Instant, sleep, timeout};
use corvid_protocol::snapshot::{SNAPSHOT_CAPABILITY, WATCH_CAPABILITY};
use corvid_protocol::unix::{RuntimeDir, SocketRole};
use corvid_protocol::wire::create_view::Target;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::reorder_tab::Placement;
use corvid_protocol::wire::snapshot_entity::Body as EntityBody;
use corvid_protocol::wire::{
    Attach, AttachRole, ClientState, CloseView, CreateView, EntityKind, Envelope, FrameApplied,
    GetSnapshot, InputChunk, LaunchCommand, ListClients, MoveTab, PasteBegin, PasteChunk, PasteEnd,
    Ping, ReorderTab, ResizeViewport, RouteToken, SelectView, SessionRestoreMode, SnapshotWatch,
    SplitAxis, TabStep, TerminalState, TuiInputMode, ViewSelection, Viewport,
};
use corvid_protocol::{
    COMMAND_TIMEOUT, CONTROL_LIMIT, CREATE_VIEW_CAPABILITY, CompioFrameReader, CompioFrameWriter,
    FRAME_PREAMBLE, Frame, FrameError, FrameRole, PANE_PREVIEW_CAPABILITY, PeerRole, ProtocolFault,
    Session, WORKSPACE_UI_CAPABILITY, check_hello_result, decode_envelope, hello,
};
type OwnedReadHalf = compio::net::UnixStream;
type OwnedWriteHalf = compio::net::UnixStream;
use uuid::Uuid;

use common::{WAIT, command, daemon, start_daemon};

const PRESSURE_MOVES: usize = 48;
const PRESSURE_WATCHES: usize = 8;

fn fixture_directory() -> std::io::Result<tempfile::TempDir> {
    common::install_routing_panic_hook();
    let directory = tempfile::tempdir_in(std::env::home_dir().unwrap())?;
    if common::routing_diagnostics() {
        let thread = std::thread::current();
        let test = thread.name().unwrap_or("unknown routing test");
        eprintln!("starting {test}, fixture={}", directory.path().display());
    }
    Ok(directory)
}

#[compio::test]
async fn compio_daemon_terminates_cleanly_and_releases_its_sockets() -> anyhow::Result<()> {
    let fixture = fixture_directory()?;
    let runtime = fixture.path().join("run");
    let state = fixture.path().join("state");
    let mut first = daemon(&runtime, &state).await;
    let before = corvid_client::host(&runtime).await?;

    let pid = i32::try_from(first.id())?;
    // The PID belongs to this test's live daemon child.
    let signalled = unsafe { nix::libc::kill(pid, nix::libc::SIGTERM) };
    if signalled == -1 {
        return Err(std::io::Error::last_os_error().into());
    }
    assert!(timeout(WAIT, first.status()).await??.success());
    assert!(!runtime.join("control.sock").exists());
    assert!(!runtime.join("client.sock").exists());

    let _second = daemon(&runtime, &state).await;
    let after = corvid_client::host(&runtime).await?;
    assert_eq!(after.host_id, before.host_id);
    assert_ne!(after.server_epoch, before.server_epoch);
    Ok(())
}

#[compio::test]
async fn compio_control_ping_uses_the_existing_daemon() -> anyhow::Result<()> {
    let fixture = fixture_directory()?;
    let runtime = fixture.path().join("run");
    let _daemon = daemon(&runtime, &fixture.path().join("state")).await;

    corvid_client::ping(&runtime).await?;
    corvid_async::task::spawn_blocking(move || -> anyhow::Result<()> {
        let auto = compio::runtime::Runtime::new()?;
        auto.block_on(corvid_client::compio_ping(&runtime))?;

        #[cfg(target_os = "linux")]
        {
            use compio::driver::{DriverType, ProactorBuilder};

            let mut driver = ProactorBuilder::new();
            driver.driver_type(DriverType::Poll);
            let polling = compio::runtime::Runtime::builder()
                .with_proactor(driver)
                .build()?;
            assert_eq!(polling.driver_type(), DriverType::Poll);
            polling.block_on(corvid_client::compio_ping(&runtime))?;
        }
        Ok(())
    })
    .await?
}

#[compio::test]
async fn compio_stdio_relay_exits_when_daemon_closes_first() -> anyhow::Result<()> {
    use std::process::Stdio;

    let fixture = fixture_directory()?;
    let runtime = fixture.path().join("run");
    let mut daemon = daemon(&runtime, &fixture.path().join("state")).await;
    assert_eq!(control(&runtime, "ping").await, "pong\n");

    let mut relay = command(&runtime)
        .args(["control", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    timeout(WAIT, async {
        let stdin = AsyncFd::new(std::os::fd::OwnedFd::try_from(relay.stdin.take().unwrap())?)?;
        let stdout = AsyncFd::new(std::os::fd::OwnedFd::try_from(
            relay.stdout.take().unwrap(),
        )?)?;
        let mut writer = CompioFrameWriter::start(stdin, FrameRole::StructuredOnly).await?;
        let mut reader = CompioFrameReader::start(stdout, FrameRole::StructuredOnly).await?;
        let greeting = hello(
            "relay-hello".into(),
            Some("compio-relay-test".into()),
            vec!["ping.v1".into()],
        );
        writer.envelope(&greeting).await?;
        let response = reader.next_envelope().await?.unwrap();
        let session = check_hello_result(&greeting, &response, PeerRole::Control)?;
        writer
            .envelope(&session.envelope(Some("relay-ping".into()), Body::Ping(Ping {})))
            .await?;
        let reply = reader.next_envelope().await?.unwrap();
        assert!(matches!(reply.body, Some(Body::Pong(_))));

        daemon.kill()?;
        daemon.status().await?;
        assert!(relay.status().await?.success());
        drop(writer);
        Ok::<_, anyhow::Error>(())
    })
    .await?
}

#[compio::test]
async fn automatic_titles_follow_bash_prompts_and_application_updates_on_one_watch() {
    let fixture = fixture_directory().unwrap();
    let runtime = fixture.path().join("run");
    let rc = fixture.path().join("bashrc");
    // Ubuntu's Bash prompt only sets the title for xterm or rxvt TERM names.
    std::fs::write(
        &rc,
        r#"PS1='TITLE-TEST> '
case "$TERM" in
    xterm*|rxvt*) PS1='\[\e]0;\w\a\]TITLE-TEST> ' ;;
esac
"#,
    )
    .unwrap();
    let _daemon = daemon(&runtime, &fixture.path().join("state")).await;
    let mut watch = corvid_client::watch_snapshot(&runtime).await.unwrap();
    let mut tui = Tui::attach_command(
        &runtime,
        Some(LaunchCommand {
            argv: [
                b"/bin/bash".as_slice(),
                b"--noprofile",
                b"--rcfile",
                rc.as_os_str().as_encoded_bytes(),
                b"-i",
            ]
            .map(<[u8]>::to_vec)
            .into(),
            ..Default::default()
        }),
    )
    .await;
    let route = tui.route.clone();

    for (sequence, input, title) in [
        (1, b"cd /usr\n".as_slice(), "/usr"),
        // Hold the application open so the next shell prompt cannot overwrite its title.
        (
            2,
            b"printf '\\033]0;%s%s\\007' Agent_ Working; read -r finish\n",
            "Agent_Working",
        ),
        (3, b"done\n", "/usr"),
    ] {
        tui.input(route.clone(), sequence, input).await;
        timeout(WAIT, async {
            loop {
                if watch.state().snapshot().entities().any(|entity| {
                    matches!(&entity.body, Some(EntityBody::Workspace(workspace))
                        if workspace.tabs.iter().any(|tab| tab.tab_id == tui.selection.tab_id
                            && tab.label == title
                            && tab.nodes.iter().any(|node| node.title == title)))
                }) {
                    break;
                }
                watch.next_change().await.unwrap();
            }
        })
        .await
        .unwrap_or_else(|_| panic!("did not observe automatic pane and tab title {title:?}"));
    }
    assert_eq!(tui.route, route);
}

#[compio::test]
async fn tab_names_and_terminal_titles_share_state_without_changing_input_routes() {
    let fixture = fixture_directory().unwrap();
    let runtime = fixture.path().join("run");
    let state = fixture.path().join("state");
    let legacy = serde_json::json!({
        "schema_version": 4,
        "layout": {"workspaces": [{
            "id": Uuid::new_v4(),
            "label": "Main",
            "tabs": [{
                "id": Uuid::new_v4(),
                "label": "Shell",
                "manual_name": null,
                "root": {
                    "kind": "pane",
                    "id": Uuid::new_v4(),
                    "last_cwd": null,
                    "manual_name": "legacy pane override",
                },
            }],
        }]},
        "history": [],
    });
    RuntimeDir::create(&state)
        .unwrap()
        .replace_private_file("state.json", &serde_json::to_vec(&legacy).unwrap())
        .unwrap();
    let _daemon = daemon(&runtime, &state).await;
    timeout(WAIT, async {
        wait_for_names(&runtime, "Pane 1", "Pane 1").await;
        let mut tui = Tui::attach_command(&runtime, Some(LaunchCommand {
            argv: ["/bin/sh", "-c", r#"stty -echo; printf '\033]0;first;한글\007READY\n'; while IFS= read -r title; do printf '\033]2;%s\033\\' "$title"; done"#]
                .map(|arg| arg.as_bytes().to_vec()).into(),
            ..Default::default()
        })).await;
        let mut output = Vec::new();
        wait_for_text(&mut tui, &mut output, "READY").await;
        let route = tui.route.clone();
        wait_for_names(&runtime, "first;한글", "first;한글").await;
        tui.send(Body::RenameView(corvid_protocol::wire::RenameView {
            expected_view_revision: Some(route.view_revision + 1), name: "stale".into(),
        })).await;
        assert!(matches!(tui.next_body(&mut output).await, Body::Error(error) if error.code == "StaleRoute"));
        wait_for_names(&runtime, "first;한글", "first;한글").await;
        tui.send(Body::RenameView(corvid_protocol::wire::RenameView {
            expected_view_revision: Some(route.view_revision), name: "manual tab".into(),
        })).await;
        assert!(matches!(tui.next_body(&mut output).await, Body::ViewRenamed(_)));
        tui.input(route.clone(), 1, "latest;🐦\n".as_bytes()).await;
        wait_for_names(&runtime, "manual tab", "latest;🐦").await;
        loop {
            let bytes = std::fs::read(state.join("state.json")).unwrap();
            let stored: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            let tab = &stored["layout"]["workspaces"][0]["tabs"][0];
            if tab["manual_name"] == "manual tab" {
                assert!(tab["root"].get("manual_name").is_none());
                assert!(!String::from_utf8_lossy(&bytes).contains("latest;🐦"));
                assert_eq!(stored["schema_version"], 5);
                break;
            }
            sleep(Duration::from_millis(25)).await;
        }
        tui.send(Body::RenameView(corvid_protocol::wire::RenameView {
            expected_view_revision: Some(route.view_revision), name: String::new(),
        })).await;
        assert!(matches!(tui.next_body(&mut output).await, Body::ViewRenamed(_)));
        wait_for_names(&runtime, "latest;🐦", "latest;🐦").await;
        assert_eq!(tui.route, route);
        tui.send(Body::Detach(corvid_protocol::wire::Detach {})).await;
        while tui.reader.next_frame().await.unwrap().is_some() {}
        let mut automatic = Tui::attach_target(&runtime, Attach {
            workspace_id: Some(tui.selection.workspace_id.clone()),
            create_tab: Some(String::new()),
            launch: Some(LaunchCommand { argv: vec![b"/bin/sh".to_vec()], ..Default::default() }),
            ..Default::default()
        }).await;
        automatic.input(automatic.route.clone(), 1, b"printf '\\033]2;attached automatic\\007'\n").await;
        wait_for_names(&runtime, "attached automatic", "attached automatic").await;
        let _explicit = Tui::attach_target(&runtime, Attach {
            create_workspace: Some("Explicit workspace".into()),
            create_tab: Some("Explicit tab".into()),
            launch: Some(LaunchCommand { argv: vec![b"/bin/sh".to_vec()], ..Default::default() }),
            ..Default::default()
        }).await;
        wait_for_names(&runtime, "Explicit tab", "Pane 1").await;
    }).await.unwrap();
}

async fn wait_for_names(runtime: &Path, tab_name: &str, pane_name: &str) {
    loop {
        let snapshot = corvid_client::snapshot(runtime).await.unwrap();
        if snapshot.snapshot().entities().any(|entity| {
            matches!(&entity.body, Some(EntityBody::Workspace(workspace)) if workspace.tabs.iter().any(|tab| tab.label == tab_name && tab.nodes.iter().any(|node| node.title == pane_name)))
        }) { return; }
        sleep(Duration::from_millis(25)).await;
    }
}

#[compio::test]
async fn shared_workspace_keeps_independent_pane_routes_and_blocks_conflicting_edits() {
    let fixture = fixture_directory().unwrap();
    let runtime = fixture.path().join("run");
    let _daemon = daemon(&runtime, &fixture.path().join("state")).await;
    let attach = |new_tab| Attach {
        create_tab: new_tab,
        launch: Some(LaunchCommand {
            argv: vec![b"/bin/sh".to_vec()],
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut first = Tui::attach_target(&runtime, attach(None)).await;
    let mut second = Tui::attach_target(&runtime, attach(Some("Second".into()))).await;
    assert_eq!(first.selection.workspace_id, second.selection.workspace_id);
    assert_ne!(first.selection.pane_id, second.selection.pane_id);
    let snapshot = corvid_client::snapshot(&runtime).await.unwrap();
    let writers = snapshot.snapshot().entities().filter(|entity| {
        matches!(&entity.body, Some(EntityBody::Client(client)) if client.pane_writer_view.is_some())
    }).count();
    assert_eq!(writers, 2);

    let mut first_output = Vec::new();
    let mut second_output = Vec::new();
    first.select(&second.selection).await;
    assert!(
        matches!(first.next_body(&mut first_output).await, Body::Error(error) if error.code == "WorkspaceBusy")
    );
    first
        .send(Body::CloseView(CloseView {
            expected_view_revision: Some(first.route.view_revision),
            workspace_id: first.selection.workspace_id.clone(),
            tab_id: None,
            pane_id: None,
        }))
        .await;
    assert!(
        matches!(first.next_body(&mut first_output).await, Body::Error(error) if error.code == "WorkspaceBusy")
    );

    first
        .input(first.route.clone(), 1, b"printf 'FIR%s\\n' ST_PANE\r")
        .await;
    second
        .input(second.route.clone(), 1, b"printf 'SEC%s\\n' OND_PANE\r")
        .await;
    wait_for_text(&mut first, &mut first_output, "FIRST_PANE").await;
    wait_for_text(&mut second, &mut second_output, "SECOND_PANE").await;
    assert!(!String::from_utf8_lossy(&first_output).contains("SECOND_PANE"));
    assert!(!String::from_utf8_lossy(&second_output).contains("FIRST_PANE"));
}

#[compio::test]
async fn takeover_checks_the_terminal_identity_and_refuses_a_pending_paste() {
    let fixture = fixture_directory().unwrap();
    let runtime = fixture.path().join("run");
    let _daemon = daemon(&runtime, &fixture.path().join("state")).await;
    let mut owner = Tui::attach_target(
        &runtime,
        Attach {
            launch: Some(echo_fixture("OWN")),
            ..Default::default()
        },
    )
    .await;
    let original = owner.route.clone();
    let selection = owner.selection.clone();
    let takeover = |terminal| Attach {
        workspace_id: Some(selection.workspace_id.clone()),
        tab_id: Some(selection.tab_id.clone()),
        pane_id: Some(selection.pane_id.clone()),
        take_over: true,
        expected_terminal_id: Some(terminal),
        ..Default::default()
    };
    let wrong = Tui::try_attach_target(&runtime, takeover(Uuid::new_v4().to_string())).await;
    assert!(matches!(wrong, Err(fault) if fault.code == "TargetGone"));

    let mut output = Vec::new();
    wait_for_text(&mut owner, &mut output, "OWN-READY").await;
    begin_paste(&mut owner, 1).await;
    owner.send(Body::Ping(Ping {})).await;
    assert!(matches!(owner.next_body(&mut output).await, Body::Pong(_)));
    let busy = Tui::try_attach_target(&runtime, takeover(original.terminal_id.clone())).await;
    assert!(matches!(busy, Err(fault) if fault.code == "InputBusy"));
    end_paste(&mut owner).await;
    owner.send(Body::Ping(Ping {})).await;
    assert!(matches!(owner.next_body(&mut output).await, Body::Pong(_)));

    let mut successor = Tui::attach_target(&runtime, takeover(original.terminal_id.clone())).await;
    assert_eq!(successor.route.terminal_id, original.terminal_id);
    assert_ne!(
        successor.route.writer_lease_generation,
        original.writer_lease_generation
    );
    assert!(matches!(
        owner.next_body(&mut output).await,
        Body::Detach(_)
    ));
    successor.input(original, 1, b"STALE\n").await;
    assert!(
        matches!(successor.next_body(&mut output).await, Body::Error(error) if error.code == "StaleRoute")
    );
    successor
        .input(successor.route.clone(), 1, b"FRESH\n")
        .await;
    wait_for_text(&mut successor, &mut output, "OWN=FRESH").await;
    assert!(!String::from_utf8_lossy(&output).contains("OWN=STALE"));
}

#[compio::test]
async fn resumes_only_the_previous_writer_of_the_exact_terminal() {
    use corvid_protocol::WRITER_RESUME_CAPABILITY;

    let fixture = fixture_directory().unwrap();
    let runtime = fixture.path().join("run");
    let _daemon = daemon(&runtime, &fixture.path().join("state")).await;
    let capabilities = vec![WRITER_RESUME_CAPABILITY.into()];
    let mut original = Tui::attach_target(
        &runtime,
        Attach {
            launch: Some(echo_fixture("RESUMED")),
            terminal_capabilities: capabilities.clone(),
            ..Default::default()
        },
    )
    .await;
    let mut output = Vec::new();
    wait_for_text(&mut original, &mut output, "RESUMED-READY").await;
    let route = original.route.clone();
    let token = original.writer_resume_token.clone().unwrap();
    let resume = Attach {
        workspace_id: Some(original.selection.workspace_id.clone()),
        tab_id: Some(original.selection.tab_id.clone()),
        pane_id: Some(original.selection.pane_id.clone()),
        terminal_capabilities: capabilities,
        expected_terminal_id: Some(route.terminal_id.clone()),
        writer_resume_token: Some(token.clone()),
        ..Default::default()
    };
    for (request, code) in [
        (
            Attach {
                writer_resume_token: Some(vec![1]),
                ..resume.clone()
            },
            "InvalidMessage",
        ),
        (
            Attach {
                writer_resume_token: Some(Uuid::new_v4().as_bytes().to_vec()),
                ..resume.clone()
            },
            "WorkspaceBusy",
        ),
        (
            Attach {
                expected_terminal_id: Some(Uuid::new_v4().to_string()),
                ..resume.clone()
            },
            "TargetGone",
        ),
    ] {
        assert!(
            matches!(Tui::try_attach_target(&runtime, request).await, Err(fault) if fault.code == code)
        );
    }

    // Keep the original connection open, then retry with the original token
    // while the first successor is still connected (as after a lost reply).
    let mut first = Tui::attach_target(&runtime, resume.clone()).await;
    assert_eq!(first.route.terminal_id, route.terminal_id);
    assert_ne!(
        first.route.writer_lease_generation,
        route.writer_lease_generation
    );
    original.wait_for_detach().await;
    let mut second = Tui::attach_target(&runtime, resume.clone()).await;
    first.wait_for_detach().await;
    assert_eq!(second.route.terminal_id, route.terminal_id);
    assert_ne!(second.route.client_id, first.route.client_id);
    assert!(
        second
            .writer_resume_token
            .as_ref()
            .is_some_and(|value| *value == token)
    );

    second.input(route, 1, b"STALE\n").await;
    assert!(
        matches!(second.next_body(&mut output).await, Body::Error(error) if error.code == "StaleRoute")
    );
    second.input(second.route.clone(), 1, b"FRESH\n").await;
    wait_for_text(&mut second, &mut output, "RESUMED=FRESH").await;
    assert!(!String::from_utf8_lossy(&output).contains("RESUMED=STALE"));

    second
        .send(Body::Detach(corvid_protocol::wire::Detach {}))
        .await;
    while second.reader.next_frame().await.unwrap().is_some() {}
    let mut resumed = Tui::attach_target(&runtime, resume.clone()).await;
    assert_eq!(resumed.route.terminal_id, second.route.terminal_id);
    assert!(
        resumed
            .writer_resume_token
            .as_ref()
            .is_some_and(|value| *value == token)
    );

    let new_writer = Attach {
        take_over: true,
        writer_resume_token: None,
        ..resume.clone()
    };
    let mut new_writer = Tui::attach_target(&runtime, new_writer).await;
    resumed.wait_for_detach().await;
    assert!(
        matches!(Tui::try_attach_target(&runtime, resume).await, Err(fault) if fault.code == "WorkspaceBusy")
    );
    new_writer
        .input(new_writer.route.clone(), 1, b"NEW-WRITER\n")
        .await;
    wait_for_text(&mut new_writer, &mut output, "RESUMED=NEW-WRITER").await;
}

#[compio::test]
async fn managed_upgrade_preserves_the_installation_until_the_daemon_accepts() {
    let fixture = fixture_directory().unwrap();
    let home = fixture.path();
    let runtime = home.join("run");
    let state = home.join("state");
    let xdg_state = home.join("xdg-state");
    let target = if cfg!(target_os = "macos") {
        "aarch64-apple-darwin"
    } else if cfg!(target_arch = "aarch64") {
        "aarch64-unknown-linux-musl"
    } else {
        "x86_64-unknown-linux-musl"
    };
    let state_root = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Corvid/daemon")
    } else {
        xdg_state.join("corvid")
    };
    let install_dir = state_root
        .join("daemon-bin")
        .join(env!("CARGO_PKG_VERSION"))
        .join(target);
    std::fs::create_dir_all(&install_dir).unwrap();
    let previous_dir = state_root.join("daemon-bin").join("0.0.1").join(target);
    std::fs::create_dir_all(&previous_dir).unwrap();
    for dir in [
        state_root.join("daemon-bin"),
        state_root.join("daemon-bin").join("0.0.1"),
        previous_dir.clone(),
        state_root
            .join("daemon-bin")
            .join(env!("CARGO_PKG_VERSION")),
        install_dir.clone(),
    ] {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let previous_bin = previous_dir.join("corvidd");
    let previous = b"#!/bin/sh\nprintf 'corvid 0.0.1\\n'\n";
    std::fs::write(&previous_bin, previous).unwrap();
    std::fs::set_permissions(&previous_bin, std::fs::Permissions::from_mode(0o700)).unwrap();

    let installed = install_dir.join("corvidd");
    let staged = install_dir.join(".corvidd.upgrade");
    let daemon = Path::new(env!("CARGO_BIN_EXE_corvid")).with_file_name("corvidd");
    std::fs::copy(daemon, &staged).unwrap();

    let mut daemon = command(&runtime)
        .args(["daemon", "--autostarted", "--state-dir"])
        .arg(&state)
        .spawn()
        .unwrap();
    let original = timeout(WAIT, async {
        loop {
            assert!(daemon.try_status().unwrap().is_none());
            if let Ok(host) = corvid_client::host(&runtime).await {
                break host;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    let upgrade = |expected_host: String| {
        let mut command = async_process::Command::new(&staged);
        command
            .env("HOME", home)
            .env("XDG_STATE_HOME", &xdg_state)
            .arg("--runtime-dir")
            .arg(&runtime)
            .args(["upgrade", "--managed-ssh-from", "0.0.1", "--expected-host"])
            .arg(expected_host)
            .kill_on_drop(true);
        command
    };
    let output = upgrade(Uuid::new_v4().to_string()).output().await.unwrap();
    assert!(String::from_utf8_lossy(&output.stderr).contains("HostMismatch:"));
    assert_eq!(std::fs::read(&previous_bin).unwrap(), previous);
    assert!(!installed.exists());

    let mut client = Tui::attach(&runtime, Some(vec![b"/bin/sh".to_vec()])).await;
    let terminal_id = client.route.terminal_id.clone();
    client
        .input(
            client.route.clone(),
            1,
            b"CORVID_TEST=retained; CORVID_TEST_PID=$$; printf 'BE%s_%s\\n' FORE $$\r",
        )
        .await;
    let mut output = Vec::new();
    wait_for_text(&mut client, &mut output, "BEFORE_").await;
    {
        // An updater that cannot restore hosted terminals must retain the idle-only contract.
        let directory = RuntimeDir::open(&runtime).unwrap();
        let (read, write) = directory
            .connect(SocketRole::Upgrade)
            .await
            .unwrap()
            .split();
        let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
            .await
            .unwrap();
        let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
            .await
            .unwrap();
        let greeting = hello(
            "legacy-upgrade".into(),
            None,
            vec![corvid_protocol::DAEMON_UPGRADE_CAPABILITY.into()],
        );
        writer.envelope(&greeting).await.unwrap();
        let reply = reader.next_envelope().await.unwrap().unwrap();
        let session = check_hello_result(&greeting, &reply, PeerRole::Upgrade).unwrap();
        writer
            .envelope(&session.envelope(
                Some("upgrade".into()),
                Body::UpgradeDaemon(corvid_protocol::wire::UpgradeDaemon::default()),
            ))
            .await
            .unwrap();
        let reply = reader.next_envelope().await.unwrap().unwrap();
        assert!(matches!(reply.body, Some(Body::Error(error)) if error.code == "DaemonBusy"));
        assert_eq!(
            corvid_client::host(&runtime).await.unwrap().server_epoch,
            original.server_epoch
        );
    }
    begin_paste(&mut client, 2).await;
    client.send(Body::Ping(Ping {})).await;
    assert!(matches!(client.next_body(&mut output).await, Body::Pong(_)));
    let busy = upgrade(original.host_id.clone()).output().await.unwrap();
    assert!(String::from_utf8_lossy(&busy.stderr).contains("InputBusy:"));
    assert_eq!(std::fs::read(&previous_bin).unwrap(), previous);
    assert!(!installed.exists());
    end_paste(&mut client).await;
    client.send(Body::Ping(Ping {})).await;
    assert!(matches!(client.next_body(&mut output).await, Body::Pong(_)));
    sleep(Duration::from_millis(100)).await;

    let updated = upgrade(original.host_id.clone()).output().await.unwrap();
    assert!(
        updated.status.success(),
        "{}",
        String::from_utf8_lossy(&updated.stderr)
    );
    assert!(installed.is_file());
    drop(client);
    let mut client = Tui::attach(&runtime, None).await;
    assert_eq!(client.route.terminal_id, terminal_id);
    let mut restore = corvid_client::ControlEndpoint::Local(runtime.clone())
        .interactive(Vec::new())
        .await
        .unwrap();
    let result = restore
        .restore_workspace(corvid_protocol::wire::RestoreWorkspace {
            workspace_id: client.selection.workspace_id.clone(),
            pane_id: Some(client.selection.pane_id.clone()),
            mode: SessionRestoreMode::Retry as i32,
        })
        .await
        .unwrap();
    assert_eq!(result.panes[0].terminal_id.as_ref(), Some(&terminal_id));
    assert_eq!(
        result.panes[0].status(),
        corvid_protocol::wire::PaneRestoreStatus::Existing
    );
    let mut output = Vec::new();
    wait_for_text(&mut client, &mut output, "BEFORE_").await;
    client
        .input(
            client.route.clone(),
            1,
            b"printf 'AFTER_%s_%s\\n' $$ $CORVID_TEST; [ \"$CORVID_TEST_PID\" = \"$$\" ] && printf 'SAME_%s\\n' PROCESS\r",
        )
        .await;
    wait_for_text(&mut client, &mut output, "_retained").await;
    wait_for_text(&mut client, &mut output, "SAME_PROCESS").await;
    client.input(client.route.clone(), 2, b"exit\r").await;
    drop(client);
    let directory = RuntimeDir::open(&runtime).unwrap();
    let peer = directory.connect(SocketRole::Control).await.unwrap();
    let pid = corvid_protocol::unix::peer_pid(&peer).unwrap();
    let updated = corvid_client::host(&runtime).await.unwrap();
    assert!(
        async_process::Command::new("/bin/kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .await
            .unwrap()
            .success()
    );
    timeout(WAIT, async {
        while directory.lock_instance().is_err() {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert!(daemon.status().await.unwrap().success());
    assert_eq!(updated.host_id, original.host_id);
    assert_ne!(updated.server_epoch, original.server_epoch);
    assert!(!staged.exists());
    assert_ne!(std::fs::read(&installed).unwrap(), previous);
}

struct Tui {
    reader: CompioFrameReader<OwnedReadHalf>,
    writer: CompioFrameWriter<OwnedWriteHalf>,
    session: Session,
    route: RouteToken,
    selection: ViewSelection,
    writer_resume_token: Option<Vec<u8>>,
}

impl Tui {
    async fn attach(runtime: &Path, argv: Option<Vec<Vec<u8>>>) -> Self {
        let launch = argv.map(|argv| LaunchCommand {
            argv,
            ..Default::default()
        });
        Self::attach_command(runtime, launch).await
    }

    async fn attach_command(runtime: &Path, launch: Option<LaunchCommand>) -> Self {
        Self::attach_target(
            runtime,
            Attach {
                launch,
                ..Default::default()
            },
        )
        .await
    }

    async fn attach_target(runtime: &Path, attach: Attach) -> Self {
        Self::try_attach_target(runtime, attach).await.unwrap()
    }

    async fn try_attach_target(runtime: &Path, mut attach: Attach) -> Result<Self, ProtocolFault> {
        let directory = RuntimeDir::open(runtime).unwrap();
        let (read, write) = directory.connect(SocketRole::Client).await.unwrap().split();
        let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
            .await
            .unwrap();
        let mut reader = CompioFrameReader::start(read, FrameRole::TuiOutput)
            .await
            .unwrap();
        let greeting = hello("hello".into(), None, vec!["attach.v1".into()]);
        writer.envelope(&greeting).await.unwrap();
        let reply = reader.next_envelope().await.unwrap().unwrap();
        let session = check_hello_result(&greeting, &reply, PeerRole::Tui).unwrap();
        attach.terminal_capabilities.push("legacy_vt.v1".into());
        attach.viewport.get_or_insert(Viewport {
            cols: 80,
            rows: 24,
            cell_width_px: None,
            cell_height_px: None,
        });
        if attach.requested_role == AttachRole::Unspecified as i32 {
            attach.requested_role = AttachRole::Writer as i32;
        }
        writer
            .envelope(&session.envelope(Some("attach".into()), Body::Attach(attach)))
            .await
            .unwrap();
        let reply = reader.next_envelope().await.unwrap().unwrap();
        let attached = match reply.body {
            Some(Body::Attached(attached)) => attached,
            Some(Body::Error(error)) => return Err(ProtocolFault::from_wire(&error)),
            other => panic!("expected Attached, received {other:?}"),
        };
        Ok(Self {
            reader,
            writer,
            session,
            route: attached.route_token.unwrap(),
            selection: attached.selection.unwrap(),
            writer_resume_token: attached.writer_resume_token,
        })
    }

    async fn send(&mut self, body: Body) {
        self.writer
            .envelope(&self.session.envelope(Some("request".into()), body))
            .await
            .unwrap();
    }

    async fn select(&mut self, selection: &ViewSelection) {
        self.send(Body::SelectView(SelectView {
            expected_view_revision: Some(self.route.view_revision),
            workspace_id: selection.workspace_id.clone(),
            tab_id: selection.tab_id.clone(),
            pane_id: selection.pane_id.clone(),
        }))
        .await;
    }

    async fn move_tab(&mut self, tab: &str, destination: &str, output: &mut Vec<u8>) -> Body {
        self.send(Body::MoveTab(MoveTab {
            expected_view_revision: Some(self.route.view_revision),
            tab_id: tab.to_owned(),
            destination_workspace_id: destination.to_owned(),
        }))
        .await;
        self.next_body(output).await
    }

    async fn input(&mut self, route: RouteToken, sequence: u64, bytes: &[u8]) {
        self.send(Body::InputChunk(InputChunk {
            route_token: Some(route),
            input_sequence: sequence,
            data: bytes.to_vec(),
        }))
        .await;
    }

    async fn enter_command_mode(&mut self, sequence: u64, output: &mut Vec<u8>) {
        self.input(self.route.clone(), sequence, b"\x1d").await;
        self.send(Body::Ping(Ping {})).await;
        assert!(matches!(self.next_body(output).await, Body::Pong(_)));
    }

    async fn client_state(&self, runtime: &Path) -> ClientState {
        corvid_client::clients(runtime)
            .await
            .unwrap()
            .clients
            .into_iter()
            .find(|client| client.client_id == self.route.client_id)
            .expect("attached client in inventory")
    }

    async fn next_body(&mut self, output: &mut Vec<u8>) -> Body {
        loop {
            if let Some(body) = self.event(output).await {
                return body;
            }
        }
    }

    async fn moved(&mut self, output: &mut Vec<u8>, destination: &ViewSelection) {
        let body = self.next_body(output).await;
        let Body::ViewChanged(view) = body else {
            panic!("expected view change, got {body:?}")
        };
        assert_eq!(view.selection.as_ref(), Some(destination));
        self.route = view.route_token.unwrap();
        self.selection = view.selection.unwrap();
    }

    async fn wait_for_detach(&mut self) {
        loop {
            match self.reader.next_frame().await.unwrap().unwrap() {
                Frame::Render(_) => {}
                Frame::Structured(payload) => {
                    assert!(matches!(
                        decode_envelope(&payload).unwrap().body,
                        Some(Body::Detach(_))
                    ));
                    return;
                }
            }
        }
    }

    async fn event(&mut self, output: &mut Vec<u8>) -> Option<Body> {
        let frame = self
            .reader
            .next_frame()
            .await
            .expect("reading frame from daemon")
            .expect("daemon closed TUI stream unexpectedly (EOF)");
        match frame {
            Frame::Render(render) => {
                if render.header.preview.is_some() {
                    return None;
                }
                output.extend(render.ansi);
                assert!(output.len() < 1024 * 1024);
                self.send(Body::FrameApplied(FrameApplied {
                    render_generation: render.header.render_generation,
                    frame_id: render.header.frame_id,
                }))
                .await;
                None
            }
            Frame::Structured(payload) => decode_envelope(&payload).unwrap().body,
        }
    }
}

#[compio::test]
async fn retired_observer_role_is_rejected_without_disturbing_the_writer() {
    let fixture = fixture_directory().unwrap();
    let runtime = fixture.path().join("run");
    let _daemon = daemon(&runtime, &fixture.path().join("state")).await;
    timeout(WAIT, async {
        let mut writer = Tui::attach_command(&runtime, Some(echo_fixture("WRITER"))).await;
        let result = Tui::try_attach_target(
            &runtime,
            Attach {
                requested_role: 2, // Retired ATTACH_ROLE_OBSERVER wire value.
                ..Default::default()
            },
        )
        .await;
        assert!(matches!(result, Err(error) if error.code == "UnsupportedCapability"));
        let mut output = Vec::new();
        writer
            .input(writer.route.clone(), 1, b"still-writing\n")
            .await;
        wait_for_text(&mut writer, &mut output, "WRITER=still-writing").await;
    })
    .await
    .unwrap();
}

async fn control(runtime: &Path, request: &str) -> String {
    let result = command(runtime)
        .args(["control", request])
        .output()
        .await
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap()
}

async fn expect_pane_preview(tui: &mut Tui, target: &ViewSelection, text: &str) {
    loop {
        let Frame::Render(frame) = tui.reader.next_frame().await.unwrap().unwrap() else {
            panic!("expected a render frame")
        };
        if let Some(preview) = frame.header.preview {
            assert_eq!(frame.header.view_revision, tui.route.view_revision);
            if preview.pane_id == target.pane_id {
                assert!(frame.header.base_frame_id.is_none());
                if String::from_utf8_lossy(&frame.ansi).contains(text) {
                    break;
                }
            }
            continue;
        }
        tui.send(Body::FrameApplied(FrameApplied {
            render_generation: frame.header.render_generation,
            frame_id: frame.header.frame_id,
        }))
        .await;
    }
}

#[compio::test]
async fn daemon_owns_tab_and_split_pane_previews_and_exact_reattach() {
    let temporary = fixture_directory().unwrap();
    let runtime = temporary.path().join("runtime");
    let state = temporary.path().join("state");
    let mut daemon = daemon(&runtime, &state).await;

    timeout(WAIT, async {
        let mut tui = Tui::attach_target(
            &runtime,
            Attach {
                launch: Some(echo_fixture("SOURCE")),
                terminal_capabilities: vec![PANE_PREVIEW_CAPABILITY.into()],
                ..Default::default()
            },
        )
        .await;
        let original = tui.selection.clone();
        let retired = tui.route.clone();
        let mut output = Vec::new();
        wait_for_text(&mut tui, &mut output, "SOURCE-READY").await;

        tui.send(Body::CreateView(CreateView {
            expected_view_revision: Some(retired.view_revision),
            target: Some(Target::SplitAxis(SplitAxis::Horizontal as i32)),
            ..Default::default()
        }))
        .await;
        let Body::ViewChanged(view) = tui.next_body(&mut output).await else {
            panic!("expected split")
        };
        tui.selection = view.selection.unwrap();
        tui.route = view.route_token.unwrap();
        let split = tui.selection.clone();
        let split_terminal = tui.route.terminal_id.clone();
        assert_eq!(split.workspace_id, original.workspace_id);
        assert_eq!(split.tab_id, original.tab_id);
        assert_ne!(split.pane_id, original.pane_id);

        expect_pane_preview(&mut tui, &original, "SOURCE-READY").await;

        tui.input(retired.clone(), 1, b"stale\n").await;
        let Body::Error(error) = tui.next_body(&mut output).await else {
            panic!("expected a fenced route")
        };
        assert_eq!(error.code, "StaleRoute");

        tui.send(Body::SetPreviewTab(corvid_protocol::wire::SetPreviewTab {
            expected_view_revision: Some(retired.view_revision),
            tab_id: Some(original.tab_id.clone()),
        }))
        .await;
        assert!(matches!(
            tui.next_body(&mut output).await,
            Body::Error(error) if error.code == "StaleRoute"
        ));

        tui.send(Body::CreateView(CreateView {
            expected_view_revision: Some(tui.route.view_revision),
            target: Some(Target::TabLabel("Other tab".into())),
            ..Default::default()
        }))
        .await;
        let Body::ViewChanged(tab) = tui.next_body(&mut output).await else {
            panic!("expected a new tab")
        };
        tui.selection = tab.selection.unwrap();
        tui.route = tab.route_token.unwrap();
        assert_eq!(tui.selection.workspace_id, original.workspace_id);
        assert_ne!(tui.selection.tab_id, original.tab_id);

        tui.send(Body::SetPreviewTab(corvid_protocol::wire::SetPreviewTab {
            expected_view_revision: Some(tui.route.view_revision),
            tab_id: Some(original.tab_id.clone()),
        }))
        .await;
        assert!(matches!(tui.next_body(&mut output).await, Body::Pong(_)));
        expect_pane_preview(&mut tui, &original, "SOURCE-READY").await;

        tui.send(Body::CreateView(CreateView {
            expected_view_revision: Some(tui.route.view_revision),
            target: Some(Target::WorkspaceLabel("Desktop workspace".into())),
            ..Default::default()
        }))
        .await;
        let Body::ViewChanged(workspace) = tui.next_body(&mut output).await else {
            panic!("expected a new workspace")
        };
        assert_ne!(
            workspace.selection.unwrap().workspace_id,
            original.workspace_id
        );
        drop(tui);
        loop {
            if corvid_client::clients(&runtime)
                .await
                .unwrap()
                .clients
                .is_empty()
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        let tui = Tui::attach_target(
            &runtime,
            Attach {
                workspace_id: Some(split.workspace_id.clone()),
                tab_id: Some(split.tab_id.clone()),
                pane_id: Some(split.pane_id.clone()),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(tui.selection, split);
        assert_eq!(tui.route.terminal_id, split_terminal);
    })
    .await
    .unwrap();
    daemon.kill().unwrap();
    daemon.status().await.unwrap();
}

#[compio::test]
async fn reorders_tabs_for_watchers_and_closes_into_the_nearest_available_tab() -> anyhow::Result<()>
{
    let fixture = fixture_directory()?;
    let runtime = fixture.path().join("run");
    let state = fixture.path().join("state");
    let mut first = daemon(&runtime, &state).await;
    let writer_capabilities = || {
        [WORKSPACE_UI_CAPABILITY, "tabs.v1"]
            .map(str::to_owned)
            .to_vec()
    };

    let (workspace, expected_order) = timeout(WAIT, async {
        let mut tui = Tui::attach_target(&runtime, Attach {
            terminal_capabilities: writer_capabilities(),
            launch: Some(echo_fixture("FIRST")),
            ..Default::default()
        }).await;
        let workspace = tui.selection.workspace_id.clone();
        let mut tabs = vec![tui.selection.clone()];
        let mut output = Vec::new();
        for label in ["Left", "Current", "Right", "Last"] {
            tui.send(Body::CreateView(CreateView {
                expected_view_revision: Some(tui.route.view_revision),
                target: Some(Target::TabLabel(label.into())),
                ..Default::default()
            })).await;
            let Body::ViewChanged(view) = tui.next_body(&mut output).await else {
                panic!("expected a new tab");
            };
            tui.route = view.route_token.unwrap();
            tui.selection = view.selection.unwrap();
            tabs.push(tui.selection.clone());
        }
        let [first, left, current, right, last] = tabs.as_slice() else { unreachable!() };
        let order = |tabs: [&ViewSelection; 5]| {
            tabs.map(|tab| tab.tab_id.clone())
        };
        let mut watch = corvid_client::watch_snapshot(&runtime).await.unwrap();
        let route = tui.route.clone();
        tui.input(route.clone(), 1, b"\x1d").await;
        tui.input(route.clone(), 2, b"t").await;
        tui.input(route.clone(), 3, b"[[").await;
        while workspace_tab_order(watch.state(), &workspace) != order([first, left, last, current, right]) {
            watch.next_change().await.unwrap();
        }
        tui.input(route.clone(), 4, b"\x1b").await;

        let command = ReorderTab {
            expected_view_revision: Some(route.view_revision),
            workspace_id: workspace.clone(),
            tab_id: left.tab_id.clone(),
            placement: Some(Placement::AfterTabId(last.tab_id.clone())),
        };
        tui.send(Body::ReorderTab(command.clone())).await;
        let Body::TabReordered(reply) = tui.next_body(&mut output).await else {
            panic!("expected tab reorder acknowledgement");
        };
        while watch.state().snapshot().sequence() < reply.commit_sequence {
            watch.next_change().await.unwrap();
        }
        assert_eq!(workspace_tab_order(watch.state(), &workspace), order([first, last, left, current, right]));
        let view = tui.client_state(&runtime).await.pane_writer_view.unwrap();
        assert_eq!(view.selection.as_ref(), Some(last));
        assert_eq!(view.terminal_id, route.terminal_id);
        assert_eq!(view.view_revision, route.view_revision);
        assert_eq!(view.lease_generation, route.writer_lease_generation);

        tui.send(Body::ReorderTab(ReorderTab {
            expected_view_revision: None,
            ..command.clone()
        })).await;
        assert!(matches!(tui.next_body(&mut output).await, Body::Error(error) if error.code == "StaleRoute"));
        tui.send(Body::ReorderTab(ReorderTab {
            placement: Some(Placement::Step(TabStep::Unspecified as i32)),
            ..command
        })).await;
        assert!(matches!(tui.next_body(&mut output).await, Body::Error(error) if error.code == "InvalidMessage"));

        let other = Tui::attach_target(&runtime, Attach {
            workspace_id: Some(workspace.clone()),
            tab_id: Some(right.tab_id.clone()),
            pane_id: Some(right.pane_id.clone()),
            terminal_capabilities: writer_capabilities(),
            ..Default::default()
        }).await;
        let other_before = other.client_state(&runtime).await;
        tui.select(current).await;
        tui.moved(&mut output, current).await;
        tui.send(Body::CloseView(CloseView {
            expected_view_revision: Some(tui.route.view_revision),
            workspace_id: workspace.clone(),
            tab_id: Some(current.tab_id.clone()),
            ..Default::default()
        })).await;
        tui.moved(&mut output, left).await;
        assert_eq!(other.client_state(&runtime).await, other_before);

        tui.send(Body::ReorderTab(ReorderTab {
            expected_view_revision: Some(tui.route.view_revision),
            workspace_id: workspace.clone(),
            tab_id: last.tab_id.clone(),
            placement: Some(Placement::BeforeTabId(current.tab_id.clone())),
        })).await;
        assert!(matches!(tui.next_body(&mut output).await, Body::Error(error) if error.code == "TargetGone"));
        drop(other);
        loop {
            let clients = corvid_client::clients(&runtime).await.unwrap();
            if clients.clients.len() == 1 { break; }
            sleep(Duration::from_millis(10)).await;
        }

        tui.send(Body::CloseView(CloseView {
            expected_view_revision: Some(tui.route.view_revision),
            workspace_id: workspace.clone(),
            tab_id: Some(left.tab_id.clone()),
            ..Default::default()
        })).await;
        tui.moved(&mut output, right).await;
        tui.send(Body::CloseView(CloseView {
            expected_view_revision: Some(tui.route.view_revision),
            workspace_id: workspace.clone(),
            tab_id: Some(right.tab_id.clone()),
            ..Default::default()
        })).await;
        tui.moved(&mut output, last).await;

        tui.send(Body::ReorderTab(ReorderTab {
            expected_view_revision: Some(tui.route.view_revision),
            workspace_id: workspace.clone(),
            tab_id: last.tab_id.clone(),
            placement: Some(Placement::BeforeTabId(first.tab_id.clone())),
        })).await;
        assert!(matches!(tui.next_body(&mut output).await, Body::TabReordered(_)));
        (workspace, [last.tab_id.clone(), first.tab_id.clone()])
    }).await?;

    // The PID belongs to this test's live daemon child.
    let pid = i32::try_from(first.id())?;
    let signalled = unsafe { nix::libc::kill(pid, nix::libc::SIGTERM) };
    if signalled == -1 {
        return Err(std::io::Error::last_os_error().into());
    }
    assert!(timeout(WAIT, first.status()).await??.success());
    let _second = daemon(&runtime, &state).await;
    let snapshot = corvid_client::snapshot(&runtime).await?;
    assert_eq!(workspace_tab_order(&snapshot, &workspace), expected_order);
    Ok(())
}

fn workspace_tab_order(
    state: &corvid_protocol::snapshot::SynchronizedSnapshot,
    id: &str,
) -> Vec<String> {
    state
        .snapshot()
        .entities()
        .find_map(|entity| match &entity.body {
            Some(EntityBody::Workspace(workspace)) if workspace.workspace_id == id => Some(
                workspace
                    .tabs
                    .iter()
                    .map(|tab| tab.tab_id.clone())
                    .collect(),
            ),
            _ => None,
        })
        .expect("workspace in snapshot")
}

#[compio::test]
async fn closes_views_and_preserves_other_writers() {
    let temporary = fixture_directory().unwrap();
    let runtime = temporary.path().join("runtime");
    let state = temporary.path().join("state");
    let mut daemon = daemon(&runtime, &state).await;

    timeout(WAIT, async {
        let mut tui = Tui::attach_command(&runtime, Some(echo_fixture("SOURCE"))).await;
        let original = tui.selection.clone();
        let original_terminal = tui.route.terminal_id.clone();
        let original_revision = tui.route.view_revision;
        let mut output = Vec::new();
        wait_for_text(&mut tui, &mut output, "SOURCE-READY").await;

        tui.send(Body::CreateView(CreateView {
            expected_view_revision: Some(original_revision),
            target: Some(Target::SplitAxis(SplitAxis::Horizontal as i32)),
            ..Default::default()
        })).await;
        let Body::ViewChanged(split) = tui.next_body(&mut output).await else {
            panic!("expected split");
        };
        let split_location = split.selection.unwrap();
        tui.selection = split_location.clone();
        tui.route = split.route_token.unwrap();
        tui.send(Body::CloseView(CloseView {
            expected_view_revision: Some(original_revision),
            workspace_id: split_location.workspace_id.clone(),
            tab_id: Some(split_location.tab_id.clone()),
            pane_id: Some(split_location.pane_id.clone()),
        })).await;
        assert!(matches!(tui.next_body(&mut output).await, Body::Error(error) if error.code == "StaleRoute"));

        let retired = tui.route.clone();
        tui.send(Body::CloseView(CloseView {
            expected_view_revision: Some(retired.view_revision),
            workspace_id: split_location.workspace_id,
            tab_id: Some(split_location.tab_id),
            pane_id: Some(split_location.pane_id),
        })).await;
        tui.moved(&mut output, &original).await;
        assert_eq!(tui.route.terminal_id, original_terminal);
        tui.input(retired, 1, b"stale\n").await;
        assert!(matches!(tui.next_body(&mut output).await, Body::Error(error) if error.code == "StaleRoute"));

        tui.send(Body::CreateView(CreateView {
            expected_view_revision: Some(tui.route.view_revision),
            target: Some(Target::TabLabel("Background".into())),
            ..Default::default()
        })).await;
        let Body::ViewChanged(tab) = tui.next_body(&mut output).await else {
            panic!("expected a new tab");
        };
        let hidden = tab.selection.unwrap();
        tui.selection = hidden.clone();
        tui.route = tab.route_token.unwrap();
        tui.select(&original).await;
        tui.moved(&mut output, &original).await;
        let unchanged = tui.route.clone();
        tui.send(Body::CloseView(CloseView {
            expected_view_revision: Some(unchanged.view_revision),
            workspace_id: hidden.workspace_id,
            tab_id: Some(hidden.tab_id),
            ..Default::default()
        })).await;
        tui.moved(&mut output, &original).await;
        assert_eq!(tui.route, unchanged);

        let other = Tui::attach_target(&runtime, Attach {
            create_workspace: Some("Other writer".into()),
            launch: Some(echo_fixture("OTHER")),
            ..Default::default()
        }).await;
        tui.send(Body::CloseView(CloseView {
            expected_view_revision: Some(tui.route.view_revision),
            workspace_id: other.selection.workspace_id.clone(),
            ..Default::default()
        })).await;
        assert!(matches!(tui.next_body(&mut output).await, Body::Error(error) if error.code == "WriterRequired"));

        tui.send(Body::CloseView(CloseView {
            expected_view_revision: Some(tui.route.view_revision),
            workspace_id: original.workspace_id.clone(),
            tab_id: Some(original.tab_id),
            ..Default::default()
        })).await;
        assert!(matches!(tui.next_body(&mut output).await, Body::Detach(_)));

        let snapshot = corvid_client::snapshot(&runtime).await.unwrap();
        let workspaces: Vec<_> = snapshot.snapshot().entities().filter_map(|entity| match &entity.body {
            Some(EntityBody::Workspace(workspace)) => Some(workspace.workspace_id.as_str()),
            _ => None,
        }).collect();
        let terminals: Vec<_> = snapshot.snapshot().entities().filter_map(|entity| match &entity.body {
            Some(EntityBody::Terminal(terminal)) => Some(terminal.terminal_id.as_str()),
            _ => None,
        }).collect();
        assert_eq!(workspaces, [other.selection.workspace_id.as_str()]);
        assert_eq!(terminals, [other.route.terminal_id.as_str()]);
    }).await.unwrap();
    daemon.kill().unwrap();
    daemon.status().await.unwrap();
}

#[compio::test]
async fn crash_restores_layout_and_cwd_with_a_new_explicit_terminal() {
    let temporary = fixture_directory().unwrap();
    let runtime = temporary.path().join("runtime");
    let state = temporary.path().join("state");
    let launch_dir = temporary.path().join("launch-directory");
    let working_dir = launch_dir.join("working directory (deleted)");
    std::fs::create_dir_all(&working_dir).unwrap();
    let mut first = daemon(&runtime, &state).await;
    timeout(WAIT, async {
        let before = control(&runtime, "workspaces").await;
        let command = LaunchCommand {
            argv: shell(concat!(
                "printf 'OLD-TERMINAL\\n'; IFS= read -r line; ",
                "cd 'working directory (deleted)' || exit 1; ",
                "printf '\\033]7;file://localhost/forged-directory\\033\\\\'; sleep 20",
            )),
            cwd: Some(launch_dir.as_os_str().as_encoded_bytes().to_vec()),
        };
        let mut tui = Tui::attach_command(&runtime, Some(command)).await;
        let mut output = Vec::new();
        wait_for_text(&mut tui, &mut output, "OLD-TERMINAL").await;
        tui.input(tui.route.clone(), 1, b"change directory\n").await;
        let expected_path = serde_json::json!(working_dir.as_os_str().as_encoded_bytes());
        let stored = loop {
            let status = control(&runtime, "status").await;
            assert!(status.contains("terminal_live=true"));
            if status.contains("persistence=saved") {
                let saved = std::fs::read_to_string(state.join("state.json")).unwrap();
                let json: serde_json::Value = serde_json::from_str(&saved).unwrap();
                let cwd = &json["layout"]["workspaces"][0]["tabs"][0]["root"]["last_cwd"];
                if cwd["path"] == expected_path {
                    assert_eq!(cwd["source"], "process_directory");
                    assert!(cwd["observed_unix_ms"].as_u64().unwrap() > 0);
                    break saved;
                }
            }
            sleep(Duration::from_millis(25)).await;
        };
        assert!(!stored.contains("OLD-TERMINAL"));
        assert!(!stored.contains(&tui.route.terminal_id));
        assert!(state.join("state.json.bak").is_file());
        first.kill().unwrap();
        first.status().await.unwrap();

        let _second = daemon(&runtime, &state).await;
        assert_eq!(before, control(&runtime, "workspaces").await);
        assert!(
            control(&runtime, "status")
                .await
                .contains("terminal_live=false")
        );
        let argv = shell("printf 'RESTORED=%s\\n' \"$(basename \"$PWD\")\"; sleep 3");
        let mut reopened = Tui::attach(&runtime, Some(argv)).await;
        assert_ne!(reopened.route.terminal_id, tui.route.terminal_id);
        let mut output = Vec::new();
        wait_for_text(
            &mut reopened,
            &mut output,
            "RESTORED=working directory (deleted)",
        )
        .await;
    })
    .await
    .unwrap();
}

#[compio::test]
async fn layout_recovery_preserves_evidence_and_future_schema() {
    let temporary = fixture_directory().unwrap();
    let runtime = temporary.path().join("runtime");
    let state = temporary.path().join("state");
    let primary = state.join("state.json");
    let backup = state.join("state.json.bak");
    let mut first = daemon(&runtime, &state).await;
    let original = control(&runtime, "workspaces").await;
    first.kill().unwrap();
    first.status().await.unwrap();

    let mut schema4: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&primary).unwrap()).unwrap();
    schema4["schema_version"] = serde_json::json!(4);
    let bytes = serde_json::to_vec(&schema4).unwrap();
    std::fs::write(&primary, &bytes).unwrap();
    let mut migrated = daemon(&runtime, &state).await;
    assert_eq!(control(&runtime, "workspaces").await, original);
    let updated: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&primary).unwrap()).unwrap();
    assert_eq!(updated["schema_version"], 5);
    assert!(updated.get("history").is_none());
    assert_eq!(std::fs::read(&backup).unwrap(), bytes);
    migrated.kill().unwrap();
    migrated.status().await.unwrap();

    std::fs::copy(&primary, &backup).unwrap();
    std::fs::write(&primary, b"{damaged").unwrap();

    let mut recovered = daemon(&runtime, &state).await;
    assert_eq!(control(&runtime, "workspaces").await, original);
    assert!(
        control(&runtime, "status")
            .await
            .contains("layout_recovery=backup")
    );
    assert_eq!(
        std::fs::read(state.join("state.json.corrupt")).unwrap(),
        b"{damaged"
    );
    recovered.kill().unwrap();
    recovered.status().await.unwrap();

    std::fs::write(&primary, b"{bad").unwrap();
    std::fs::write(&backup, b"{bad-backup").unwrap();
    let mut fresh = daemon(&runtime, &state).await;
    assert_ne!(control(&runtime, "workspaces").await, original);
    assert_eq!(
        control(&runtime, "status").await,
        "terminal_live=false\npersistence=saved\nlayout_recovery=fresh\n"
    );
    fresh.kill().unwrap();
    fresh.status().await.unwrap();

    let newer = br#"{"schema_version":99,"layout":{"future":true}}"#;
    std::fs::write(&primary, newer).unwrap();
    let refused = command(&runtime)
        .arg("daemon")
        .arg("--state-dir")
        .arg(&state)
        .output()
        .await
        .unwrap();
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("unsupported layout schema 99"));
    assert_eq!(std::fs::read(&primary).unwrap(), newer);
}

fn shell(script: &str) -> Vec<Vec<u8>> {
    ["/bin/sh", "-c", script]
        .map(|arg| arg.as_bytes().to_vec())
        .to_vec()
}

fn echo_fixture(label: &str) -> LaunchCommand {
    let mut argv = shell(
        "stty -echo; printf '%s-READY\\n' \"$1\"; while IFS= read -r line; do printf '%s=%s\\n' \"$1\" \"$line\"; done",
    );
    argv.extend([b"echo-fixture".to_vec(), label.as_bytes().to_vec()]);
    LaunchCommand {
        argv,
        ..Default::default()
    }
}

async fn wait_for_terminal(
    runtime: &Path,
    terminal_id: &str,
    condition: impl Fn(&TerminalState) -> bool,
) -> TerminalState {
    loop {
        let snapshot = corvid_client::snapshot(runtime).await.unwrap();
        if let Some(terminal) =
            snapshot
                .snapshot()
                .entities()
                .find_map(|entity| match &entity.body {
                    Some(EntityBody::Terminal(t))
                        if t.terminal_id == terminal_id && condition(t) =>
                    {
                        Some(t.clone())
                    }
                    _ => None,
                })
        {
            return terminal;
        }
        sleep(Duration::from_millis(25)).await;
    }
}

struct ControlWire {
    reader: CompioFrameReader<OwnedReadHalf>,
    writer: CompioFrameWriter<OwnedWriteHalf>,
    session: Session,
}

impl ControlWire {
    async fn connect(runtime: &Path, capability: &str) -> Self {
        let directory = RuntimeDir::open(runtime).unwrap();
        let (read, write) = directory
            .connect(SocketRole::Control)
            .await
            .unwrap()
            .split();
        let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
            .await
            .unwrap();
        let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
            .await
            .unwrap();
        let greeting = hello(
            "hello".into(),
            Some("test".into()),
            vec![capability.to_owned()],
        );
        writer.envelope(&greeting).await.unwrap();
        let reply = reader.next_envelope().await.unwrap().unwrap();
        let session = check_hello_result(&greeting, &reply, PeerRole::Control).unwrap();
        Self {
            reader,
            writer,
            session,
        }
    }

    async fn request(&mut self, id: &str, body: Body) {
        let request = self.session.envelope(Some(id.to_owned()), body);
        self.writer.envelope(&request).await.unwrap();
    }

    async fn next(&mut self) -> Envelope {
        let reply = self.reader.next_envelope().await.unwrap().unwrap();
        self.session.validate_scope(&reply).unwrap();
        reply
    }
}

#[compio::test]
async fn expired_and_unmapped_command_prefixes_reach_the_original_terminal() {
    let temporary = fixture_directory().unwrap();
    let runtime = temporary.path().join("runtime");
    let _daemon = daemon(&runtime, &temporary.path().join("state")).await;
    timeout(WAIT, async {
        let argv =
            shell("stty raw -echo; printf 'READY'; head -c 4 | od -An -tx1 | tr -s ' '; sleep 4");
        let mut tui = Tui::attach(&runtime, Some(argv)).await;
        let mut output = Vec::new();
        wait_for_text(&mut tui, &mut output, "READY").await;
        tui.enter_command_mode(1, &mut output).await;
        assert!(control(&runtime, "clients").await.contains("mode=Command"));

        while tui
            .client_state(&runtime)
            .await
            .pane_writer_view
            .as_ref()
            .map(|view| view.input_mode)
            == Some(TuiInputMode::Command as i32)
        {
            sleep(Duration::from_millis(25)).await;
        }
        assert!(
            control(&runtime, "clients")
                .await
                .contains("mode=Passthrough")
        );
        tui.input(tui.route.clone(), 2, b"x").await;

        tui.enter_command_mode(3, &mut output).await;
        tui.input(tui.route.clone(), 4, b"r").await;
        wait_for_text(&mut tui, &mut output, "1d 78 1d 72").await;
        assert_eq!(
            tui.client_state(&runtime)
                .await
                .pane_writer_view
                .as_ref()
                .map(|view| view.input_mode),
            Some(TuiInputMode::Passthrough as i32)
        );
    })
    .await
    .unwrap();
}

#[compio::test]
async fn dubeolsik_keys_drive_workspace_commands_and_keep_terminal_text() {
    let temporary = fixture_directory().unwrap();
    let runtime = temporary.path().join("runtime");
    let _daemon = daemon(&runtime, &temporary.path().join("state")).await;
    timeout(WAIT, async {
        let mut tui = Tui::attach_target(
            &runtime,
            Attach {
                launch: Some(echo_fixture("SOURCE")),
                terminal_capabilities: [WORKSPACE_UI_CAPABILITY, "tabs.v1", CREATE_VIEW_CAPABILITY]
                    .map(str::to_owned)
                    .to_vec(),
                ..Default::default()
            },
        )
        .await;
        let mut output = Vec::new();
        wait_for_text(&mut tui, &mut output, "SOURCE-READY").await;
        tui.input(tui.route.clone(), 1, "ㅅㅔ한글\n".as_bytes())
            .await;
        wait_for_text(&mut tui, &mut output, "SOURCE=ㅅㅔ한글").await;

        tui.enter_command_mode(2, &mut output).await;
        tui.input(tui.route.clone(), 3, "ㅅ".as_bytes()).await;
        wait_for_text(&mut tui, &mut output, "Preview").await;
        tui.input(tui.route.clone(), 4, "ㅜ".as_bytes()).await;
        let Body::ViewChanged(view) = tui.next_body(&mut output).await else {
            panic!("expected a new tab")
        };
        let tab = view.selection.unwrap();
        assert_ne!(tab.tab_id, tui.selection.tab_id);
        tui.route = view.route_token.unwrap();

        tui.enter_command_mode(5, &mut output).await;
        tui.input(tui.route.clone(), 6, "ㅔ".as_bytes()).await;
        wait_for_text(&mut tui, &mut output, "r Right").await;
        tui.input(tui.route.clone(), 7, "ㄱ".as_bytes()).await;
        let Body::ViewChanged(view) = tui.next_body(&mut output).await else {
            panic!("expected a split pane")
        };
        let split = view.selection.unwrap();
        assert_eq!(split.tab_id, tab.tab_id);
        assert_ne!(split.pane_id, tab.pane_id);
    })
    .await
    .unwrap();
}

#[compio::test]
async fn snapshot_watch_delivers_committed_routes_and_detach_in_order() {
    let temporary = fixture_directory().unwrap();
    let runtime = temporary.path().join("runtime");
    let _daemon = daemon(&runtime, &temporary.path().join("state")).await;
    timeout(WAIT, async {
        let mut watch = ControlWire::connect(&runtime, WATCH_CAPABILITY).await;
        watch
            .request("watch", Body::SnapshotWatch(SnapshotWatch::default()))
            .await;
        let begin = watch.next().await;
        assert!(matches!(begin.body, Some(Body::SnapshotBegin(_))));
        assert_eq!(begin.request_id.as_deref(), Some("watch"));
        assert_eq!(begin.sequence, Some(0));

        let tui = Tui::attach_target(
            &runtime,
            Attach {
                create_workspace: Some("Watched".to_owned()),
                launch: Some(echo_fixture("WATCH")),
                ..Default::default()
            },
        )
        .await;
        let mut sequence = 0;
        let mut ready = false;
        let mut workspace = false;
        let mut terminal = false;
        let mut client = false;
        while !(ready && workspace && terminal && client) {
            let frame = watch.next().await;
            assert_eq!(frame.subscription_id, begin.subscription_id);
            match frame.body.unwrap() {
                Body::SnapshotChunk(chunk) => {
                    assert_eq!(frame.sequence, Some(0));
                    assert_eq!(frame.request_id.as_deref(), Some("watch"));
                    assert!(
                        chunk
                            .entities
                            .iter()
                            .all(|entity| matches!(entity.body, Some(EntityBody::Workspace(_))))
                    );
                }
                Body::SnapshotEnd(_) => assert_eq!(frame.sequence, Some(0)),
                Body::WatchReady(_) => {
                    assert_eq!(frame.sequence, Some(sequence));
                    assert!(frame.request_id.is_none());
                    ready = true;
                }
                Body::SnapshotDelta(delta) => {
                    sequence += 1;
                    assert_eq!(frame.sequence, Some(sequence));
                    assert!(frame.request_id.is_none());
                    for entity in delta.upsert {
                        match entity.body.unwrap() {
                            EntityBody::Workspace(state)
                                if state.workspace_id == tui.selection.workspace_id =>
                            {
                                workspace = true;
                            }
                            EntityBody::Terminal(state) => {
                                assert!(workspace);
                                assert_eq!(state.terminal_id, tui.route.terminal_id);
                                assert_eq!(state.location.as_ref(), Some(&tui.selection));
                                terminal = true;
                            }
                            EntityBody::Client(state) => {
                                assert!(terminal);
                                assert_eq!(state.client_id, tui.route.client_id);
                                let pane_view = state.pane_writer_view.as_ref().unwrap();
                                assert_eq!(pane_view.selection.as_ref(), Some(&tui.selection));
                                assert_eq!(
                                    pane_view.lease_generation,
                                    tui.route.writer_lease_generation
                                );
                                client = true;
                            }
                            _ => {}
                        }
                    }
                }
                other => panic!("unexpected snapshot event: {other:?}"),
            }
        }

        watch
            .request("clients", Body::ListClients(ListClients {}))
            .await;
        let reply = watch.next().await;
        let Some(Body::ClientList(list)) = reply.body else {
            panic!("missing client list")
        };
        assert_eq!(reply.request_id.as_deref(), Some("clients"));
        assert_eq!(list.clients[0].client_id, tui.route.client_id);
        let client_id = tui.route.client_id.clone();
        let terminal_id = tui.route.terminal_id.clone();
        drop(tui);
        let detached = watch.next().await;
        let Some(Body::SnapshotDelta(delta)) = detached.body else {
            panic!("missing detach delta")
        };
        assert_eq!(detached.sequence, Some(sequence + 1));
        assert_eq!(delta.remove.len(), 1);
        assert_eq!(delta.remove[0].kind, EntityKind::Client as i32);
        assert_eq!(delta.remove[0].id, client_id);

        let mut one_shot = ControlWire::connect(&runtime, SNAPSHOT_CAPABILITY).await;
        one_shot
            .request("snapshot", Body::GetSnapshot(GetSnapshot::default()))
            .await;
        let start = one_shot.next().await;
        let Some(Body::SnapshotBegin(base)) = start.body else {
            panic!("missing snapshot begin")
        };
        assert_eq!(start.sequence, detached.sequence);
        assert!(start.subscription_id.is_none());
        let mut terminal_still_live = false;
        for index in 0..base.chunks {
            let reply = one_shot.next().await;
            let Some(Body::SnapshotChunk(chunk)) = reply.body else {
                panic!("missing snapshot chunk")
            };
            assert_eq!(chunk.index, index);
            for entity in chunk.entities {
                assert!(!matches!(entity.body, Some(EntityBody::Client(_))));
                if let Some(EntityBody::Terminal(terminal)) = entity.body {
                    terminal_still_live |= terminal.terminal_id == terminal_id;
                }
            }
        }
        assert!(terminal_still_live);
        assert!(matches!(
            one_shot.next().await.body,
            Some(Body::SnapshotEnd(_))
        ));
    })
    .await
    .unwrap();
}

#[compio::test]
async fn snapshot_client_keeps_last_state_offline_and_resyncs_at_new_epoch() {
    let temporary = fixture_directory().unwrap();
    let runtime = temporary.path().join("runtime");
    let state = temporary.path().join("state");
    let mut original = daemon(&runtime, &state).await;

    timeout(WAIT, async {
        let mut watch = corvid_client::watch_snapshot(&runtime).await.unwrap();
        assert!(watch.is_ready());
        let session = watch.state().session().clone();
        // A caller may cancel a pending read without dropping a partial frame.
        assert!(timeout(Duration::from_millis(20), watch.next_change()).await.is_err());

        let tui = Tui::attach_command(&runtime, Some(echo_fixture("SYNC"))).await;
        let client_id = tui.route.client_id.clone();
        let terminal_id = tui.route.terminal_id.clone();
        let has_client = |watch: &corvid_client::SnapshotWatch| watch.state().snapshot().entities()
            .any(|entry| matches!(&entry.body, Some(EntityBody::Client(client)) if client.client_id == client_id));
        while !has_client(&watch) {
            watch.next_change().await.unwrap();
        }
        drop(tui);
        while has_client(&watch) {
            watch.next_change().await.unwrap();
        }

        original.kill().unwrap();
        original.status().await.unwrap();
        assert!(watch.next_change().await.is_err());
        assert!(!watch.is_ready());
        assert!(watch.state().snapshot().entities().any(|entry| matches!(&entry.body,
            Some(EntityBody::Terminal(terminal)) if terminal.terminal_id == terminal_id)));

        let _replacement = daemon(&runtime, &state).await;
        let replacement = corvid_client::snapshot(&runtime).await.unwrap();
        assert_eq!(replacement.session().host_id, session.host_id);
        assert_ne!(replacement.session().server_epoch, session.server_epoch);
        assert_eq!(replacement.snapshot().sequence(), 0);
        assert!(replacement.snapshot().entities().all(|entry| matches!(entry.body, Some(EntityBody::Workspace(_)))));
    }).await.unwrap();
}

#[compio::test]
async fn separate_workspace_writers_and_tab_transitions_preserve_exact_routes() {
    let temporary = fixture_directory().unwrap();
    let runtime = temporary.path().join("runtime");
    let _daemon = daemon(&runtime, &temporary.path().join("state")).await;
    timeout(WAIT, async {
        let mut first = Tui::attach_command(&runtime, Some(echo_fixture("A"))).await;
        let mut other = Tui::attach_target(
            &runtime,
            Attach {
                create_workspace: Some("Other".into()),
                launch: Some(echo_fixture("B")),
                ..Default::default()
            },
        )
        .await;
        let (mut first_output, mut other_output) = (Vec::new(), Vec::new());
        wait_for_text(&mut first, &mut first_output, "A-READY").await;
        wait_for_text(&mut other, &mut other_output, "B-READY").await;
        assert_ne!(first.selection.workspace_id, other.selection.workspace_id);
        assert_ne!(first.route.terminal_id, other.route.terminal_id);

        first.select(&other.selection).await;
        let Body::Error(error) = first.next_body(&mut first_output).await else {
            panic!("expected conflict")
        };
        assert_eq!(error.code, "WorkspaceBusy");
        first.input(first.route.clone(), 1, b"FIRST\n").await;
        other.input(other.route.clone(), 1, b"OTHER\n").await;
        wait_for_text(&mut first, &mut first_output, "A=FIRST").await;
        wait_for_text(&mut other, &mut other_output, "B=OTHER").await;

        let first_selection = first.selection.clone();
        let first_terminal = first.route.terminal_id.clone();
        first
            .send(Body::Detach(corvid_protocol::wire::Detach {}))
            .await;
        while first.reader.next_frame().await.unwrap().is_some() {}
        drop(first);
        sleep(Duration::from_millis(40)).await;

        let mut second_tab = Tui::attach_target(
            &runtime,
            Attach {
                workspace_id: Some(first_selection.workspace_id.clone()),
                create_tab: Some("Second".into()),
                launch: Some(echo_fixture("C")),
                ..Default::default()
            },
        )
        .await;
        let mut switched_output = Vec::new();
        wait_for_text(&mut second_tab, &mut switched_output, "C-READY").await;
        let retired = second_tab.route.clone();
        second_tab.select(&first_selection).await;
        second_tab
            .moved(&mut switched_output, &first_selection)
            .await;
        assert_eq!(second_tab.route.terminal_id, first_terminal);
        assert_eq!(second_tab.route.client_id, retired.client_id);
        assert_eq!(second_tab.route.view_revision, retired.view_revision + 1);
        second_tab.input(retired, 1, b"BAD\n").await;
        second_tab
            .input(second_tab.route.clone(), 2, b"AFTER\n")
            .await;
        let Body::Error(error) = second_tab.next_body(&mut switched_output).await else {
            panic!("expected stale route")
        };
        assert_eq!(error.code, "StaleRoute");
        wait_for_text(&mut second_tab, &mut switched_output, "A=AFTER").await;
        assert!(!String::from_utf8_lossy(&switched_output).contains("A=BAD"));

        let other_selection = other.selection.clone();
        let other_terminal = other.route.terminal_id.clone();
        other.input(other.route.clone(), 2, b"UNCHANGED\n").await;
        wait_for_text(&mut other, &mut other_output, "B=UNCHANGED").await;
        other
            .send(Body::Detach(corvid_protocol::wire::Detach {}))
            .await;
        while other.reader.next_frame().await.unwrap().is_some() {}
        drop(other);
        sleep(Duration::from_millis(40)).await;

        second_tab.select(&other_selection).await;
        second_tab
            .moved(&mut switched_output, &other_selection)
            .await;
        assert_eq!(second_tab.route.terminal_id, other_terminal);
        assert_ne!(second_tab.route.writer_lease_generation, 0);
    })
    .await
    .unwrap();
}

const TEST_PASTE_ID: &str = "00000000-0000-0000-0000-000000000001";

async fn begin_paste(tui: &mut Tui, sequence: u64) {
    tui.send(Body::PasteBegin(PasteBegin {
        route_token: Some(tui.route.clone()),
        paste_id: TEST_PASTE_ID.into(),
        input_sequence: sequence,
    }))
    .await;
}

async fn paste_chunk(tui: &mut Tui, data: Vec<u8>) {
    tui.send(Body::PasteChunk(PasteChunk {
        paste_id: TEST_PASTE_ID.into(),
        data,
    }))
    .await;
}

async fn end_paste(tui: &mut Tui) {
    tui.send(Body::PasteEnd(PasteEnd {
        paste_id: TEST_PASTE_ID.into(),
    }))
    .await;
}

async fn resize(tui: &mut Tui) {
    tui.send(Body::ResizeViewport(ResizeViewport {
        client_id: tui.route.client_id.clone(),
        connection_generation: tui.route.connection_generation,
        viewport: Some(Viewport {
            cols: 100,
            rows: 30,
            cell_width_px: None,
            cell_height_px: None,
        }),
    }))
    .await;
}

async fn wait_for_text(tui: &mut Tui, output: &mut Vec<u8>, needle: &str) {
    while !String::from_utf8_lossy(output).contains(needle) {
        assert!(tui.event(output).await.is_none());
    }
}

#[compio::test]
async fn incomplete_and_oversized_pastes_cannot_write_across_resize() {
    let temporary = fixture_directory().unwrap();
    let runtime = temporary.path().join("runtime");
    let _daemon = daemon(&runtime, &temporary.path().join("state")).await;
    timeout(WAIT, async {
        let mut tui = Tui::attach(&runtime, Some(shell(
            "stty -echo; printf 'READY\\n'; while IFS= read -r line; do printf 'INPUT=%s\\n' \"$line\"; done"
        ))).await;
        let mut output = Vec::new();
        wait_for_text(&mut tui, &mut output, "READY").await;
        begin_paste(&mut tui, 1).await;
        paste_chunk(&mut tui, b"BAD\n".to_vec()).await;
        resize(&mut tui).await;
        let mut aborted = false;
        loop {
            match tui.event(&mut output).await {
                Some(Body::Error(error)) if error.code == "StaleRoute" => aborted = true,
                Some(Body::ViewChanged(view)) => {
                    tui.route = view.route_token.unwrap();
                    break;
                }
                None => {}
                _ => panic!("unexpected resize event"),
            }
        }
        assert!(aborted);
        end_paste(&mut tui).await;
        loop {
            if let Some(Body::Error(error)) = tui.event(&mut output).await {
                assert_eq!(error.code, "StaleRoute");
                break;
            }
        }

        begin_paste(&mut tui, 2).await;
        for _ in 0..128 {
            paste_chunk(&mut tui, vec![b'X'; 8192]).await;
        }
        paste_chunk(&mut tui, vec![b'\n']).await;
        loop {
            if let Some(Body::Error(error)) = tui.event(&mut output).await {
                assert_eq!(error.code, "LimitExceeded");
                break;
            }
        }
        begin_paste(&mut tui, 3).await;
        paste_chunk(&mut tui, b"YES\n".to_vec()).await;
        end_paste(&mut tui).await;
        wait_for_text(&mut tui, &mut output, "INPUT=YES").await;
        let transcript = String::from_utf8_lossy(&output);
        assert!(!transcript.contains("INPUT=BAD") && !transcript.contains("INPUT=XXXX"));
    }).await.unwrap();
}

#[compio::test]
async fn accepted_paste_blocks_resize_until_its_full_batch_is_written() {
    let temporary = fixture_directory().unwrap();
    let runtime = temporary.path().join("runtime");
    let _daemon = daemon(&runtime, &temporary.path().join("state")).await;
    timeout(WAIT, async {
        let argv = shell("stty -echo -icanon min 1 time 0; printf 'READY\\n'; sleep .7; head -c 65536 >/dev/null; printf 'COMPLETE\\n'; sleep 10");
        let mut tui = Tui::attach(&runtime, Some(argv)).await;
        let mut output = Vec::new();
        wait_for_text(&mut tui, &mut output, "READY").await;
        begin_paste(&mut tui, 1).await;
        for _ in 0..8 {
            paste_chunk(&mut tui, vec![b'X'; 8192]).await;
        }
        end_paste(&mut tui).await;
        resize(&mut tui).await;
        loop {
            if let Some(Body::Error(error)) = tui.event(&mut output).await {
                assert_eq!(error.code, "InputBusy");
                break;
            }
        }
        wait_for_text(&mut tui, &mut output, "COMPLETE").await;
        resize(&mut tui).await;
        loop {
            if let Some(Body::ViewChanged(view)) = tui.event(&mut output).await {
                assert_eq!(view.view_revision, tui.route.view_revision + 1);
                break;
            }
        }
    }).await.unwrap();
}

#[compio::test]
async fn stalled_partial_paste_reports_failure_and_fences_the_writer() {
    let temporary = fixture_directory().unwrap();
    let runtime = temporary.path().join("runtime");
    let _daemon = daemon(&runtime, &temporary.path().join("state")).await;
    timeout(WAIT, async {
        let argv = shell("stty -echo -icanon min 1 time 0; printf 'READY\\n'; sleep 15");
        let mut tui = Tui::attach(&runtime, Some(argv)).await;
        let mut output = Vec::new();
        wait_for_text(&mut tui, &mut output, "READY").await;
        begin_paste(&mut tui, 1).await;
        for _ in 0..8 {
            paste_chunk(&mut tui, vec![b'X'; 8192]).await;
        }
        end_paste(&mut tui).await;
        loop {
            if let Some(Body::Error(error)) = tui.event(&mut output).await {
                assert_eq!(error.code, "PartialDelivery");
                assert!(!error.retryable);
                break;
            }
        }
        assert!(tui.reader.next_frame().await.unwrap().is_none());
        let next = Tui::attach(&runtime, None).await;
        assert_eq!(next.route.terminal_id, tui.route.terminal_id);
        assert_ne!(next.route.client_id, tui.route.client_id);
    })
    .await
    .unwrap();
}

#[compio::test]
async fn resize_fences_previous_route_before_any_pty_write() {
    let temporary = fixture_directory().unwrap();
    let runtime = temporary.path().join("runtime");
    let _daemon = daemon(&runtime, &temporary.path().join("state")).await;
    timeout(WAIT, async {
        let argv = shell("stty -echo; printf 'READY\\n'; while IFS= read -r line; do printf 'INPUT=%s\\n' \"$line\"; done");
        let mut tui = Tui::attach(&runtime, Some(argv)).await;
        let mut output = Vec::new();
        while !String::from_utf8_lossy(&output).contains("READY") {
            assert!(tui.event(&mut output).await.is_none());
        }
        let old = tui.route.clone();
        tui.send(Body::ResizeViewport(ResizeViewport {
            client_id: old.client_id.clone(),
            connection_generation: old.connection_generation,
            viewport: Some(Viewport {
                cols: 100,
                rows: 30,
                cell_width_px: None,
                cell_height_px: None,
            }),
        })).await;
        let new = loop {
            if let Some(Body::ViewChanged(view)) = tui.event(&mut output).await {
                break view.route_token.unwrap();
            }
        };
        assert!(new.view_revision > old.view_revision);
        for (route, data) in [(old, b"BAD\n"), (new, b"YES\n")] {
            tui.send(Body::InputChunk(InputChunk {
                route_token: Some(route),
                input_sequence: 1,
                data: data.to_vec(),
            })).await;
        }
        let mut rejected = false;
        while !String::from_utf8_lossy(&output).contains("INPUT=YES") {
            if let Some(Body::Error(error)) = tui.event(&mut output).await {
                assert_eq!(error.code, "StaleRoute");
                rejected = true;
            }
        }
        assert!(rejected);
        assert!(!String::from_utf8_lossy(&output).contains("INPUT=BAD"));
    }).await.unwrap();
}

#[compio::test]
async fn malformed_and_stalled_frames_leave_the_existing_pty_usable() {
    let temporary = fixture_directory().unwrap();
    let runtime = temporary.path().join("runtime");
    let _daemon = daemon(&runtime, &temporary.path().join("state")).await;

    timeout(Duration::from_secs(12), async {
        let mut owner = Tui::attach_command(&runtime, Some(echo_fixture("BOUNDARY"))).await;
        let mut output = Vec::new();
        wait_for_text(&mut owner, &mut output, "BOUNDARY-READY").await;
        let host = control(&runtime, "host").await;
        let clients = control(&runtime, "clients").await;

        for role in [SocketRole::Control, SocketRole::Client] {
            reject_invalid_frames(&runtime, role).await;
        }
        reject_required_capability(&runtime).await;

        let (mut stalled, mut write) = connect_raw(&runtime, SocketRole::Control).await;
        {
            let mut writer = CompioFrameWriter::start(&mut write, FrameRole::StructuredOnly)
                .await
                .unwrap();
            let greeting = hello("stalled".into(), Some("test-controller".into()), vec![]);
            writer.envelope(&greeting).await.unwrap();
            let reply = stalled.next_envelope().await.unwrap().unwrap();
            check_hello_result(&greeting, &reply, PeerRole::Control).unwrap();
        }
        write.write_all(&[0, 0]).await.unwrap();
        write.flush().await.unwrap();
        let started = Instant::now();
        owner
            .input(owner.route.clone(), 1, b"while-stalled\n")
            .await;
        wait_for_text(&mut owner, &mut output, "BOUNDARY=while-stalled").await;
        assert_eq!(control(&runtime, "ping").await, "pong\n");

        let eof = timeout(
            COMMAND_TIMEOUT + Duration::from_secs(2),
            stalled.next_frame(),
        )
        .await
        .unwrap();
        assert!(eof.unwrap().is_none());
        assert!(started.elapsed() >= COMMAND_TIMEOUT.saturating_sub(Duration::from_millis(250)));

        owner
            .input(owner.route.clone(), 2, b"after-rejection\n")
            .await;
        wait_for_text(&mut owner, &mut output, "BOUNDARY=after-rejection").await;
        assert_eq!(control(&runtime, "host").await, host);
        assert_eq!(control(&runtime, "clients").await, clients);
    })
    .await
    .unwrap();
}

async fn connect_raw(
    runtime: &Path,
    role: SocketRole,
) -> (CompioFrameReader<OwnedReadHalf>, OwnedWriteHalf) {
    let runtime = RuntimeDir::open(runtime).unwrap();
    let (read, write) = runtime.connect(role).await.unwrap().split();
    let frame_role = if role == SocketRole::Client {
        FrameRole::TuiOutput
    } else {
        FrameRole::StructuredOnly
    };
    let reader = CompioFrameReader::start(read, frame_role).await.unwrap();
    (reader, write)
}

async fn reject_invalid_frames(runtime: &Path, role: SocketRole) {
    let invalid = [
        (0, &[][..]),
        (u32::MAX, &[]),
        (CONTROL_LIMIT as u32 + 1, &[]),
        (1, &[2]),
        (1, &[99]),
        (3, &[1, 0x52]),
        (6, &[1, 0x52, 3, 0x0a, 1, 0xff]),
    ];
    let mut attempts = vec![b"CRV0".to_vec(), b"CRV1\0\0".to_vec()];
    attempts.extend(invalid.into_iter().map(|(length, payload)| {
        let mut bytes = FRAME_PREAMBLE.to_vec();
        bytes.extend(length.to_be_bytes());
        bytes.extend(payload);
        bytes
    }));
    for bytes in attempts {
        let (mut reader, mut write) = connect_raw(runtime, role).await;
        write.write_all(bytes).await.0.unwrap();
        write.flush().await.unwrap();
        write.shutdown().await.unwrap();
        assert!(reader.next_frame().await.unwrap().is_none());
    }
}

async fn reject_required_capability(runtime: &Path) {
    let (mut reader, write) = connect_raw(runtime, SocketRole::Client).await;
    let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
        .await
        .unwrap();
    let greeting = hello(
        "missing-capability".into(),
        None,
        vec!["fixture_missing.v1".into()],
    );
    writer.envelope(&greeting).await.unwrap();
    let reply = reader.next_envelope().await.unwrap().unwrap();
    let fault = check_hello_result(&greeting, &reply, PeerRole::Tui).unwrap_err();
    assert_eq!(fault.code, "UnsupportedCapability");
    assert!(reader.next_frame().await.unwrap().is_none());
}

#[compio::test]
async fn stalled_render_and_snapshot_consumers_release_their_connections() {
    let temporary = fixture_directory().unwrap();
    let runtime = temporary.path().join("runtime");
    let state = temporary.path().join("state");
    let layout = PressureLayout::seed(&state);
    let daemon = daemon(&runtime, &state).await;
    let daemon_pid = daemon.id();

    timeout(Duration::from_secs(20), async {
        let mut independent = layout.open_views(&runtime).await;
        let mut watchers = stall_watchers(&runtime).await;
        let mut control = ControlWire::connect(&runtime, "ping.v1").await;

        let progress = temporary.path().join("progress");
        let mut stalled = attach_at(&runtime, &layout.flood, flooding_child(&progress)).await;
        let Some(Frame::Render(_)) = stalled.reader.next_frame().await.unwrap() else {
            panic!("expected initial render");
        };
        let stalled_since = Instant::now();
        let mut independent_output = Vec::new();
        let pressure = layout.churn(&mut independent, &mut control, &mut independent_output).await;
        assert_watch_disconnected(&mut watchers[0]).await;

        let recovered = corvid_client::watch_snapshot(&runtime).await.unwrap();
        assert!(recovered.state().snapshot().sequence() >= pressure.sequence);
        independent.input(independent.route.clone(), 1, b"OK\n").await;
        wait_for_text(&mut independent, &mut independent_output, "INDEPENDENT=OK").await;

        assert!(stalled.reader.next_frame().await.unwrap().is_none());
        let render_timeout = stalled_since.elapsed();
        let queries_before = std::fs::read_to_string(&progress).unwrap().lines().count();
        // BSD utilities and loaded CI hosts have different fork costs. Verify
        // continuing PTY progress after disconnection, not an elapsed-time count.
        let mut queries = queries_before;
        timeout(Duration::from_secs(3), async {
            loop {
                queries = std::fs::read_to_string(&progress).unwrap().lines().count();
                if queries >= queries_before + 2 { break; }
                sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap_or_else(|_| {
            panic!("PTY stopped parsing output or replying to queries: before={queries_before}, after={queries}")
        });

        let mut reattached = Tui::attach_target(&runtime, Attach {
            workspace_id: Some(layout.flood.workspace_id.clone()),
            ..Default::default()
        }).await;
        assert_eq!(reattached.route.terminal_id, stalled.route.terminal_id);
        assert_ne!(reattached.route.client_id, stalled.route.client_id);
        let Some(Frame::Render(frame)) = reattached.reader.next_frame().await.unwrap() else {
            panic!("expected full redraw");
        };
        assert!(frame.header.base_frame_id.is_none());
        reattached.send(Body::FrameApplied(FrameApplied {
            render_generation: frame.header.render_generation,
            frame_id: frame.header.frame_id,
        })).await;
        let mut redraw = frame.ansi;
        wait_for_text(&mut reattached, &mut redraw, "ORDERED-OUTPUT").await;

        #[cfg(target_os = "linux")]
        let memory = std::fs::read_to_string(format!("/proc/{daemon_pid}/status")).unwrap();
        #[cfg(target_os = "linux")]
        let high_water = memory.lines().find(|line| line.starts_with("VmHWM:")).unwrap();
        #[cfg(target_os = "macos")]
        let memory = std::process::Command::new("ps").args(["-o", "rss=", "-p", &daemon_pid.to_string()]).output().unwrap();
        #[cfg(target_os = "macos")]
        let high_water = String::from_utf8_lossy(&memory.stdout);

        eprintln!("pressure moves={PRESSURE_MOVES} watch_count={PRESSURE_WATCHES} churn={:?} ping_max={:?} input_max={:?} render_disconnect={render_timeout:?} pty_queries={queries} {high_water}",
            pressure.elapsed, pressure.ping_max, pressure.input_max);
    }).await.unwrap();
}

struct PressureLayout {
    views: [ViewSelection; 2],
    hidden: ViewSelection,
    flood: ViewSelection,
}

struct PressureSample {
    sequence: u64,
    elapsed: Duration,
    ping_max: Duration,
    input_max: Duration,
}

impl PressureLayout {
    fn seed(state: &Path) -> Self {
        let (left, left_tab) = pressure_tab("Left", &Uuid::new_v4().to_string());
        let (right, right_tab) = pressure_tab("Right", &Uuid::new_v4().to_string());
        let (hidden, hidden_tab) = pressure_tab("Movable", &left.workspace_id);
        let (flood, flood_tab) = pressure_tab("Flood", &Uuid::new_v4().to_string());
        let mut left_tabs = vec![left_tab, hidden_tab];
        let mut right_tabs = vec![right_tab];
        let padding = "x".repeat(1024);
        for _ in 0..60 {
            left_tabs.push(pressure_tab(&padding, &left.workspace_id).1);
            right_tabs.push(pressure_tab(&padding, &right.workspace_id).1);
        }

        let layout = serde_json::json!({"schema_version": 5, "layout": {"workspaces": [
            {"id": left.workspace_id, "label": "Left", "tabs": left_tabs},
            {"id": right.workspace_id, "label": "Right", "tabs": right_tabs},
            {"id": flood.workspace_id, "label": "Flood", "tabs": [flood_tab]},
        ]}});
        RuntimeDir::create(state)
            .unwrap()
            .replace_private_file("state.json", &serde_json::to_vec(&layout).unwrap())
            .unwrap();
        Self {
            views: [left, right],
            hidden,
            flood,
        }
    }

    async fn open_views(&self, runtime: &Path) -> Tui {
        for selection in [&self.hidden, &self.views[1]] {
            drop(attach_at(runtime, selection, echo_fixture("INDEPENDENT")).await);
            while !corvid_client::clients(runtime)
                .await
                .unwrap()
                .clients
                .is_empty()
            {
                sleep(Duration::from_millis(10)).await;
            }
        }
        let mut tui = attach_at(runtime, &self.views[0], echo_fixture("INDEPENDENT")).await;
        self.prepare_hidden_tab_for_moves(&mut tui).await;
        tui
    }

    async fn prepare_hidden_tab_for_moves(&self, tui: &mut Tui) {
        // Removing a client precedes the terminal worker retiring its view.
        // Establish a movable hidden tab before starting the pressure measurement.
        let mut output = Vec::new();
        timeout(WAIT, async {
            loop {
                match tui
                    .move_tab(
                        &self.hidden.tab_id,
                        &self.views[1].workspace_id,
                        &mut output,
                    )
                    .await
                {
                    Body::TabMoved(_) => break,
                    Body::Error(error) if error.code == "InputBusy" => {
                        sleep(Duration::from_millis(10)).await;
                    }
                    reply => panic!("unexpected setup move result {reply:?}"),
                }
            }
        })
        .await
        .expect("hidden terminal did not retire its setup view");
        tui.select(&self.views[1]).await;
        tui.moved(&mut output, &self.views[1]).await;
        assert!(matches!(
            tui.move_tab(
                &self.hidden.tab_id,
                &self.views[0].workspace_id,
                &mut output
            )
            .await,
            Body::TabMoved(_)
        ));
        tui.select(&self.views[0]).await;
        tui.moved(&mut output, &self.views[0]).await;
    }

    async fn churn(
        &self,
        tui: &mut Tui,
        control: &mut ControlWire,
        output: &mut Vec<u8>,
    ) -> PressureSample {
        let started = Instant::now();
        let mut sequence = 0;
        let mut ping_max = Duration::ZERO;
        let mut input_max = Duration::ZERO;
        for index in 0..PRESSURE_MOVES {
            let destination = &self.views[(index + 1) % self.views.len()];
            let moved = tui
                .move_tab(&self.hidden.tab_id, &destination.workspace_id, output)
                .await;
            let Body::TabMoved(moved) = moved else {
                panic!("unexpected move result {moved:?}")
            };
            sequence = moved.commit_sequence;

            if index % 8 == 0 {
                let start = Instant::now();
                control.request("ping", Body::Ping(Ping {})).await;
                let pong = timeout(Duration::from_secs(2), control.next())
                    .await
                    .unwrap();
                assert!(matches!(pong.body, Some(Body::Pong(_))));
                ping_max = ping_max.max(start.elapsed());

                let marker = format!("pressure-{index}");
                let start = Instant::now();
                tui.input(tui.route.clone(), 1, format!("{marker}\n").as_bytes())
                    .await;
                wait_for_text(tui, output, &format!("INDEPENDENT={marker}")).await;
                input_max = input_max.max(start.elapsed());
            }
            tui.select(destination).await;
            tui.moved(output, destination).await;
        }
        PressureSample {
            sequence,
            elapsed: started.elapsed(),
            ping_max,
            input_max,
        }
    }
}

fn pressure_tab(label: &str, workspace: &str) -> (ViewSelection, serde_json::Value) {
    let location = ViewSelection {
        workspace_id: workspace.to_owned(),
        tab_id: Uuid::new_v4().to_string(),
        pane_id: Uuid::new_v4().to_string(),
    };
    let tab = serde_json::json!({"id": location.tab_id, "label": label, "manual_name": label, "root": {
        "kind": "pane", "id": location.pane_id, "last_cwd": null,
    }});
    (location, tab)
}

async fn attach_at(runtime: &Path, selection: &ViewSelection, launch: LaunchCommand) -> Tui {
    Tui::attach_target(
        runtime,
        Attach {
            workspace_id: Some(selection.workspace_id.clone()),
            tab_id: Some(selection.tab_id.clone()),
            launch: Some(launch),
            ..Default::default()
        },
    )
    .await
}

fn flooding_child(progress: &Path) -> LaunchCommand {
    let mut argv = shell(
        r#"
        stty raw -echo
        # Flood a scroll region below the marker so the next burst cannot erase
        # it between render ticks. Query coordinates still refer to the full screen.
        printf '\033[6;24r'
        i=0
        while :; do
            printf '\033[6;1H%32768s\033[3;5H\033[6n' ''
            reply=$(head -c 6)
            [ "$reply" = "$(printf '\033[3;5R')" ] || exit 42
            i=$((i+1))
            printf '%s\n' "$i" >> "$1"
            printf '\033[4;1HORDERED-OUTPUT'
            sleep .02
        done
    "#,
    );
    argv.push(b"progress-fixture".to_vec());
    argv.push(progress.as_os_str().as_encoded_bytes().to_vec());
    LaunchCommand {
        argv,
        ..Default::default()
    }
}

async fn stall_watchers(runtime: &Path) -> Vec<ControlWire> {
    let mut watchers = Vec::new();
    for _ in 0..PRESSURE_WATCHES {
        let mut watch = ControlWire::connect(runtime, WATCH_CAPABILITY).await;
        watch
            .request("watch", Body::SnapshotWatch(SnapshotWatch::default()))
            .await;
        loop {
            match watch.next().await.body {
                Some(Body::WatchReady(_)) => break,
                Some(Body::SnapshotBegin(_) | Body::SnapshotChunk(_) | Body::SnapshotEnd(_)) => {}
                body => panic!("unexpected watch setup frame {body:?}"),
            }
        }
        watchers.push(watch);
    }
    let mut excess = ControlWire::connect(runtime, WATCH_CAPABILITY).await;
    excess
        .request("watch", Body::SnapshotWatch(SnapshotWatch::default()))
        .await;
    assert!(
        matches!(excess.next().await.body, Some(Body::Error(fault)) if fault.code == "LimitExceeded")
    );
    watchers
}

async fn assert_watch_disconnected(watch: &mut ControlWire) {
    timeout(Duration::from_secs(2), async {
        let mut last_sequence = None;
        loop {
            match watch.reader.next_envelope().await {
                Ok(None) | Err(FrameError::Truncated) => break,
                Ok(Some(frame)) if matches!(&frame.body, Some(Body::SnapshotDelta(_))) => {
                    let sequence = frame.sequence.unwrap();
                    assert!(last_sequence.is_none_or(|previous| sequence == previous + 1));
                    last_sequence = Some(sequence);
                }
                Ok(Some(frame)) if matches!(&frame.body, Some(Body::Error(fault)) if fault.code == "ResyncRequired") => {
                    assert!(watch.reader.next_envelope().await.unwrap().is_none());
                    break;
                }
                result => panic!("unexpected stalled watch result {result:?}"),
            }
        }
        assert!(last_sequence.is_some(), "watch closed before receiving any deltas");
    }).await.unwrap();
}

fn setup_mock_claude_launcher_plugin(fixture: &Path, runtime: &Path) -> (PathBuf, PathBuf) {
    let plugins_dir = fixture.join("plugins");
    let plugin_dir = plugins_dir.join("test-launcher");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    let token_file = runtime
        .join("plugin-data")
        .join("test.claude-launcher")
        .join("token");
    let script = plugin_dir.join("run.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\nprintf '%s' \"$CORVID_PLUGIN_AUTH_TOKEN\" > \"$CORVID_PLUGIN_DATA_DIR/token\"\nexec sleep 60\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        plugin_dir.join("plugin.json"),
        r#"{
  "schema_version": 1,
  "id": "test.claude-launcher",
  "name": "Test Claude Launcher",
  "version": "0.1.0",
  "publisher": "corvid-test",
  "kind": ["background-service"],
  "scope": ["local", "remote"],
  "min_corvid_version": "0.14.0",
  "entrypoint": { "unix": "run.sh" },
  "permissions": ["ui.commands", "action.launch_pane"]
}"#,
    )
    .unwrap();
    (plugins_dir, token_file)
}

fn spawn_mock_claude_launcher(
    runtime: &Path,
    token_file: &Path,
) -> compio::runtime::JoinHandle<()> {
    let ext_dir = runtime.join("ext");
    let token_file = token_file.to_path_buf();
    compio::runtime::spawn(async move {
        use corvid_protocol::local::{LocalRole, connect_runtime};
        use corvid_protocol::wire::{
            LaunchPluginPane, PluginCommandContribution, PluginLaunchTarget, Pong, RegisterPlugin,
            RegisterPluginCommands,
        };

        let mut auth_token = None;
        for _ in 0..80 {
            if let Ok(token) = std::fs::read_to_string(&token_file)
                && !token.is_empty()
            {
                auth_token = Some(token);
                break;
            }
            sleep(Duration::from_millis(25)).await;
        }
        let Some(auth_token) = auth_token else {
            return;
        };

        let stream = connect_runtime(&ext_dir, LocalRole::Extension)
            .await
            .expect("connect mock launcher extension");
        let (read, write) = stream.split();
        let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
            .await
            .unwrap();
        let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
            .await
            .unwrap();

        let greeting = hello(
            "hello-mock-launcher".into(),
            Some("test.claude-launcher".into()),
            vec![corvid_protocol::EXTENSION_HOST_CAPABILITY.into()],
        );
        writer.envelope(&greeting).await.unwrap();
        let reply = reader.next_envelope().await.unwrap().expect("hello reply");
        let session = check_hello_result(&greeting, &reply, PeerRole::Extension).unwrap();

        writer
            .envelope(&session.envelope(
                Some("reg-mock-launcher".into()),
                Body::RegisterPlugin(RegisterPlugin {
                    plugin_id: "test.claude-launcher".into(),
                    plugin_version: "0.1.0".into(),
                    requested_permissions: vec!["ui.commands".into(), "action.launch_pane".into()],
                    auth_token: Some(auth_token),
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            reader.next_envelope().await.unwrap().and_then(|e| e.body),
            Some(Body::PluginRegistered(_))
        ));

        writer
            .envelope(&session.envelope(
                Some("reg-mock-cmds".into()),
                Body::RegisterPluginCommands(RegisterPluginCommands {
                    plugin_id: "test.claude-launcher".into(),
                    commands: vec![PluginCommandContribution {
                        id: "launch-claude".into(),
                        title: "Launch Claude Code".into(),
                        action_id: Some("launch-claude".into()),
                    }],
                }),
            ))
            .await
            .unwrap();
        assert!(matches!(
            reader.next_envelope().await.unwrap().and_then(|e| e.body),
            Some(Body::Pong(_))
        ));

        while let Ok(Some(env)) = reader.next_envelope().await {
            match env.body {
                Some(Body::InvokePluginAction(action)) => {
                    assert_eq!(action.action_id, "launch-claude");
                    if writer
                        .envelope(&session.envelope(env.request_id, Body::Pong(Pong {})))
                        .await
                        .is_err()
                    {
                        break;
                    }
                    if writer
                        .envelope(&session.envelope(
                            Some("launch-claude-pane".into()),
                            Body::LaunchPluginPane(LaunchPluginPane {
                                plugin_id: "test.claude-launcher".into(),
                                label: "Claude Code".into(),
                                argv: vec!["claude".into()],
                                target: PluginLaunchTarget::NewTab as i32,
                                host_id: None,
                                workspace_id: None,
                            }),
                        ))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Some(Body::Ping(_)) => {
                    if writer
                        .envelope(&session.envelope(env.request_id, Body::Pong(Pong {})))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Some(_) => {}
                None => break,
            }
        }
    })
}

async fn launch_from_command_palette(
    tui: &mut Tui,
    output: &mut Vec<u8>,
    command_label: &str,
) -> ViewSelection {
    let mut seq = 1u64;
    for attempt in 0..40 {
        output.clear();
        tui.input(tui.route.clone(), seq, &[corvid_core::KEY_LEADER])
            .await;
        seq += 1;
        tui.input(tui.route.clone(), seq, b"?").await;
        seq += 1;
        wait_for_text(tui, output, "Command Palette").await;
        if String::from_utf8_lossy(output).contains(command_label) {
            tui.input(tui.route.clone(), seq, command_label.as_bytes())
                .await;
            seq += 1;
            tui.input(tui.route.clone(), seq, b"\r").await;
            let Body::ViewChanged(view) = tui.next_body(output).await else {
                panic!("expected ViewChanged from Command Palette '{command_label}'");
            };
            tui.selection = view.selection.unwrap();
            tui.route = view.route_token.unwrap();
            return tui.selection.clone();
        }
        tui.input(tui.route.clone(), seq, b"\x1b").await;
        seq += 1;
        assert!(
            attempt < 39,
            "timed out waiting for '{command_label}' in Command Palette"
        );
        sleep(Duration::from_millis(100)).await;
    }
    unreachable!()
}

#[compio::test]
async fn agent_launcher_focuses_new_tab_and_rolls_back_failed_launch() {
    let fixture = fixture_directory().unwrap();
    let runtime = fixture.path().join("run");
    let bin = fixture.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let provider = bin.join("claude");
    std::fs::write(
        &provider,
        "#!/bin/sh\nprintf '\\033]7501;state=idle:app=claude\\007READY-claude\\n'\nIFS= read -r _\n",
    )
    .unwrap();
    std::fs::set_permissions(&provider, std::fs::Permissions::from_mode(0o700)).unwrap();

    let (plugins_dir, token_file) = setup_mock_claude_launcher_plugin(fixture.path(), &runtime);
    let mut daemon_command = command(&runtime);
    daemon_command
        .env("HOME", fixture.path())
        .env("CORVID_PLUGINS_DIR", &plugins_dir)
        .env(
            "PATH",
            std::env::join_paths([&bin, Path::new("/usr/bin"), Path::new("/bin")]).unwrap(),
        )
        .env("SHELL", "/bin/sh")
        .env("CORVID_FIXTURE_BINARY", env!("CARGO_BIN_EXE_corvid"));
    let _daemon = start_daemon(daemon_command, &runtime, &fixture.path().join("state")).await;
    let _launcher = spawn_mock_claude_launcher(&runtime, &token_file);

    timeout(WAIT, async {
        // 1. Desktop CreateView path focuses the newly created agent tab.
        let mut tui = Tui::attach_target(
            &runtime,
            Attach {
                launch: Some(LaunchCommand::default()),
                terminal_capabilities: [
                    WORKSPACE_UI_CAPABILITY,
                    "tabs.v1",
                    CREATE_VIEW_CAPABILITY,
                    corvid_protocol::CREATE_VIEW_LAUNCH_CAPABILITY,
                ]
                .map(str::to_owned)
                .to_vec(),
                ..Default::default()
            },
        )
        .await;
        let original = tui.selection.clone();
        let mut output = Vec::new();
        tui.send(Body::CreateView(CreateView {
            expected_view_revision: Some(tui.route.view_revision),
            target: Some(Target::TabLabel(String::new())),
            launch: Some(LaunchCommand {
                argv: vec![b"claude".to_vec()],
                ..Default::default()
            }),
            plugin_pane: None,
            split_before: false,
        }))
        .await;
        let Body::ViewChanged(view) = tui.next_body(&mut output).await else {
            panic!("expected ViewChanged for launched agent tab");
        };
        tui.selection = view.selection.unwrap();
        tui.route = view.route_token.unwrap();
        assert_eq!(tui.selection.workspace_id, original.workspace_id);
        assert_ne!(tui.selection.tab_id, original.tab_id);
        assert_ne!(tui.selection.pane_id, original.pane_id);
        wait_for_text(&mut tui, &mut output, "READY-claude").await;
        let launched = wait_for_terminal(&runtime, &tui.route.terminal_id, |t| {
            t.program_status.is_some()
        })
        .await;
        assert_eq!(launched.location, Some(tui.selection.clone()));

        // 2. TUI Command Palette ("Launch Claude Code") focuses a new agent tab through corvid.ai-agents.
        let after_create = tui.selection.clone();
        launch_from_command_palette(&mut tui, &mut output, "Launch Claude Code").await;
        assert_ne!(tui.selection.tab_id, after_create.tab_id);
        wait_for_text(&mut tui, &mut output, "READY-claude").await;
        let modal_launched = wait_for_terminal(&runtime, &tui.route.terminal_id, |t| {
            t.program_status.is_some()
        })
        .await;
        assert_eq!(modal_launched.location, Some(tui.selection.clone()));
    })
    .await
    .unwrap();

    // 3. Failed launch rolls back the newly created tab and leaves the original tab usable.
    let missing_fixture = fixture_directory().unwrap();
    let missing_runtime = missing_fixture.path().join("run");
    let empty_bin = missing_fixture.path().join("empty-bin");
    std::fs::create_dir_all(&empty_bin).unwrap();
    let mut missing_daemon = command(&missing_runtime);
    missing_daemon
        .env("HOME", missing_fixture.path())
        .env("PATH", &empty_bin)
        .env("SHELL", "/bin/sh");
    let _missing = start_daemon(
        missing_daemon,
        &missing_runtime,
        &missing_fixture.path().join("state"),
    )
    .await;

    timeout(WAIT, async {
        let mut tui = Tui::attach_command(&missing_runtime, Some(LaunchCommand::default())).await;
        let mut output = Vec::new();
        tui.send(Body::CreateView(CreateView {
            expected_view_revision: Some(tui.route.view_revision),
            target: Some(Target::TabLabel(String::new())),
            launch: Some(LaunchCommand {
                argv: vec![b"claude".to_vec()],
                ..Default::default()
            }),
            plugin_pane: None,
            split_before: false,
        }))
        .await;
        let Body::Error(fault) = tui.next_body(&mut output).await else {
            panic!("expected TerminalStartFailed error");
        };
        assert_eq!(fault.code, "TerminalStartFailed");
        assert!(
            fault.message.contains("claude"),
            "unexpected fault message: {}",
            fault.message
        );

        let mut control = ControlWire::connect(&missing_runtime, SNAPSHOT_CAPABILITY).await;
        control
            .request("snapshot", Body::GetSnapshot(GetSnapshot::default()))
            .await;
        let Some(Body::SnapshotBegin(begin)) = control.next().await.body else {
            panic!("missing snapshot begin");
        };
        let mut tab_count = 0;
        for _ in 0..begin.chunks {
            let Some(Body::SnapshotChunk(chunk)) = control.next().await.body else {
                panic!("missing snapshot chunk");
            };
            for entity in chunk.entities {
                if let Some(EntityBody::Workspace(workspace)) = entity.body {
                    tab_count += workspace.tabs.len();
                }
            }
        }
        assert_eq!(tab_count, 1, "failed launch should roll back the new tab");

        tui.input(tui.route.clone(), 1, b"printf '%s\\n' STILL-USABLE\n")
            .await;
        wait_for_text(&mut tui, &mut output, "STILL-USABLE").await;
    })
    .await
    .unwrap();
}

#[compio::test]
async fn agent_launcher_resolves_home_local_bin_and_propagates_shell_env() {
    let fixture = fixture_directory().unwrap();
    let runtime = fixture.path().join("run");
    let local_bin = fixture.path().join(".local/bin");
    std::fs::create_dir_all(&local_bin).unwrap();

    let claude = local_bin.join("claude");
    std::fs::write(
        &claude,
        "#!/bin/sh\n\
         printf 'ENV=%s\\n' \"$TEST_SHELL_ENV\"\n\
         case \":$PATH:\" in\n\
           *:/custom/shell/bin:*) printf 'SHELL_PATH=yes\\n' ;;\n\
           *) printf 'SHELL_PATH=no\\n' ;;\n\
         esac\n\
         printf '\\033]7501;state=idle:app=claude\\007READY-home-claude\\n'\n\
         IFS= read -r _\n",
    )
    .unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o700)).unwrap();

    let mock_shell = fixture.path().join("mock-shell.sh");
    std::fs::write(
        &mock_shell,
        "#!/bin/sh\n\
         if [ \"$1\" = \"-lc\" ]; then\n\
           printf '\\n__CORVID_ENV_START__\\n'\n\
           printf 'PATH=/custom/shell/bin:/usr/bin\\n'\n\
           printf 'TEST_SHELL_ENV=from-shell\\n'\n\
           printf '__CORVID_ENV_END__\\n'\n\
           exit 0\n\
         fi\n\
         exec /bin/sh \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&mock_shell, std::fs::Permissions::from_mode(0o700)).unwrap();

    let (plugins_dir, token_file) = setup_mock_claude_launcher_plugin(fixture.path(), &runtime);
    let mut daemon_command = command(&runtime);
    daemon_command
        .env("HOME", fixture.path())
        .env("CORVID_PLUGINS_DIR", &plugins_dir)
        .env("PATH", "/usr/bin:/bin")
        .env("SHELL", &mock_shell);
    let _daemon = start_daemon(daemon_command, &runtime, &fixture.path().join("state")).await;
    let _launcher = spawn_mock_claude_launcher(&runtime, &token_file);

    timeout(WAIT, async {
        let mut tui = Tui::attach_target(
            &runtime,
            Attach {
                launch: Some(LaunchCommand::default()),
                terminal_capabilities: [WORKSPACE_UI_CAPABILITY, "tabs.v1", CREATE_VIEW_CAPABILITY]
                    .map(str::to_owned)
                    .to_vec(),
                ..Default::default()
            },
        )
        .await;
        let original = tui.selection.clone();
        let mut output = Vec::new();
        launch_from_command_palette(&mut tui, &mut output, "Launch Claude Code").await;
        assert_ne!(tui.selection.tab_id, original.tab_id);
        wait_for_text(&mut tui, &mut output, "ENV=from-shell").await;
        wait_for_text(&mut tui, &mut output, "SHELL_PATH=yes").await;
        wait_for_text(&mut tui, &mut output, "READY-home-claude").await;
    })
    .await
    .unwrap();
}

#[compio::test]
async fn create_view_launch_runs_with_shell_env_and_syncs_osc_title() {
    let fixture = fixture_directory().unwrap();
    let runtime = fixture.path().join("run");
    let local_bin = fixture.path().join(".local/bin");
    std::fs::create_dir_all(&local_bin).unwrap();

    let tool = local_bin.join("custom-tool");
    std::fs::write(
        &tool,
        "#!/bin/sh\n\
         printf 'ENV=%s ARG=%s\\n' \"$TEST_SHELL_ENV\" \"$1\"\n\
         printf '\\033]0;Generic Launch Title\\007READY-custom-tool\\n'\n\
         IFS= read -r _\n",
    )
    .unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o700)).unwrap();

    let mock_shell = fixture.path().join("mock-shell.sh");
    std::fs::write(
        &mock_shell,
        "#!/bin/sh\n\
         if [ \"$1\" = \"-lc\" ]; then\n\
           printf '\\n__CORVID_ENV_START__\\n'\n\
           printf 'PATH=/custom/shell/bin:/usr/bin\\n'\n\
           printf 'TEST_SHELL_ENV=from-shell\\n'\n\
           printf '__CORVID_ENV_END__\\n'\n\
           exit 0\n\
         fi\n\
         exec /bin/sh \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&mock_shell, std::fs::Permissions::from_mode(0o700)).unwrap();

    let mut daemon_command = command(&runtime);
    daemon_command
        .env("HOME", fixture.path())
        .env("PATH", "/usr/bin:/bin")
        .env("SHELL", &mock_shell);
    let _daemon = start_daemon(daemon_command, &runtime, &fixture.path().join("state")).await;

    timeout(WAIT, async {
        let mut tui = Tui::attach_target(
            &runtime,
            Attach {
                launch: Some(LaunchCommand::default()),
                terminal_capabilities: [
                    WORKSPACE_UI_CAPABILITY,
                    "tabs.v1",
                    CREATE_VIEW_CAPABILITY,
                    corvid_protocol::CREATE_VIEW_LAUNCH_CAPABILITY,
                ]
                .map(str::to_owned)
                .to_vec(),
                ..Default::default()
            },
        )
        .await;
        let mut output = Vec::new();
        tui.send(Body::CreateView(CreateView {
            expected_view_revision: Some(tui.route.view_revision),
            target: Some(Target::TabLabel(String::new())),
            launch: Some(LaunchCommand {
                argv: vec![b"custom-tool".to_vec(), b"--flag".to_vec()],
                cwd: None,
            }),
            plugin_pane: None,
            split_before: false,
        }))
        .await;
        let Body::ViewChanged(view) = tui.next_body(&mut output).await else {
            panic!("expected ViewChanged for CreateView.launch");
        };
        let selection = view.selection.unwrap();
        let route = view.route_token.unwrap();
        tui.selection = selection.clone();
        tui.route = route.clone();
        wait_for_text(&mut tui, &mut output, "ENV=from-shell ARG=--flag").await;
        wait_for_text(&mut tui, &mut output, "READY-custom-tool").await;

        let mut control = ControlWire::connect(&runtime, SNAPSHOT_CAPABILITY).await;
        let mut step = 0_u64;
        loop {
            step += 1;
            control
                .request(
                    &format!("snapshot-{step}"),
                    Body::GetSnapshot(GetSnapshot::default()),
                )
                .await;
            let Some(Body::SnapshotBegin(begin)) = control.next().await.body else {
                panic!("missing snapshot begin");
            };
            let mut entities = Vec::new();
            for _ in 0..begin.chunks {
                let Some(Body::SnapshotChunk(chunk)) = control.next().await.body else {
                    panic!("missing snapshot chunk");
                };
                entities.extend(chunk.entities);
            }
            let Some(Body::SnapshotEnd(_)) = control.next().await.body else {
                panic!("missing snapshot end");
            };
            let tab = entities
                .iter()
                .filter_map(|entity| match &entity.body {
                    Some(EntityBody::Workspace(workspace)) => workspace
                        .tabs
                        .iter()
                        .find(|tab| tab.tab_id == selection.tab_id),
                    _ => None,
                })
                .next()
                .expect("created tab in snapshot");
            if tab.label == "Generic Launch Title" {
                assert_eq!(tab.manual_name, None);
                break;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
}

async fn wait_for_tab_count(runtime: &Path, expected_tabs: usize, expected_terminals: usize) {
    loop {
        let snapshot = corvid_client::snapshot(runtime).await.unwrap();
        let mut tabs = 0usize;
        let mut terminals = 0usize;
        for entity in snapshot.snapshot().entities() {
            match &entity.body {
                Some(EntityBody::Workspace(workspace)) => tabs += workspace.tabs.len(),
                Some(EntityBody::Terminal(_)) => terminals += 1,
                _ => {}
            }
        }
        if tabs == expected_tabs && terminals == expected_terminals {
            return;
        }
        sleep(Duration::from_millis(25)).await;
    }
}

fn workspace_tabs_include(
    snapshot: &corvid_protocol::snapshot::SynchronizedSnapshot,
    tab_id: &str,
) -> bool {
    snapshot.snapshot().entities().any(|entity| {
        matches!(
            &entity.body,
            Some(EntityBody::Workspace(workspace))
                if workspace.tabs.iter().any(|tab| tab.tab_id == tab_id)
        )
    })
}

fn write_mock_claude(bin: &Path, script: &str) {
    std::fs::create_dir_all(bin).unwrap();
    let claude = bin.join("claude");
    std::fs::write(&claude, script).unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o700)).unwrap();
}

async fn step<T>(label: &str, future: impl std::future::Future<Output = T>) -> T {
    timeout(Duration::from_secs(4), Box::pin(future))
        .await
        .unwrap_or_else(|_| panic!("timed out during step: {label}"))
}

#[compio::test]
async fn command_palette_and_launch_clean_exit_auto_close_and_switch_back() {
    let fixture = fixture_directory().unwrap();
    let runtime = fixture.path().join("run");
    let bin = fixture.path().join("bin");
    write_mock_claude(
        &bin,
        "#!/bin/sh\nprintf '\\033]7501;state=idle:app=claude\\007READY-claude\\n'\nIFS= read -r _\nexit 0\n",
    );

    let (plugins_dir, token_file) = setup_mock_claude_launcher_plugin(fixture.path(), &runtime);
    let mut daemon_command = command(&runtime);
    daemon_command
        .env("HOME", fixture.path())
        .env("CORVID_PLUGINS_DIR", &plugins_dir)
        .env(
            "PATH",
            std::env::join_paths([&bin, Path::new("/usr/bin"), Path::new("/bin")]).unwrap(),
        )
        .env("SHELL", "/bin/sh")
        .env("CORVID_FIXTURE_BINARY", env!("CARGO_BIN_EXE_corvid"));
    let _daemon = start_daemon(daemon_command, &runtime, &fixture.path().join("state")).await;
    let _launcher = spawn_mock_claude_launcher(&runtime, &token_file);

    timeout(WAIT, async {
        let mut tui = Tui::attach_target(
            &runtime,
            Attach {
                launch: Some(LaunchCommand {
                    argv: shell(
                        "printf 'ORIG_READY\\n'; while IFS= read -r line; do printf 'ORIG=%s\\n' \"$line\"; done",
                    ),
                    ..Default::default()
                }),
                terminal_capabilities: [
                    WORKSPACE_UI_CAPABILITY,
                    "tabs.v1",
                    CREATE_VIEW_CAPABILITY,
                    corvid_protocol::CREATE_VIEW_LAUNCH_CAPABILITY,
                ]
                .map(str::to_owned)
                .to_vec(),
                ..Default::default()
            },
        )
        .await;
        let original = tui.selection.clone();
        let mut output = Vec::new();
        wait_for_text(&mut tui, &mut output, "ORIG_READY").await;

        // 1. Launched pane via CreateView.launch exits 0 -> auto-closes and switches back seamlessly.
        tui.send(Body::CreateView(CreateView {
            expected_view_revision: Some(tui.route.view_revision),
            target: Some(Target::TabLabel(String::new())),
            launch: Some(LaunchCommand {
                argv: vec![b"claude".to_vec()],
                ..Default::default()
            }),
            plugin_pane: None,
            split_before: false,
        }))
        .await;
        let Body::ViewChanged(created_view) = tui.next_body(&mut output).await else {
            panic!("expected ViewChanged for CreateView.launch");
        };
        let created = created_view.selection.unwrap();
        tui.selection = created.clone();
        tui.route = created_view.route_token.unwrap();
        assert_ne!(created.tab_id, original.tab_id);
        wait_for_text(&mut tui, &mut output, "READY-claude").await;

        tui.input(tui.route.clone(), 1, b"\r").await;
        let Body::ViewChanged(returned) = tui.next_body(&mut output).await else {
            panic!("expected seamless ViewChanged back to original tab on clean exit");
        };
        tui.selection = returned.selection.unwrap();
        tui.route = returned.route_token.unwrap();
        assert_eq!(tui.selection, original);
        wait_for_tab_count(&runtime, 1, 1).await;
        assert!(!workspace_tabs_include(
            &corvid_client::snapshot(&runtime).await.unwrap(),
            &created.tab_id,
        ));

        // 2. Launched agent via Command Palette ("Launch Claude Code") exits 0 -> auto-closes and returns.
        output.clear();
        let palette_sel = launch_from_command_palette(&mut tui, &mut output, "Launch Claude Code").await;
        assert_ne!(palette_sel.tab_id, original.tab_id);
        wait_for_text(&mut tui, &mut output, "READY-claude").await;

        tui.input(tui.route.clone(), 1, b"\r").await;
        let Body::ViewChanged(returned_after_palette) = tui.next_body(&mut output).await else {
            panic!("expected ViewChanged back to original tab after Command Palette agent clean exit");
        };
        tui.selection = returned_after_palette.selection.unwrap();
        tui.route = returned_after_palette.route_token.unwrap();
        assert_eq!(tui.selection, original);
        wait_for_tab_count(&runtime, 1, 1).await;

        output.clear();
        tui.input(tui.route.clone(), 1, b"ping\n").await;
        wait_for_text(&mut tui, &mut output, "ORIG=ping").await;
    })
    .await
    .unwrap();
}

#[compio::test]
async fn nonzero_exit_holds_pane_for_inspection_and_closes_explicitly() {
    let fixture = fixture_directory().unwrap();
    let runtime = fixture.path().join("run");
    let bin = fixture.path().join("bin");
    write_mock_claude(
        &bin,
        "#!/bin/sh\nprintf 'ERR_SENTINEL_7\\n'\nprintf '\\033]7501;state=blocked:kind=permission:app=claude\\007ERR_READY\\n'\nIFS= read -r _\nexit 7\n",
    );

    let mut daemon_command = command(&runtime);
    daemon_command
        .env("HOME", fixture.path())
        .env(
            "PATH",
            std::env::join_paths([&bin, Path::new("/usr/bin"), Path::new("/bin")]).unwrap(),
        )
        .env("SHELL", "/bin/sh")
        .env("CORVID_FIXTURE_BINARY", env!("CARGO_BIN_EXE_corvid"));
    let _daemon = start_daemon(daemon_command, &runtime, &fixture.path().join("state")).await;

    timeout(WAIT, async {
        let mut tui = Tui::attach_target(
            &runtime,
            Attach {
                launch: Some(LaunchCommand {
                    argv: shell(
                        "printf 'ORIG_READY\\n'; while IFS= read -r line; do printf 'ORIG=%s\\n' \"$line\"; done",
                    ),
                    ..Default::default()
                }),
                terminal_capabilities: [
                    WORKSPACE_UI_CAPABILITY,
                    "tabs.v1",
                    CREATE_VIEW_CAPABILITY,
                    corvid_protocol::CLOSE_VIEW_CAPABILITY,
                    corvid_protocol::CREATE_VIEW_LAUNCH_CAPABILITY,
                ]
                .map(str::to_owned)
                .to_vec(),
                ..Default::default()
            },
        )
        .await;
        let original = tui.selection.clone();
        let mut output = Vec::new();
        wait_for_text(&mut tui, &mut output, "ORIG_READY").await;

        tui.send(Body::CreateView(CreateView {
            expected_view_revision: Some(tui.route.view_revision),
            target: Some(Target::TabLabel(String::new())),
            launch: Some(LaunchCommand {
                argv: vec![b"claude".to_vec()],
                ..Default::default()
            }),
            plugin_pane: None,
            split_before: false,
        }))
        .await;
        let Body::ViewChanged(created) =
            step("view changed for failing agent", tui.next_body(&mut output)).await
        else {
            panic!("expected ViewChanged for failing agent");
        };
        let failing_sel = created.selection.unwrap();
        tui.selection = failing_sel.clone();
        tui.route = created.route_token.unwrap();
        step("ERR_READY", wait_for_text(&mut tui, &mut output, "ERR_READY")).await;
        step(
            "program_status",
            wait_for_terminal(&runtime, &tui.route.terminal_id, |t| {
                t.program_status.is_some()
            }),
        )
        .await;

        // Trigger abnormal exit 7 -> pane stays held open with status and retired live/attention state.
        tui.input(tui.route.clone(), 1, b"\r").await;
        let exited = step(
            "exit_status",
            wait_for_terminal(&runtime, &tui.route.terminal_id, |t| {
                t.exit_status.is_some()
            }),
        )
        .await;
        assert_eq!(
            exited.exit_status,
            Some(corvid_protocol::wire::TerminalExitStatus {
                exit_code: 7,
                signal: None,
            })
        );
        assert!(exited.program_status.is_none());

        let snapshot = corvid_client::snapshot(&runtime).await.unwrap();
        let projected = corvid_protocol::snapshot::project_snapshot(&snapshot).unwrap();
        let failing_pane_uuid = Uuid::parse_str(&failing_sel.pane_id).unwrap();
        assert!(!projected.terminals[&failing_pane_uuid].is_live);
        step(
            "Exited (7) render",
            wait_for_text(&mut tui, &mut output, "Exited (7)"),
        )
        .await;

        // Held-exited pane tolerates passthrough input and viewport resize without disconnecting or faulting.
        tui.input(tui.route.clone(), 2, b"ignored").await;
        resize(&mut tui).await;
        step("resize ViewChanged", async {
            loop {
                match tui.event(&mut output).await {
                    None => {}
                    Some(Body::ViewChanged(view)) => {
                        tui.route = view.route_token.unwrap();
                        break;
                    }
                    Some(other) => panic!("unexpected event on held exited pane: {other:?}"),
                }
            }
        })
        .await;

        // Scrollback / terminal history remains readable.
        tui.send(Body::ReadTerminalHistory(
            corvid_protocol::wire::ReadTerminalHistory {
                expected_view_revision: Some(tui.route.view_revision),
                shell_only: false,
            },
        ))
        .await;
        let Body::TerminalHistory(history) =
            step("TerminalHistory", tui.next_body(&mut output)).await
        else {
            panic!("expected TerminalHistory for held exited pane");
        };
        assert!(history.lines.join("\n").contains("ERR_SENTINEL_7"));

        // Switching to original tab and back works without reconnecting or losing final output.
        output.clear();
        tui.select(&original).await;
        let Body::ViewChanged(on_orig) =
            step("switch to original", tui.next_body(&mut output)).await
        else {
            panic!("expected ViewChanged to original tab");
        };
        tui.selection = on_orig.selection.unwrap();
        tui.route = on_orig.route_token.unwrap();
        assert_eq!(tui.selection, original);
        tui.input(tui.route.clone(), 1, b"alive\n").await;
        step("ORIG=alive", wait_for_text(&mut tui, &mut output, "ORIG=alive")).await;

        output.clear();
        tui.select(&failing_sel).await;
        let Body::ViewChanged(back_to_failed) =
            step("switch back to failed", tui.next_body(&mut output)).await
        else {
            panic!("expected ViewChanged back to held exited pane");
        };
        tui.selection = back_to_failed.selection.unwrap();
        tui.route = back_to_failed.route_token.unwrap();
        assert_eq!(tui.selection, failing_sel);
        step(
            "ERR_SENTINEL_7 after switch back",
            wait_for_text(&mut tui, &mut output, "ERR_SENTINEL_7"),
        )
        .await;
        step(
            "Exited (7) after switch back",
            wait_for_text(&mut tui, &mut output, "Exited (7)"),
        )
        .await;

        // Explicit close via `Ctrl+] p x` removes the held pane and switches back to original.
        tui.input(tui.route.clone(), 1, &[corvid_core::KEY_LEADER]).await;
        tui.input(tui.route.clone(), 2, b"p").await;
        tui.input(tui.route.clone(), 3, b"x").await;
        let Body::ViewChanged(closed) =
            step("ViewChanged after Ctrl+] p x", tui.next_body(&mut output)).await
        else {
            panic!("expected ViewChanged back to original after explicit close");
        };
        tui.selection = closed.selection.unwrap();
        tui.route = closed.route_token.unwrap();
        assert_eq!(tui.selection, original);
        step("tab count 1 after close", wait_for_tab_count(&runtime, 1, 1)).await;
    })
    .await
    .unwrap();
}

#[compio::test]
async fn shell_clean_exits_close_split_background_and_last_pane() {
    let fixture = fixture_directory().unwrap();
    let runtime = fixture.path().join("run");
    let _daemon = daemon(&runtime, &fixture.path().join("state")).await;
    let bg_flag = fixture.path().join("bg-exit");

    timeout(WAIT, async {
        let mut tui = Tui::attach_target(
            &runtime,
            Attach {
                launch: Some(LaunchCommand {
                    argv: shell("printf 'PANE1_READY\\n'; while IFS= read -r l; do [ \"$l\" = \"EXIT\" ] && exit 0; done"),
                    ..Default::default()
                }),
                terminal_capabilities: [
                    WORKSPACE_UI_CAPABILITY,
                    "tabs.v1",
                    CREATE_VIEW_CAPABILITY,
                    corvid_protocol::CREATE_VIEW_LAUNCH_CAPABILITY,
                ]
                .map(str::to_owned)
                .to_vec(),
                ..Default::default()
            },
        )
        .await;
        let first = tui.selection.clone();
        let mut output = Vec::new();
        wait_for_text(&mut tui, &mut output, "PANE1_READY").await;

        // Split pane inside tab 1.
        tui.send(Body::CreateView(CreateView {
            expected_view_revision: Some(tui.route.view_revision),
            target: Some(Target::SplitAxis(SplitAxis::Vertical as i32)),
            launch: Some(LaunchCommand {
                argv: shell("printf 'SPLIT_READY\\n'; while IFS= read -r l; do [ \"$l\" = \"EXIT\" ] && exit 0; done"),
                ..Default::default()
            }),
            plugin_pane: None,
            split_before: false,
        }))
        .await;
        let Body::ViewChanged(split_view) = tui.next_body(&mut output).await else {
            panic!("expected ViewChanged for split pane");
        };
        let split = split_view.selection.unwrap();
        tui.selection = split.clone();
        tui.route = split_view.route_token.unwrap();
        assert_eq!(split.tab_id, first.tab_id);
        assert_ne!(split.pane_id, first.pane_id);
        wait_for_text(&mut tui, &mut output, "SPLIT_READY").await;

        // Create background tab 2 controlled by flag file, then switch back to `split`.
        tui.send(Body::CreateView(CreateView {
            expected_view_revision: Some(tui.route.view_revision),
            target: Some(Target::TabLabel("bg".into())),
            launch: Some(LaunchCommand {
                argv: shell(&format!(
                    "printf 'BG_READY\\n'; while [ ! -f '{}' ]; do sleep 0.05; done; exit 0",
                    bg_flag.display()
                )),
                ..Default::default()
            }),
            plugin_pane: None,
            split_before: false,
        }))
        .await;
        let Body::ViewChanged(bg_view) = tui.next_body(&mut output).await else {
            panic!("expected ViewChanged for background tab");
        };
        let bg = bg_view.selection.unwrap();
        tui.selection = bg.clone();
        tui.route = bg_view.route_token.unwrap();
        wait_for_text(&mut tui, &mut output, "BG_READY").await;

        tui.select(&split).await;
        let Body::ViewChanged(back_to_split) = tui.next_body(&mut output).await else {
            panic!("expected ViewChanged back to split pane");
        };
        tui.selection = back_to_split.selection.unwrap();
        tui.route = back_to_split.route_token.unwrap();
        assert_eq!(tui.selection, split);

        // Background tab exits cleanly -> layout collapses it automatically without disturbing active focus.
        std::fs::write(&bg_flag, b"go").unwrap();
        wait_for_tab_count(&runtime, 1, 2).await;
        assert!(!workspace_tabs_include(
            &corvid_client::snapshot(&runtime).await.unwrap(),
            &bg.tab_id,
        ));
        assert_eq!(tui.selection, split);

        // Split pane exits cleanly -> switches seamlessly to sibling `first`.
        tui.input(tui.route.clone(), 1, b"EXIT\n").await;
        let Body::ViewChanged(to_sibling) = tui.next_body(&mut output).await else {
            panic!("expected ViewChanged to sibling pane on clean split exit");
        };
        tui.selection = to_sibling.selection.unwrap();
        tui.route = to_sibling.route_token.unwrap();
        assert_eq!(tui.selection, first);
        wait_for_tab_count(&runtime, 1, 1).await;

        // Sole remaining pane exits cleanly -> emits TerminalExited(0) and closes empty layout.
        tui.input(tui.route.clone(), 1, b"EXIT\n").await;
        let Body::TerminalExited(exited) = tui.next_body(&mut output).await else {
            panic!("expected TerminalExited on last pane clean exit");
        };
        assert_eq!(exited.exit_code, 0);
        assert!(exited.signal.is_none());
        while let Some(frame) = tui.reader.next_frame().await.unwrap() {
            assert!(matches!(frame, Frame::Render(_)));
        }

        loop {
            let snapshot = corvid_client::snapshot(&runtime).await.unwrap();
            let terminals = snapshot
                .snapshot()
                .entities()
                .filter(|entity| matches!(entity.body, Some(EntityBody::Terminal(_))))
                .count();
            if terminals == 0 {
                break;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
}

#[compio::test]
async fn daemon_shutdown_preserves_layout_for_restart() {
    let fixture = fixture_directory().unwrap();
    let runtime = fixture.path().join("run");
    let state = fixture.path().join("state");
    let mut first_daemon = daemon(&runtime, &state).await;

    timeout(WAIT, async {
        let mut tui = Tui::attach_target(
            &runtime,
            Attach {
                launch: Some(LaunchCommand {
                    argv: shell("sleep 30"),
                    ..Default::default()
                }),
                terminal_capabilities: [
                    WORKSPACE_UI_CAPABILITY,
                    "tabs.v1",
                    CREATE_VIEW_CAPABILITY,
                    corvid_protocol::CREATE_VIEW_LAUNCH_CAPABILITY,
                ]
                .map(str::to_owned)
                .to_vec(),
                ..Default::default()
            },
        )
        .await;
        let mut output = Vec::new();
        tui.send(Body::CreateView(CreateView {
            expected_view_revision: Some(tui.route.view_revision),
            target: Some(Target::TabLabel("Keep Tab".into())),
            launch: Some(LaunchCommand {
                argv: shell("sleep 30"),
                ..Default::default()
            }),
            plugin_pane: None,
            split_before: false,
        }))
        .await;
        let Body::ViewChanged(_) = tui.next_body(&mut output).await else {
            panic!("expected ViewChanged for second tab");
        };
        wait_for_tab_count(&runtime, 2, 2).await;
    })
    .await
    .unwrap();

    let pid = i32::try_from(first_daemon.id()).unwrap();
    // Cleanly stop the test daemon child so stopped PTYs are NOT treated as runtime exits.
    let signalled = unsafe { nix::libc::kill(pid, nix::libc::SIGTERM) };
    assert_ne!(signalled, -1);
    assert!(
        timeout(WAIT, first_daemon.status())
            .await
            .unwrap()
            .unwrap()
            .success()
    );

    let _restarted = daemon(&runtime, &state).await;
    let snapshot = corvid_client::snapshot(&runtime).await.unwrap();
    let tabs: Vec<String> = snapshot
        .snapshot()
        .entities()
        .filter_map(|entity| match &entity.body {
            Some(EntityBody::Workspace(workspace)) => Some(
                workspace
                    .tabs
                    .iter()
                    .map(|tab| tab.label.clone())
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(
        tabs.len(),
        2,
        "expected layout tabs preserved after daemon shutdown: {tabs:?}"
    );
    assert!(tabs.iter().any(|label| label == "Keep Tab"));
    let live_terminals = snapshot
        .snapshot()
        .entities()
        .filter(|entity| matches!(entity.body, Some(EntityBody::Terminal(_))))
        .count();
    assert_eq!(live_terminals, 0);
}
