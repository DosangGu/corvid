#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use std::collections::HashSet;
use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, sync_channel};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use async_process::{Child, Command};
use corvid_async::time::{sleep, timeout};
#[cfg(windows)]
use corvid_async::{Semaphore, SemaphoreGuard};
use corvid_client::view_state::{ViewStore, tui_target};
use corvid_client::{ControlEndpoint, InteractiveConnection};
use corvid_core::layout::{CwdObservation, CwdSource, Layout, Location};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    AgentProvider, AgentRestoreMode, Attach, AttachRole, Attached, LaunchCommand,
    PaneRestoreStatus, RestoreWorkspace, ViewSelection, Viewport,
};
use corvid_protocol::{Frame, PANE_WRITERS_CAPABILITY, RESTORE_AGENTS_CAPABILITY, decode_envelope};
use portable_pty::{Child as PtyChild, CommandBuilder, MasterPty, PtySize, native_pty_system};
use serde_json::{Value, json};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use corvid_protocol::unix::RuntimeDir as StateDirectory;
#[cfg(windows)]
use corvid_protocol::windows::StateDirectory;

const BINARY: &str = env!("CARGO_BIN_EXE_corvid");
const WAIT: Duration = Duration::from_secs(20);
// The client can wait 45 seconds for the daemon's restore result before attaching.
const STARTUP_RESTORE_WAIT: Duration = Duration::from_secs(60);
const RESTORE_DIAGNOSTIC_WAIT: Duration = Duration::from_secs(2);

#[cfg(windows)]
static WINDOWS_RESTORE_FIXTURE: Semaphore = Semaphore::new(1);

struct Fixture {
    _root: tempfile::TempDir,
    root: PathBuf,
    runtime: PathBuf,
    state: PathBuf,
    locations: Vec<Location>,
    #[cfg(windows)]
    _windows_slot: SemaphoreGuard<'static>,
}

impl Fixture {
    async fn new() -> Result<Self> {
        // Each case starts real ConPTY sessions and short-lived hook processes.
        // Avoid competing with the other fixtures for the collector deadline.
        #[cfg(windows)]
        let windows_slot = WINDOWS_RESTORE_FIXTURE.acquire().await;
        let temporary = tempfile::tempdir_in(std::env::home_dir().context("home directory")?)?;
        let root = temporary.path().to_owned();
        let runtime = root.join("run");
        let state = root.join("state");
        let directory = StateDirectory::create_all(&state)?;
        let mut layout = Layout::empty_terminal();
        let first = layout.primary().unwrap();
        let mut locations = vec![first];
        for number in 1..7 {
            locations.push(layout.add_tab(first.workspace, format!("Fixture {number}"))?);
        }
        locations.push(layout.add_workspace("Other workspace".into(), "Shell".into())?);
        for location in &locations {
            layout.record_cwd(
                *location,
                CwdObservation {
                    path: root.as_os_str().as_encoded_bytes().to_vec(),
                    source: CwdSource::LaunchDirectory,
                    observed_unix_ms: 1,
                },
            )?;
        }
        directory.replace_private_file(
            "state.json",
            &serde_json::to_vec(&json!({
                "schema_version": 4, "layout": layout, "history": []
            }))?,
        )?;
        let output = root.join(if cfg!(windows) {
            "claude.exe"
        } else {
            "claude"
        });
        let compiled = std::process::Command::new("rustc")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/resume_agent.rs"))
            .args(["--edition", "2024", "-o"])
            .arg(&output)
            .env(
                "CORVID_FIXTURE_CLAUDE",
                corvid_protocol::collector::CLAUDE_VERSION,
            )
            .env(
                "CORVID_FIXTURE_CODEX",
                corvid_protocol::collector::CODEX_VERSION,
            )
            .output()?;
        ensure!(
            compiled.status.success(),
            "fixture compilation failed: {}",
            String::from_utf8_lossy(&compiled.stderr)
        );
        std::fs::copy(
            &output,
            root.join(if cfg!(windows) { "codex.exe" } else { "codex" }),
        )?;
        Ok(Self {
            _root: temporary,
            root,
            runtime,
            state,
            locations,
            #[cfg(windows)]
            _windows_slot: windows_slot,
        })
    }

