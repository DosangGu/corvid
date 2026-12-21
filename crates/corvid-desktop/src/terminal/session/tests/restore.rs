use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use corvid_async::time::timeout;
use corvid_client::view_state::ViewStore;
use corvid_protocol::{COMMAND_TIMEOUT, ProtocolFault};

use super::super::*;

#[test]
fn desktop_relaunch_restores_the_same_terminal() -> Result<()> {
    let test = "terminal::session::tests::restore::desktop_relaunch_restores_the_same_terminal";
    if let Some(root) = std::env::var_os("CORVID_DESKTOP_RESTORE_FIXTURE") {
        let phase = std::env::var("CORVID_DESKTOP_RESTORE_PHASE").unwrap_or_default();
        let runtime = compio::runtime::Runtime::new()?;
        return match phase.as_str() {
            "1" => runtime.block_on(run_fixture_phase1(Path::new(&root))),
            "2" => runtime.block_on(run_fixture_phase2(Path::new(&root))),
            other => bail!("unexpected Desktop restore phase {other:?}"),
        };
    }
    let fixture = tempfile::Builder::new()
        .prefix("corvid-desktop-view-test-")
        .tempdir()?;
    for phase in ["1", "2"] {
        run_isolated_subprocess(test, fixture.path(), Some(phase))?;
    }
    Ok(())
}

#[test]
fn resize_does_not_block_navigation_or_drop_pane_split_and_close() -> Result<()> {
    isolated_fixture(
        "terminal::session::tests::restore::resize_does_not_block_navigation_or_drop_pane_split_and_close",
        run_resize_navigation_fixture,
    )
}

// Run the backend in a subprocess so environment overrides never affect other tests.
fn isolated_fixture(test: &str, run: impl AsyncFnOnce(&Path) -> Result<()>) -> Result<()> {
    if let Some(root) = std::env::var_os("CORVID_DESKTOP_RESTORE_FIXTURE") {
        return compio::runtime::Runtime::new()?.block_on(run(Path::new(&root)));
    }
    let fixture = tempfile::Builder::new()
        .prefix("corvid-desktop-view-test-")
        .tempdir()?;
    run_isolated_subprocess(test, fixture.path(), None)
}

