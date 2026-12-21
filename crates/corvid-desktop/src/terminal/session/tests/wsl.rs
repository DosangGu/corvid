use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use corvid_async::mpsc;
use corvid_async::time::timeout;
use corvid_client::view_state::ViewStore;
use corvid_client::{
    ControlEndpoint, DaemonInstallation, HostPlatform, RemoteHost, WslDistribution,
};
use corvid_protocol::wire::create_view::Target;
use corvid_protocol::wire::snapshot_entity::Body as EntityBody;
use uuid::Uuid;

use super::super::{AttachTarget, Destination, ParkedConnections, Session, Ui};
use crate::connection::daemon_prompt::Prompt;
use crate::connection::remote_bootstrap;

async fn wait_for(session: &Session, ready: impl Fn(&Ui) -> bool) -> Result<Ui> {
    let mut changes = session.changes();
    timeout(Duration::from_secs(20), async {
        loop {
            let ui = session.ui();
            if ready(&ui) {
                return Ok(ui);
            }
            ensure!(ui.changing || ui.connected, "{}", ui.message);
            changes.changed().await?;
        }
    })
    .await
    .context("waiting for the WSL session")?
}

async fn wait_screen(session: &Session, pane: &str, marker: &str) -> Result<()> {
    let mut changes = session.screen_changes();
    match timeout(Duration::from_secs(15), async {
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
                "waiting for WSL terminal output ({elapsed}): pane={pane}, marker={marker:?}, active_screen_ready={}, screen_present={}, connected={}, changing={}, selected={:?}, message={:?}",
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

async fn install_prompt(
    session: &Session,
    prompts: &mut mpsc::UnboundedReceiver<Prompt>,
) -> Result<Prompt> {
    let prompt = timeout(Duration::from_secs(20), prompts.recv()).await?;
    let Some(prompt) = prompt else {
        let ui = wait_for(session, |ui| !ui.changing).await?;
        bail!("missing install confirmation: {}", ui.message);
    };
    ensure!(
        prompt.action == Some("Install"),
        "unexpected setup operation"
    );
    Ok(prompt)
}

// Run in a disposable WSL profile with a matching daemon bundle beside the test
// executable. CORVID_RUNTIME_DIR and XDG_STATE_HOME must be forwarded via WSLENV.
// The fixture owner removes the Linux test installation and stops its daemon.
#[compio::test]
#[ignore = "requires an isolated WSL profile and a matching Linux daemon bundle"]
async fn wsl_session_installs_and_reconnects_to_the_same_shell() -> Result<()> {
    let runtime = std::env::var("CORVID_RUNTIME_DIR")?;
    ensure!(
        runtime.contains("/corvid-wsl-test-"),
        "use a disposable WSL runtime"
    );
    let distro = WslDistribution::new(std::env::var("CORVID_WSL_TEST_DISTRIBUTION")?)?;
    ensure!(WslDistribution::list().await?.contains(&distro));
    let remote = RemoteHost::Wsl(distro.clone());
    ensure!(remote.probe_platform().await? == HostPlatform::Linux);
    ensure!(
        remote.probe_daemon(HostPlatform::Linux).await?.is_none(),
        "use a profile without Corvid installed"
    );
    let state = tempfile::tempdir()?;
    let start = || {
        Session::start(
            Destination::Wsl(distro.clone()),
            ViewStore::new(state.path().join("desktop/desktop-view")),
            AttachTarget::Default,
            true,
            ParkedConnections::default(),
        )
    };

    let (session, job, mut prompts, _activations) = start()?;
    install_prompt(&session, &mut prompts)
        .await?
        .decision
        .send(false)
        .unwrap();
    job.join();
    assert!(session.ui().message.contains("canceled"));
    ensure!(remote.probe_daemon(HostPlatform::Linux).await?.is_none());

    let (session, mut job, mut prompts, _activations) = start()?;
    let result = verify_live_session(&session, &mut prompts, distro).await;
    job.stop(false);
    job.join();
    result
}

async fn verify_live_session(
    session: &Session,
    prompts: &mut mpsc::UnboundedReceiver<Prompt>,
    distro: WslDistribution,
) -> Result<()> {
    install_prompt(session, prompts)
        .await?
        .decision
        .send(true)
        .unwrap();
    let initial = wait_for(session, |ui| {
        ui.connected && ui.inventory_ready && ui.terminal_id.is_some()
    })
    .await?;
    let selected = initial.selected.clone().context("missing selected pane")?;
    let pane = &selected.pane_id;

    wait_screen(session, pane, "").await?;
    let input = b"CORVID_WSL_PID=$$; CORVID_WSL_VALUE=retained; printf 'WSL_%s\\n' READY\n";
    ensure!(
        session.send(pane, input.to_vec(), false),
        "input was rejected"
    );
    wait_screen(session, pane, "WSL_READY").await?;

    let endpoint = ControlEndpoint::Wsl(distro.clone());
    let before = endpoint.host().await?;
    let remote = RemoteHost::Wsl(distro);
    let platform = HostPlatform::Linux;
    let installed = remote
        .daemon_version(platform, DaemonInstallation::Managed)
        .await?;
    let (binary, digest) = remote_bootstrap::read_bundle(&remote, platform).await?;
    // Restage the matching daemon through the same checked path as Desktop.
    timeout(
        Duration::from_secs(60),
        remote.upgrade_managed_daemon(
            platform,
            env!("CARGO_PKG_VERSION"),
            &binary,
            &digest,
            &installed,
            Some(Uuid::parse_str(&before.host_id)?),
        ),
    )
    .await?
    .context("upgrading the WSL daemon")?;
    let after = endpoint.host().await?;
    assert_eq!(before.host_id, after.host_id);
    assert_ne!(before.server_epoch, after.server_epoch);
    wait_for_reconnect(session, &endpoint, &initial).await?;
    wait_screen(session, pane, "WSL_READY").await?;
    assert_eq!(session.ui().terminal_id, initial.terminal_id);

    let input =
        b"test \"$CORVID_WSL_PID\" = \"$$\" && printf 'WSL_%s_%s\\n' AFTER \"$CORVID_WSL_VALUE\"\n";
    ensure!(
        session.send(pane, input.to_vec(), false),
        "input was rejected"
    );
    wait_screen(session, pane, "WSL_AFTER_retained").await?;
    session.create(Target::TabLabel("WSL test tab".into()));
    let tabs = wait_for(session, |ui| {
        !ui.changing
            && ui
                .selected
                .as_ref()
                .is_some_and(|current| current.tab_id != selected.tab_id)
    })
    .await?;
    session.create(Target::SplitAxis(
        corvid_protocol::wire::SplitAxis::Vertical as i32,
    ));
    wait_for(session, |ui| !ui.changing && ui.selected != tabs.selected).await?;
    session.select(selected.clone(), false);
    wait_for(session, |ui| {
        !ui.changing && ui.selected.as_ref() == Some(&selected)
    })
    .await?;
    wait_screen(session, pane, "WSL_AFTER_retained").await?;

    let version = remote
        .daemon_version(platform, DaemonInstallation::Managed)
        .await?;
    assert_eq!(version, env!("CARGO_PKG_VERSION"));
    println!(
        "Verified WSL discovery, install cancellation, approved install, terminal input, screen, daemon replacement, retained shell, tabs, and split panes."
    );
    Ok(())
}

async fn wait_for_reconnect(
    session: &Session,
    endpoint: &ControlEndpoint,
    initial: &Ui,
) -> Result<()> {
    let host = initial
        .host_id
        .as_deref()
        .context("missing host identity")?;
    timeout(Duration::from_secs(20), async {
        loop {
            let ui = session.ui();
            if ui.connected && ui.inventory_ready {
                let watch = endpoint.watch(&Uuid::new_v4().to_string(), host, || {}).await?;
                let attached = watch.state().snapshot().entities().any(|entity| {
                    matches!(
                        &entity.body,
                        Some(EntityBody::Client(client)) if client.active_terminal() == initial.terminal_id.as_deref()
                    )
                });
                if attached {
                    return Ok::<_, anyhow::Error>(());
                }
            }
            corvid_async::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("Desktop did not reconnect through WSL")?
}