    async fn start(&self) -> Result<Child> {
        let mut paths = vec![self.root.clone()];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let mut daemon = Command::new(BINARY)
            .arg("--runtime-dir")
            .arg(&self.runtime)
            .arg("daemon")
            .arg("--state-dir")
            .arg(&self.state)
            .env("PATH", std::env::join_paths(paths)?)
            .env("CORVID_FIXTURE_BINARY", BINARY)
            .kill_on_drop(true)
            .spawn()?;
        timeout(WAIT, async {
            while corvid_client::ping(&self.runtime).await.is_err() {
                ensure!(daemon.try_status()?.is_none(), "fixture daemon exited");
                sleep(Duration::from_millis(25)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        Ok(daemon)
    }

    async fn connection(&self) -> Result<InteractiveConnection> {
        ControlEndpoint::Local(self.runtime.clone())
            .interactive(vec![RESTORE_AGENTS_CAPABILITY.into()])
            .await
    }

    async fn attach(&self, index: usize, launch: Option<LaunchCommand>) -> Result<Attached> {
        let location = self.locations[index];
        let mut connection = self.connection().await?;
        connection
            .send(Body::Attach(Attach {
                workspace_id: Some(location.workspace.to_string()),
                tab_id: Some(location.tab.to_string()),
                pane_id: Some(location.pane.to_string()),
                requested_role: AttachRole::Writer as i32,
                terminal_capabilities: vec!["legacy_vt.v1".into(), PANE_WRITERS_CAPABILITY.into()],
                viewport: Some(Viewport {
                    cols: 100,
                    rows: 30,
                    cell_width_px: None,
                    cell_height_px: None,
                }),
                launch,
                ..Default::default()
            }))
            .await?;
        let Frame::Structured(bytes) = timeout(WAIT, connection.receive()).await?? else {
            anyhow::bail!("expected attached response");
        };
        match decode_envelope(&bytes)?.body {
            Some(Body::Attached(attached)) => Ok(attached),
            other => anyhow::bail!("attach failed: {other:?}"),
        }
    }

    fn stored(&self) -> Result<Value> {
        let directory = StateDirectory::open(&self.state)?;
        Ok(serde_json::from_slice(
            &directory
                .read_private_file("state.json", 16 * 1024 * 1024)?
                .context("state file")?,
        )?)
    }

    fn request(&self, mode: AgentRestoreMode) -> RestoreWorkspace {
        RestoreWorkspace {
            workspace_id: self.locations[0].workspace.to_string(),
            pane_id: None,
            mode: mode as i32,
        }
    }

    async fn wait_for_saved_sessions(&self, sessions: &[&str]) -> Result<()> {
        let result = timeout(WAIT, async {
            loop {
                let stored = self.stored()?;
                if sessions.iter().enumerate().all(|(index, session)| {
                    let pane = self.locations[index].pane.to_string();
                    stored["resumes"][pane]["key"]["provider_session_id"] == *session
                }) {
                    return Ok::<_, anyhow::Error>(());
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        match result {
            Ok(result) => result,
            Err(error) => {
                let diagnostics = self.saved_session_diagnostics(sessions).await;
                Err(error).context(format!("waiting for saved conversations: {diagnostics}"))
            }
        }
    }

    async fn saved_session_diagnostics(&self, sessions: &[&str]) -> String {
        let stored = self.stored();
        let running = timeout(RESTORE_DIAGNOSTIC_WAIT, async {
            corvid_async::join!(
                corvid_client::agents(&self.runtime),
                corvid_client::status(&self.runtime),
            )
        })
        .await;
        let pane_states: Vec<_> = sessions
            .iter()
            .enumerate()
            .map(|(index, session)| {
                let pane = self.locations[index].pane.to_string();
                let saved = stored.as_ref().ok().map(|stored| {
                    let resume = &stored["resumes"][&pane];
                    (
                        resume["key"]["provider_session_id"].as_str(),
                        resume["verified"].as_bool(),
                    )
                });
                let runs: Vec<_> = running
                    .as_ref()
                    .ok()
                    .and_then(|(agents, _)| agents.as_ref().ok())
                    .into_iter()
                    .flat_map(|list| &list.agents)
                    .filter(|agent| {
                        agent
                            .location
                            .as_ref()
                            .is_some_and(|view| view.pane_id == pane)
                    })
                    .map(|agent| {
                        (
                            agent.process(),
                            agent.collection(),
                            agent.provider_session_id.as_deref(),
                        )
                    })
                    .collect();
                let observer = self.observer_diagnostics(session, "startup");
                format!("{session}: saved={saved:?}, runs={runs:?}, observer={observer:?}")
            })
            .collect();
        let status = running.map(|(_, status)| status);
        format!("{}; daemon status: {status:?}", pane_states.join(", "))
    }

    fn observer_diagnostics(&self, session: &str, source: &str) -> Option<String> {
        std::fs::read_to_string(self.root.join(format!("observer-{session}-{source}.txt"))).ok()
    }

    async fn inspect_restore(&self, location: Location) -> Result<String> {
        timeout(RESTORE_DIAGNOSTIC_WAIT, async {
            let mut connection = self.connection().await?;
            let (result, status) = corvid_async::join!(
                connection.restore_workspace(RestoreWorkspace {
                    workspace_id: location.workspace.to_string(),
                    pane_id: Some(location.pane.to_string()),
                    mode: AgentRestoreMode::Inspect as i32,
                }),
                corvid_client::status(&self.runtime),
            );
            let result = result?;
            let pane = result.panes.first().context("missing restore pane")?;
            let collector = status.map(|status| status.collector);
            Ok(format!(
                "status={:?}, error={:?}, terminal={:?}, collector={collector:?}",
                pane.status(),
                pane.error.as_ref().map(|error| &error.code),
                pane.terminal_id
            ))
        })
        .await
        .context("inspecting the restore timed out")?
    }
}

#[compio::test]
async fn restores_exact_pane_conversations_after_loss_and_is_idempotent_across_clients()
-> Result<()> {
    let fixture = Fixture::new().await?;
    let mut daemon = fixture.start().await?;
    let mut old_terminals = HashSet::new();
    for (index, provider, session) in [
        (0, AgentProvider::Claude, "first-a"),
        (1, AgentProvider::Claude, "session-b"),
        (2, AgentProvider::Codex, "session-c"),
    ] {
        let mut argv = vec![b"--fixture-session".to_vec(), session.as_bytes().to_vec()];
        if index == 0 {
            argv.extend([b"--fixture-switch".to_vec(), b"switched-a".to_vec()]);
        }
        let attached = fixture
            .attach(
                index,
                Some(LaunchCommand {
                    argv,
                    agent_provider: Some(provider as i32),
                    ..Default::default()
                }),
            )
            .await?;
        old_terminals.insert(attached.route_token.unwrap().terminal_id);
    }
    fixture
        .wait_for_saved_sessions(&["switched-a", "session-b", "session-c"])
        .await?;
    let before = corvid_client::agents(&fixture.runtime).await?;
    ensure!(
        before.agents.iter().any(|agent| agent.pending_requests > 0),
        "fixture did not create historical input"
    );
    let old_runs: HashSet<_> = before
        .agents
        .iter()
        .map(|agent| agent.agent_run_id.clone())
        .collect();
    let old_epoch = fixture.connection().await?.session().server_epoch.clone();
    daemon.kill()?;
    daemon.status().await?;

    let mut stored = fixture.stored()?;
    ensure!(stored["schema_version"] == 5, "layout was not migrated");
    for (index, session) in [(4, "missing"), (5, "directory-missing"), (6, "mismatch")] {
        let mut saved = stored["resumes"][fixture.locations[0].pane.to_string()].clone();
        saved["key"]["provider_session_id"] = session.into();
        if index == 5 {
            saved["cwd"]["path"] =
                serde_json::to_value(fixture.root.join("absent").as_os_str().as_encoded_bytes())?;
        }
        stored["resumes"][fixture.locations[index].pane.to_string()] = saved;
    }
    StateDirectory::open(&fixture.state)?
        .replace_private_file("state.json", &serde_json::to_vec(&stored)?)?;
    let _restarted = fixture.start().await?;
    let mut first = fixture.connection().await?;
    let mut second = fixture.connection().await?;
    ensure!(
        first.session().server_epoch != old_epoch,
        "daemon epoch was reused"
    );
    let (one, two) = corvid_async::join!(
        first.restore_workspace(fixture.request(AgentRestoreMode::Resume)),
        second.restore_workspace(fixture.request(AgentRestoreMode::Resume)),
    );
    let one = one?;
    let two = two?;
    for result in [&one, &two] {
        ensure!(result.panes.len() == 7, "restore lost panes");
        for (index, pane) in result.panes.iter().enumerate() {
            match index {
                0..=2 => {
                    if !matches!(
                        pane.status(),
                        PaneRestoreStatus::Resumed | PaneRestoreStatus::Existing
                    ) {
                        let collector = corvid_client::status(&fixture.runtime)
                            .await
                            .map(|status| status.collector);
                        anyhow::bail!(
                            "resume failed for pane {index}: {pane:?}; collector: {collector:?}"
                        );
                    }
                    ensure!(
                        !old_terminals.contains(pane.terminal_id.as_ref().unwrap()),
                        "terminal identity reused"
                    );
                }
                3 => ensure!(
                    pane.status() == PaneRestoreStatus::Empty,
                    "shell-only pane launched"
                ),
                _ => ensure!(
                    pane.status() == PaneRestoreStatus::Failed,
                    "invalid session was resumed"
                ),
            }
        }
    }
    let current = corvid_client::agents(&fixture.runtime).await?;
    for (index, expected) in ["switched-a", "session-b", "session-c"]
        .into_iter()
        .enumerate()
    {
        let terminal = one.panes[index].terminal_id.as_ref().unwrap();
        let runs: Vec<_> = current
            .agents
            .iter()
            .filter(|agent| &agent.terminal_id == terminal && agent.terminal_available)
            .collect();
        ensure!(
            runs.len() == 1 && runs[0].provider_session_id.as_deref() == Some(expected),
            "wrong restored conversation"
        );
        ensure!(
            !old_runs.contains(&runs[0].agent_run_id) && runs[0].pending_requests == 0,
            "old run or question reactivated"
        );
    }
    let repeated = fixture
        .connection()
        .await?
        .restore_workspace(fixture.request(AgentRestoreMode::Resume))
        .await?;
    for index in 0..3 {
        ensure!(
            repeated.panes[index].terminal_id == one.panes[index].terminal_id,
            "repeat launched another terminal"
        );
    }
    // Native mismatch must not replace the saved exact session or leave a live terminal.
    let mut retry = fixture.request(AgentRestoreMode::Retry);
    retry.pane_id = Some(fixture.locations[6].pane.to_string());
    let retried = fixture.connection().await?.restore_workspace(retry).await?;
    ensure!(
        retried.panes[0].error.as_ref().unwrap().code == "ResumeSessionMismatch",
        "retry changed the saved target"
    );
    // All failures, including a missing directory, still allow explicit shell recovery.
    for index in 3..7 {
        fixture
            .attach(index, Some(LaunchCommand::default()))
            .await?;
    }
    Ok(())
}

#[compio::test]
async fn tui_startup_resumes_exact_agent_conversations_after_daemon_loss() -> Result<()> {
    let fixture = Fixture::new().await?;
    let mut daemon = fixture.start().await?;
    let agents = [
        (AgentProvider::Claude, "saved-claude"),
        (AgentProvider::Codex, "saved-codex"),
    ];
    for (index, (provider, session)) in agents.into_iter().enumerate() {
        fixture
            .attach(
                index,
                Some(LaunchCommand {
                    argv: vec![b"--fixture-session".to_vec(), session.as_bytes().to_vec()],
                    agent_provider: Some(provider as i32),
                    ..Default::default()
                }),
            )
            .await?;
    }
    fixture
        .wait_for_saved_sessions(&agents.map(|(_, session)| session))
        .await?;
    daemon.kill()?;
    daemon.status().await?;

    if std::env::var_os("CORVID_TEST_DELAY_CLAUDE_RESTORE").is_some() {
        std::fs::write(fixture.root.join("delay-claude-restore"), [])?;
    }
    let _restarted = fixture.start().await?;
    let host = fixture.connection().await?.session().host_id.clone();
    for (index, (provider, session)) in agents.into_iter().enumerate() {
        let location = fixture.locations[index];
        let views = fixture.root.join(format!("views-{index}"));
        if index != 0 {
            let store = ViewStore::new(views.join("tui"));
            let recorder = store.recorder()?;
            recorder.record(
                tui_target(&fixture.runtime)?,
                &host,
                &ViewSelection {
                    workspace_id: location.workspace.to_string(),
                    tab_id: location.tab.to_string(),
                    pane_id: location.pane.to_string(),
                },
            );
            drop(recorder);
        }
        let runtime = fixture.runtime.clone();
        let result = corvid_async::task::spawn_blocking(move || {
            StartupTui::start(&runtime, &views, &[])?
                .wait_for_within(&format!("READY-{session}"), STARTUP_RESTORE_WAIT)
        })
        .await?;
        if let Err(error) = result {
            let restore = fixture
                .inspect_restore(location)
                .await
                .unwrap_or_else(|error| format!("{error:#}"));
            let observer = fixture.observer_diagnostics(session, "resume");
            return Err(error.context(format!(
                "startup restore of {session} in pane {}: {restore}, observer={observer:?}",
                location.pane,
            )));
        }
        let agents = corvid_client::agents(&fixture.runtime).await?;
        ensure!(
            agents.agents.iter().any(|agent| {
                agent.provider == provider as i32
                    && agent.provider_session_id.as_deref() == Some(session)
                    && agent
                        .location
                        .as_ref()
                        .is_some_and(|view| view.pane_id == location.pane.to_string())
                    && agent.terminal_available
            }),
            "TUI startup did not restore {session} in its original pane"
        );
    }
    Ok(())
}

struct StartupTui {
    child: Box<dyn PtyChild + Send + Sync>,
    _master: Box<dyn MasterPty + Send>,
    input: Box<dyn Write + Send>,
    output: Receiver<Vec<u8>>,
    screen: vt100::Parser,
}

impl StartupTui {
    fn start(runtime: &Path, views: &Path, args: &[&str]) -> Result<Self> {
        let pair = native_pty_system().openpty(PtySize {
            rows: 24,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        let mut reader = pair.master.try_clone_reader()?;
        let input = pair.master.take_writer()?;
        let (sender, output) = sync_channel(16);
        std::thread::spawn(move || {
            let mut bytes = [0; 4096];
            while let Ok(size @ 1..) = reader.read(&mut bytes) {
                if sender.send(bytes[..size].to_vec()).is_err() {
                    break;
                }
            }
        });
        let mut command = CommandBuilder::new(BINARY);
        command.arg("--runtime-dir");
        command.arg(runtime);
        for arg in args {
            command.arg(arg);
        }
        command.env("CORVID_AGENT_MONITOR", "0");
        command.env("CORVID_VIEW_STATE_DIR", views);
        let child = pair.slave.spawn_command(command)?;
        drop(pair.slave);
        let tui = Self {
            child,
            _master: pair.master,
            input,
            output,
            screen: vt100::Parser::new(
                NonZeroU16::new(24).unwrap(),
                NonZeroU16::new(100).unwrap(),
                0,
            ),
        };
        #[cfg(windows)]
        let tui = {
            let mut tui = tui;
            tui.wait_for_cursor_query()?;
            tui.input.write_all(b"\x1b[1;1R")?;
            tui.input.flush()?;
            tui
        };
        Ok(tui)
    }

    fn detach(&mut self) -> Result<()> {
        self.input.write_all(b"\x1dd")?;
        self.input.flush()?;
        let deadline = std::time::Instant::now() + WAIT;
        loop {
            if let Some(status) = self.child.try_wait()? {
                ensure!(status.success(), "TUI detach failed with {status}");
                return Ok(());
            }
            ensure!(std::time::Instant::now() < deadline, "TUI did not detach");
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn wait_for(&mut self, marker: &str) -> Result<()> {
        self.wait_for_within(marker, WAIT)
    }

    fn wait_for_within(&mut self, marker: &str, wait: Duration) -> Result<()> {
        let start = std::time::Instant::now();
        let deadline = start + wait;
        while !self.screen.screen().contents().contains(marker) {
            let bytes = self
                .output
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .with_context(|| {
                    format!(
                        "waiting for {marker} after {:?}, screen: {:?}",
                        start.elapsed(),
                        self.screen.screen().contents()
                    )
                })?;
            self.screen.process(&bytes);
        }
        Ok(())
    }

    #[cfg(windows)]
    fn wait_for_cursor_query(&mut self) -> Result<()> {
        let deadline = std::time::Instant::now() + WAIT;
        let mut tail = Vec::new();
        loop {
            let bytes = self
                .output
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))?;
            tail.extend_from_slice(&bytes);
            if tail.windows(4).any(|window| window == b"\x1b[6n") {
                return Ok(());
            }
            tail.drain(..tail.len().saturating_sub(3));
        }
    }
}

#[compio::test]
async fn tui_workspace_attach_restores_its_last_pane_and_honors_explicit_selectors() -> Result<()> {
    let fixture = Fixture::new().await?;
    let _daemon = fixture.start().await?;
    for (index, session) in [
        (0, "first-pane"),
        (1, "remembered-pane"),
        (7, "other-workspace"),
    ] {
        fixture
            .attach(
                index,
                Some(LaunchCommand {
                    argv: vec![b"--fixture-session".to_vec(), session.as_bytes().to_vec()],
                    agent_provider: Some(AgentProvider::Claude as i32),
                    ..Default::default()
                }),
            )
            .await?;
    }

    let views = fixture.root.join("workspace-views");
    let [first, remembered, other] = [0, 1, 7].map(|index| fixture.locations[index]);
    let runtime = fixture.runtime.clone();
    corvid_async::task::spawn_blocking(move || -> Result<()> {
        let attach = |location: Location, exact: bool, session: &str| -> Result<()> {
            let workspace = location.workspace.to_string();
            let tab = location.tab.to_string();
            let pane = location.pane.to_string();
            let mut args = vec!["attach", "--workspace", &workspace];
            if exact {
                args.extend(["--tab", &tab, "--pane", &pane]);
            }
            let mut tui = StartupTui::start(&runtime, &views, &args)?;
            tui.wait_for(&format!("READY-{session}"))?;
            tui.detach()
        };
        attach(remembered, true, "remembered-pane")?;
        attach(other, true, "other-workspace")?;
        attach(remembered, false, "remembered-pane")?;
        attach(first, true, "first-pane")
    })
    .await??;
    Ok(())
}

impl Drop for StartupTui {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