fn run_isolated_subprocess(test: &str, root: &Path, phase: Option<&str>) -> Result<()> {
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command
        .args(["--exact", test, "--nocapture"])
        .env("CORVID_DESKTOP_RESTORE_FIXTURE", root)
        .env("CORVID_RUNTIME_DIR", root.join("runtime"));
    if let Some(phase) = phase {
        command.env("CORVID_DESKTOP_RESTORE_PHASE", phase);
    }
    let output = command.output()?;
    ensure!(
        output.status.success(),
        "Desktop fixture failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

async fn run_fixture_phase1(root: &Path) -> Result<()> {
    with_daemon(root, async |runtime| {
        verify_restore(runtime, &root.join("desktop")).await?;
        verify_window_restore(runtime, &root.join("windows")).await
    })
    .await
}

async fn run_fixture_phase2(root: &Path) -> Result<()> {
    with_daemon(root, async |runtime| {
        verify_post_restart_empty_restore(runtime, &root.join("desktop")).await
    })
    .await
}

async fn with_daemon(root: &Path, run: impl AsyncFnOnce(&Path) -> Result<()>) -> Result<()> {
    let runtime = root.join("runtime");
    let state = root.join("daemon");
    let (stop, stopped) = oneshot::channel();
    let server_runtime = runtime.clone();
    let server = corvid_async::task::spawn(async move {
        let shutdown = async {
            let _ = stopped.await;
        };
        #[cfg(windows)]
        {
            corvid_daemon::run(&server_runtime, &state, shutdown).await
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            corvid_daemon::run(&server_runtime, &state, false, shutdown).await
        }
    });
    let mut server = std::pin::pin!(server);
    let mut server_exited = false;
    let result = async {
        let mut ping_loop = std::pin::pin!(timeout(Duration::from_secs(15), async {
            while corvid_client::ping(&runtime).await.is_err() {
                corvid_async::time::sleep(Duration::from_millis(25)).await;
            }
        }));
        corvid_async::select! {
            ready = &mut ping_loop => ready.context("starting the fixture daemon")?,
            exit = &mut server => {
                server_exited = true;
                match exit {
                    Ok(Ok(())) => bail!("fixture daemon exited before becoming ready"),
                    Ok(Err(error)) => return Err(error).context("fixture daemon failed to start"),
                    Err(join_err) => bail!("fixture daemon task panicked: {join_err:?}"),
                }
            }
        }
        run(&runtime).await
    }
    .await;
    if server_exited {
        return result;
    }
    let _ = stop.send(());
    let stopped = timeout(Duration::from_secs(15), server)
        .await
        .context("stopping the fixture daemon");
    result?;
    stopped???;
    Ok(())
}

struct AttachedSession {
    session: Session,
    job: Option<Job>,
}

impl AttachedSession {
    fn start(state: &Path) -> Result<Self> {
        Self::with_store(state, ViewStore::new(state.join("desktop-view")))
    }

    fn with_store(state: &Path, store: ViewStore) -> Result<Self> {
        Self::with_target(state, store, AttachTarget::Default)
    }

    fn with_target(state: &Path, store: ViewStore, target: AttachTarget) -> Result<Self> {
        Self::with_destination(state, store, target, Destination::Local)
    }

    fn with_destination(
        _state: &Path,
        store: ViewStore,
        target: AttachTarget,
        destination: Destination,
    ) -> Result<Self> {
        let (session, job, _prompts, _activations) = Session::start(
            destination,
            store,
            target,
            false,
            ParkedConnections::default(),
        )?;
        Ok(Self {
            session,
            job: Some(job),
        })
    }

    async fn detach(self) -> Result<()> {
        corvid_async::task::spawn_blocking(move || drop(self)).await?;
        Ok(())
    }
}

impl Drop for AttachedSession {
    fn drop(&mut self) {
        if let Some(mut job) = self.job.take() {
            job.stop(false);
            job.join();
        }
    }
}

async fn wait_view(session: &Session, ready: impl Fn(&Ui) -> bool) -> Result<Ui> {
    let mut changes = session.changes();
    match timeout(Duration::from_secs(20), async {
        loop {
            let ui = session.ui();
            if ui.connected && !ui.changing && ui.inventory_ready && ready(&ui) {
                return Ok(ui);
            }
            ensure!(ui.changing || ui.connected, "{}", ui.message);
            changes.changed().await?;
        }
    })
    .await
    {
        Ok(result) => result,
        Err(elapsed) => {
            let (ui, revision) = session.ui_with_revision();
            Err(anyhow::anyhow!(
                "waiting for Desktop view ({elapsed}): connected={}, changing={}, inventory_ready={}, revision={revision}, view_epoch={}, selected={:?}, message={:?}",
                ui.connected,
                ui.changing,
                ui.inventory_ready,
                session.view_epoch(),
                ui.selected,
                ui.message,
            ))
        }
    }
}

async fn wait_screen(session: &Session, pane: &str, marker: &str) -> Result<()> {
    let mut changes = session.screen_changes();
    match timeout(Duration::from_secs(20), async {
        loop {
            if session.active_screen_ready(pane)
                && session.screen(pane, |screen| screen.contents().contains(marker)) == Some(true)
            {
                return Ok(());
            }
            changes.changed().await?;
        }
    })
    .await
    {
        Ok(result) => result,
        Err(elapsed) => {
            let ui = session.ui();
            Err(anyhow::anyhow!(
                "waiting for Desktop terminal output ({elapsed}): pane={pane}, marker={marker:?}, active_screen_ready={}, screen_present={}, connected={}, changing={}, selected={:?}, message={:?}",
                session.active_screen_ready(pane),
                session.screen_snapshot(pane).is_some(),
                ui.connected,
                ui.changing,
                ui.selected,
                ui.message,
            ))
        }
    }
}

async fn wait_disconnected(session: &Session) -> Result<Ui> {
    let mut changes = session.changes();
    timeout(Duration::from_secs(20), async {
        loop {
            let ui = session.ui();
            if !ui.connected && !ui.changing {
                return Ok(ui);
            }
            changes.changed().await?;
        }
    })
    .await
    .context("waiting for Desktop detach")?
}

async fn wait_for_client_release(runtime: &Path) -> Result<()> {
    timeout(COMMAND_TIMEOUT, async {
        loop {
            if corvid_client::clients(runtime).await?.clients.is_empty() {
                return Ok(());
            }
            corvid_async::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .context("waiting for the fixture daemon to release Desktop clients")?
}

async fn verify_restore(runtime: &Path, state: &Path) -> Result<()> {
    let first = AttachedSession::start(state)?;
    let initial = wait_view(&first.session, |_| true).await?.selected.unwrap();
    first
        .session
        .create(Target::WorkspaceLabel("Restore workspace".into()));
    let workspace = wait_view(&first.session, |ui| {
        ui.selected
            .as_ref()
            .is_some_and(|view| view.workspace_id != initial.workspace_id)
    })
    .await?
    .selected
    .unwrap();
    first.session.create(Target::TabLabel("Restore tab".into()));
    let tab = wait_view(&first.session, |ui| {
        ui.selected
            .as_ref()
            .is_some_and(|view| view.tab_id != workspace.tab_id)
    })
    .await?
    .selected
    .unwrap();
    first.session.create(Target::SplitAxis(
        corvid_protocol::wire::SplitAxis::Horizontal as i32,
    ));
    let selected = wait_view(&first.session, |ui| {
        ui.selected
            .as_ref()
            .is_some_and(|view| view.pane_id != tab.pane_id)
    })
    .await?;
    let view = selected.selected.as_ref().unwrap();
    wait_screen(&first.session, &view.pane_id, "").await?;
    #[cfg(windows)]
    let command =
        b"$restoreValue='kept'; [Console]::WriteLine(('DESKTOP_' + $restoreValue))\r".to_vec();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let command = b"restore_value=kept; printf 'DESKTOP_%s\\n' \"$restore_value\"\n".to_vec();
    ensure!(
        first.session.send(&view.pane_id, command, false),
        "input was not accepted"
    );
    wait_screen(&first.session, &view.pane_id, "DESKTOP_kept").await?;
    let endpoint = selected
        .endpoint
        .as_ref()
        .context("missing control endpoint")?;
    let snapshot = endpoint.current_snapshot(None).await?;
    let inventory = Inventory::read(&snapshot);
    ensure!(
        Some(&snapshot.session().host_id) == selected.host_id.as_ref()
            && inventory.live(view)
            && inventory.has_writer(view)
            && inventory.clients.len() == 1,
        "reading the workspace list changed the terminal or its writer"
    );
    let different_host = uuid::Uuid::new_v4().to_string();
    let mismatch = endpoint.current_snapshot(Some(&different_host)).await;
    ensure!(
        mismatch
            .err()
            .and_then(|error| error.downcast::<ProtocolFault>().ok())
            .is_some_and(|fault| fault.code == "HostMismatch"),
        "inventory lookup accepted an unexpected daemon"
    );
    // The test daemon shares this executor. Let it process the detach while
    // the Desktop shutdown waits for the acknowledgement on its own thread.
    first.detach().await?;
    ensure!(
        corvid_client::clients(runtime).await?.clients.is_empty(),
        "Desktop finished detaching before the daemon released its writer"
    );

    let store = ViewStore::new(state.join("desktop-view"));
    let saved = store.last().context("Desktop did not save its view")?;
    ensure!(saved.location.pane.to_string() == view.pane_id);
    ensure!(matches!(
        Destination::from_saved(saved.target)?,
        Destination::Local
    ));
    let second = AttachedSession::start(state)?;
    let restored = wait_view(&second.session, |_| true).await?;
    ensure!(
        restored.selected == selected.selected && restored.terminal_id == selected.terminal_id,
        "Desktop changed the restored selection or terminal"
    );
    wait_screen(&second.session, &view.pane_id, "DESKTOP_kept").await?;
    #[cfg(windows)]
    let command = b"[Console]::WriteLine(('CHECK_' + $restoreValue))\r".to_vec();
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let command = b"printf 'CHECK_%s\\n' \"$restore_value\"\n".to_vec();
    ensure!(second.session.send(&view.pane_id, command, false));
    wait_screen(&second.session, &view.pane_id, "CHECK_kept").await?;
    second.session.select(initial.clone(), false);
    wait_view(&second.session, |ui| ui.selected.as_ref() == Some(&initial)).await?;
    second.detach().await?;
    ensure!(
        store
            .last()
            .context("missing saved view")?
            .location
            .workspace
            .to_string()
            == initial.workspace_id
    );

    let reopened = AttachedSession::with_target(
        state,
        store.clone(),
        AttachTarget::Workspace {
            id: view.workspace_id.clone(),
            host_id: snapshot.session().host_id.clone(),
            new_tab: None,
        },
    )?;
    let restored = wait_view(&reopened.session, |_| true).await?;
    ensure!(
        restored.selected.as_ref() == Some(view) && restored.terminal_id == selected.terminal_id,
        "opening a workspace did not restore its remembered pane"
    );
    wait_screen(&reopened.session, &view.pane_id, "").await?;
    ensure!(
        reopened
            .session
            .send(&view.pane_id, b"exit\r".to_vec(), false)
    );
    let switched = wait_view(&reopened.session, |ui| {
        ui.selected.as_ref() == Some(&tab)
            && ui.inventory.as_ref().is_some_and(|inventory| {
                !inventory.live(view)
                    && !inventory
                        .workspaces
                        .iter()
                        .flat_map(|ws| &ws.tabs)
                        .flat_map(|item| &item.nodes)
                        .any(|node| {
                            matches!(
                                &node.body,
                                Some(corvid_protocol::wire::layout_node_state::Body::PaneId(id))
                                    if id == &view.pane_id
                            )
                        })
            })
    })
    .await?;
    ensure!(
        switched.connected && !switched.changing,
        "clean exit disconnected or left view changing"
    );
    timeout(Duration::from_secs(10), async {
        while !store
            .last()
            .is_some_and(|saved| saved.location.pane.to_string() == tab.pane_id)
        {
            corvid_async::time::sleep(Duration::from_millis(20)).await;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("waiting for Desktop to persist switched surviving tab")??;
    reopened.detach().await?;
    wait_for_client_release(runtime).await?;
    Ok(())
}

async fn verify_post_restart_empty_restore(runtime: &Path, state: &Path) -> Result<()> {
    let store = ViewStore::new(state.join("desktop-view"));
    let saved = store.last().context("missing persisted surviving view")?;
    let view = ViewSelection {
        workspace_id: saved.location.workspace.to_string(),
        tab_id: saved.location.tab.to_string(),
        pane_id: saved.location.pane.to_string(),
    };
    let host_id = corvid_client::host(runtime).await?.host_id;
    let empty = AttachedSession::start(state)?;
    let ui = wait_disconnected(&empty.session).await?;
    ensure!(
        ui.restore_unavailable,
        "restoration unexpectedly opened a new terminal: {}",
        ui.message
    );
    ensure!(
        ui.inventory
            .as_ref()
            .is_some_and(|inventory| !inventory.live(&view)),
        "the ended terminal was restarted"
    );
    ensure!(
        store
            .last()
            .is_some_and(|current| current.location.pane == saved.location.pane),
        "failed restoration overwrote the saved view"
    );
    empty.detach().await?;
    wait_for_client_release(runtime).await?;
    let empty = AttachedSession::with_target(
        state,
        store,
        AttachTarget::RestoreSessions {
            view: view.clone(),
            host_id,
            pane_only: true,
            automatic_epoch: None,
            mode: None,
        },
    )?;
    let ui = wait_disconnected(&empty.session).await?;
    ensure!(ui.restore_supported && ui.selected.as_ref() == Some(&view));
    ensure!(
        ui.restore_results
            .iter()
            .any(|result| result.location.as_ref() == Some(&view)
                && result.status() == corvid_protocol::wire::PaneRestoreStatus::Empty),
        "explicit restore did not preserve the empty shell pane"
    );
    empty.detach().await?;
    Ok(())
}

async fn verify_window_restore(runtime: &Path, state: &Path) -> Result<()> {
    use corvid_client::view_state::windows::WindowRegistry;

    let registry = WindowRegistry::new(state.join("desktop-view"));
    let mut windows = registry.restore()?;
    windows.push(registry.create()?);
    let mut sessions = Vec::new();
    let mut expected = Vec::new();
    for (index, window) in windows.iter().enumerate() {
        let attached = AttachedSession::with_store(state, window.store.clone())?;
        let initial = wait_view(&attached.session, |_| true)
            .await?
            .selected
            .unwrap();
        attached
            .session
            .create(Target::WorkspaceLabel(format!("Window {index}")));
        let selected = wait_view(&attached.session, |ui| {
            ui.selected
                .as_ref()
                .is_some_and(|view| view.workspace_id != initial.workspace_id)
        })
        .await?;
        wait_screen(
            &attached.session,
            &selected.selected.as_ref().unwrap().pane_id,
            "",
        )
        .await?;
        expected.push((selected.selected, selected.terminal_id));
        sessions.push(attached);
    }
    corvid_async::task::spawn_blocking(move || drop(sessions)).await?;
    wait_for_client_release(runtime).await?;
    drop(windows);

    let windows = registry.restore()?;
    ensure!(windows.len() == 2, "missing restored windows");
    let mut sessions = Vec::new();
    for (window, (selection, terminal)) in windows.iter().zip(&expected) {
        let attached = AttachedSession::with_store(state, window.store.clone())?;
        let restored = wait_view(&attached.session, |_| true).await?;
        ensure!(&restored.selected == selection && &restored.terminal_id == terminal);
        sessions.push(attached);
    }

    // A duplicate saved selection must not displace an active restored window.
    let duplicate = AttachedSession::with_store(state, windows[0].store.clone())?;
    let rejected = wait_disconnected(&duplicate.session).await?;
    ensure!(
        rejected.restore_unavailable,
        "occupied restoration did not offer selection"
    );
    ensure!(
        sessions[0].session.ui().connected,
        "restoration displaced the existing writer"
    );
    duplicate.detach().await?;
    let occupied = sessions[0].session.ui();
    let duplicate = AttachedSession::with_target(
        state,
        windows[0].store.clone(),
        AttachTarget::RestoreSessions {
            view: occupied.selected.clone().unwrap(),
            host_id: occupied.host_id.clone().unwrap(),
            pane_only: false,
            automatic_epoch: None,
            mode: None,
        },
    )?;
    let rejected = wait_disconnected(&duplicate.session).await?;
    ensure!(
        rejected.restore_results.iter().any(|result| {
            result.terminal_id == occupied.terminal_id
                && result.status() == corvid_protocol::wire::PaneRestoreStatus::Existing
        }) && sessions[0].session.ui().connected,
        "session restore displaced an existing writer"
    );
    duplicate.detach().await?;
    corvid_async::task::spawn_blocking(move || drop(sessions)).await?;
    wait_for_client_release(runtime).await?;
    let mut windows = windows;
    registry.close(windows.remove(0))?;
    let remaining_id = windows[0].id;
    drop(windows);
    let restored = registry.restore()?;
    ensure!(restored.len() == 1 && restored[0].id == remaining_id);
    Ok(())
}

async fn run_resize_navigation_fixture(root: &Path) -> Result<()> {
    with_daemon(root, async |runtime| {
        verify_resize_and_queued_changes(runtime, &root.join("desktop")).await
    })
    .await
}

async fn verify_resize_and_queued_changes(runtime: &Path, state: &Path) -> Result<()> {
    let attached = AttachedSession::start(state)?;
    let initial = wait_view(&attached.session, |ui| ui.inventory_ready)
        .await?
        .selected
        .unwrap();

    attached.session.create(Target::SplitAxis(
        corvid_protocol::wire::SplitAxis::Vertical as i32,
    ));
    let second = wait_view(&attached.session, |ui| {
        ui.selected
            .as_ref()
            .is_some_and(|view| view.pane_id != initial.pane_id)
    })
    .await?
    .selected
    .unwrap();

    // Pure viewport resize must not mark `ui.changing = true`.
    let mut ui_changes = attached.session.changes();
    let resized_grid = Grid::new(20, 70);
    attached.session.resize(&second.pane_id, resized_grid);
    timeout(Duration::from_secs(10), async {
        loop {
            ensure!(
                !attached.session.ui().changing,
                "viewport resize unexpectedly set ui.changing = true"
            );
            if let Some(screen) = attached.session.screen_snapshot(&second.pane_id)
                && screen.size() == (resized_grid.rows, resized_grid.cols)
            {
                return Ok::<_, anyhow::Error>(());
            }
            corvid_async::select! {
                _ = ui_changes.changed() => {}
                _ = corvid_async::time::sleep(Duration::from_millis(10)) => {}
            }
        }
    })
    .await
    .context("waiting for non-blocking resize")??;

    // Select issued immediately alongside a new resize must not be dropped.
    attached.session.resize(&second.pane_id, Grid::new(22, 74));
    attached.session.select(initial.clone(), false);
    wait_view(&attached.session, |ui| {
        ui.selected.as_ref().is_some_and(|view| view == &initial)
    })
    .await?;

    // Close with expected_view_revision issued immediately alongside a resize must
    // restamp the revision if queued behind ResizeViewport and commit cleanly.
    attached.session.resize(&initial.pane_id, Grid::new(24, 80));
    attached.session.close(CloseView {
        expected_view_revision: Some(attached.session.view_revision()),
        workspace_id: initial.workspace_id.clone(),
        tab_id: Some(initial.tab_id.clone()),
        pane_id: Some(initial.pane_id.clone()),
    });
    wait_view(&attached.session, |ui| {
        ui.selected.as_ref().is_some_and(|view| view == &second)
    })
    .await?;
    ensure!(
        attached.session.ui().connected && !attached.session.ui().changing,
        "expected session connected and settled after queued close"
    );

    // Deterministic post-resize close: capture revision and view_epoch BEFORE resize,
    // wait for the resize to complete, verify view_epoch stayed unchanged, then close
    // using the pre-resize revision.
    attached.session.create(Target::SplitAxis(
        corvid_protocol::wire::SplitAxis::Horizontal as i32,
    ));
    let third = wait_view(&attached.session, |ui| {
        ui.selected
            .as_ref()
            .is_some_and(|view| view.pane_id != second.pane_id)
    })
    .await?
    .selected
    .unwrap();
    let pre_resize_rev = attached.session.view_revision();
    let pre_resize_epoch = attached.session.view_epoch();
    let post_resize_grid = Grid::new(26, 84);
    attached.session.resize(&third.pane_id, post_resize_grid);
    timeout(Duration::from_secs(10), async {
        loop {
            if attached.session.view_revision() > pre_resize_rev
                && attached
                    .session
                    .screen_snapshot(&third.pane_id)
                    .is_some_and(|screen| {
                        screen.size() == (post_resize_grid.rows, post_resize_grid.cols)
                    })
            {
                return Ok::<_, anyhow::Error>(());
            }
            corvid_async::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("waiting for deterministic post-resize revision advance")??;
    ensure!(
        attached.session.view_epoch() == pre_resize_epoch,
        "pure same-pane resize unexpectedly bumped view_epoch"
    );
    attached.session.close(CloseView {
        expected_view_revision: Some(pre_resize_rev),
        workspace_id: third.workspace_id.clone(),
        tab_id: Some(third.tab_id.clone()),
        pane_id: Some(third.pane_id.clone()),
    });
    wait_view(&attached.session, |ui| {
        ui.selected.as_ref().is_some_and(|view| view == &second)
    })
    .await?;

    // Genuinely stale revision from before a pane switch must NOT be restamped.
    attached.session.create(Target::SplitAxis(
        corvid_protocol::wire::SplitAxis::Vertical as i32,
    ));
    let fourth = wait_view(&attached.session, |ui| {
        ui.selected
            .as_ref()
            .is_some_and(|view| view.pane_id != second.pane_id)
    })
    .await?
    .selected
    .unwrap();
    let pre_switch_rev = attached.session.view_revision();
    attached.session.select(second.clone(), false);
    wait_view(&attached.session, |ui| {
        ui.selected.as_ref().is_some_and(|view| view == &second)
    })
    .await?;
    attached.session.close(CloseView {
        expected_view_revision: Some(pre_switch_rev),
        workspace_id: fourth.workspace_id.clone(),
        tab_id: Some(fourth.tab_id.clone()),
        pane_id: Some(fourth.pane_id.clone()),
    });
    let stale_ui = wait_view(&attached.session, |ui| !ui.message.is_empty()).await?;
    ensure!(
        stale_ui.inventory.as_ref().is_some_and(|inv| inv
            .terminals
            .iter()
            .any(|t| t.location.as_ref() == Some(&fourth))),
        "stale expected_view_revision from before pane switch unexpectedly closed pane: {:?}",
        stale_ui.message
    );

    attached.detach().await?;
    wait_for_client_release(runtime).await?;
    Ok(())
}

#[test]
fn clean_exit_of_sole_pane_clears_selected_view_and_inventory() -> Result<()> {
    isolated_fixture(
        "terminal::session::tests::restore::clean_exit_of_sole_pane_clears_selected_view_and_inventory",
        run_sole_pane_clean_exit_fixture,
    )
}

async fn run_sole_pane_clean_exit_fixture(root: &Path) -> Result<()> {
    with_daemon(root, async |runtime| {
        let attached = AttachedSession::start(&root.join("desktop"))?;
        let initial = wait_view(&attached.session, |ui| ui.inventory_ready)
            .await?
            .selected
            .unwrap();
        wait_screen(&attached.session, &initial.pane_id, "").await?;

        ensure!(
            attached
                .session
                .send(&initial.pane_id, b"exit\r".to_vec(), false),
            "sending clean exit to sole daemon pane failed"
        );

        let mut changes = attached.session.changes();
        let exited_ui = timeout(Duration::from_secs(10), async {
            loop {
                let ui = attached.session.ui();
                if !ui.connected && ui.closed_view {
                    return Ok::<_, anyhow::Error>(ui);
                }
                changes.changed().await?;
            }
        })
        .await
        .context("waiting for sole pane clean exit disconnect")??;

        ensure!(!exited_ui.connected);
        ensure!(exited_ui.closed_view);
        ensure!(exited_ui.selected.is_none());
        ensure!(exited_ui.terminal_id.is_none());
        ensure!(exited_ui.inventory.is_none());
        ensure!(!exited_ui.inventory_ready);

        attached.detach().await?;
        wait_for_client_release(runtime).await?;
        Ok(())
    })
    .await
}

#[test]
fn fresh_default_opens_workspace_despite_stale_saved_view() -> Result<()> {
    isolated_fixture(
        "terminal::session::tests::restore::fresh_default_opens_workspace_despite_stale_saved_view",
        run_fresh_default_fixture,
    )
}

async fn run_fresh_default_fixture(root: &Path) -> Result<()> {
    let state = root.join("desktop");
    with_daemon(root, async |runtime| {
        let attached = AttachedSession::start(&state)?;
        let _initial = wait_view(&attached.session, |ui| ui.selected.is_some()).await?;
        attached.detach().await?;
        wait_for_client_release(runtime).await?;
        Ok(())
    })
    .await?;

    with_daemon(root, async |runtime| {
        let store = ViewStore::new(state.join("desktop-view"));
        let attached = AttachedSession::with_target(&state, store, AttachTarget::FreshDefault)?;
        let ui = wait_view(&attached.session, |ui| ui.selected.is_some()).await?;
        ensure!(ui.connected);
        ensure!(!ui.restore_unavailable);
        ensure!(ui.selected.is_some());
        ensure!(
            ui.inventory
                .as_ref()
                .is_some_and(|inventory| !inventory.workspaces.is_empty()),
            "FreshDefault should open a fresh workspace"
        );
        attached.detach().await?;
        wait_for_client_release(runtime).await?;
        Ok(())
    })
    .await
}

#[test]
fn wait_screen_requires_active_screen_ready_beyond_cached_screen() -> Result<()> {
    use corvid_protocol::ansi_screen::Decoder;

    use super::super::state::{Changed, cache_pane_screen};

    let shared = Arc::new(Shared::new(&Destination::Local, session_runtime()?));
    let (actions, _) = mpsc::channel(1);
    let grid = Grid::new(2, 24);
    let (size, _) = watch::channel((0, 0, grid));
    let session = Session {
        shared: Arc::clone(&shared),
        actions,
        size,
    };

    let mut parser = Decoder::new(grid.rows, grid.cols);
    parser.process(b"CACHED_MARKER");
    let screen = Arc::new(parser.screen().clone());
    let cached_screen = Arc::clone(&screen);
    shared.edit(move |state| {
        let ui = Arc::make_mut(&mut state.ui);
        ui.connected = true;
        ui.changing = false;
        ui.selected = Some(ViewSelection {
            pane_id: "pane-a".into(),
            ..Default::default()
        });
        state.active_screen_ready = false;
        cache_pane_screen(state, "pane-a".into(), cached_screen);
        Changed::View
    });

    ensure!(
        session.screen("pane-a", |s| s.contents().contains("CACHED_MARKER")) == Some(true),
        "cached screen should be readable before active_screen_ready"
    );
    ensure!(!session.active_screen_ready("pane-a"));

    compio::runtime::Runtime::new()?.block_on(async {
        ensure!(
            timeout(
                Duration::from_millis(150),
                wait_screen(&session, "pane-a", "CACHED_MARKER"),
            )
            .await
            .is_err(),
            "wait_screen returned early while active_screen_ready was false"
        );

        let publisher = Arc::clone(&shared);
        let live_screen = Arc::clone(&screen);
        let task = compio::runtime::spawn(async move {
            corvid_async::time::sleep(Duration::from_millis(20)).await;
            publisher.publish_active_screen("pane-a".into(), live_screen, Default::default());
        });

        wait_screen(&session, "pane-a", "CACHED_MARKER").await?;
        task.await.unwrap();
        ensure!(session.active_screen_ready("pane-a"));
        Ok(())
    })
}
