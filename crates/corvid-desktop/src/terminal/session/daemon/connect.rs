use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use corvid_async::time::{Instant, timeout};
use corvid_async::{oneshot, watch};
use corvid_client::view_state::{ViewStore, workspace_preference_missed};
use corvid_client::{AttachRecovery, ControlEndpoint, InteractiveConnection, SshRetry};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    Attach, AttachRole, Attached, LaunchCommand, RouteToken, ViewSelection,
};
use corvid_protocol::{
    CLIPBOARD_WRITE_CAPABILITY, COMMAND_TIMEOUT, DEFAULT_SHELL_CAPABILITY, Frame,
    PANE_PREVIEW_CAPABILITY, PLUGIN_PANES_CAPABILITY, ProtocolFault, SESSION_CLIENTS_CAPABILITY,
    WRITER_RESUME_CAPABILITY, decode_envelope,
};
use uuid::Uuid;

use super::super::driver::DriverCapabilities;
use super::super::model::{AttachTarget, Destination, Grid, Inventory};
use super::super::parked::ParkedConnections;
use super::super::state::Shared;
use super::{Requests, run};
use crate::connection::daemon_prompt::Prompts;
use crate::connection::{local_bootstrap, remote_bootstrap};

fn destination_with_cached_endpoint(
    destination: &Destination,
    cached_endpoint: Option<&ControlEndpoint>,
) -> Destination {
    match (destination, cached_endpoint) {
        (Destination::Ssh(dest), Some(ControlEndpoint::Ssh(cached)))
            if dest.as_str() == cached.as_str() =>
        {
            Destination::Ssh(cached.clone())
        }
        #[cfg(windows)]
        (Destination::Wsl(dest), Some(ControlEndpoint::Wsl(cached)))
            if dest.as_str() == cached.as_str() =>
        {
            Destination::Wsl(cached.clone())
        }
        _ => destination.clone(),
    }
}

pub(super) async fn run_reconnecting(
    destination: Destination,
    mut target: AttachTarget,
    mut explicit: bool,
    mut requests: Requests,
    shared: &Arc<Shared>,
) -> Result<String> {
    let ssh = matches!(destination, Destination::Ssh(_));
    let mut reconnecting = matches!(target, AttachTarget::Reconnect { .. });
    let mut retry = reconnecting.then(SshRetry::default);
    if reconnecting {
        let retry_target = target.clone();
        shared.update_ui(move |ui| ui.reconnect_target = Some(retry_target));
    }
    loop {
        let result = {
            let (attached, mut ready) = oneshot::channel();
            requests.attached = Some(attached);
            let attempt = run(
                destination.clone(),
                target.clone(),
                explicit,
                &mut requests,
                shared,
            );
            corvid_async::pin!(attempt);
            if let Some(retry) = &retry {
                corvid_async::select! {
                    biased;
                    result = &mut attempt => result,
                    _ = &mut ready => attempt.await,
                    _ = corvid_async::time::sleep_until(retry.deadline()) => {
                        Err(SshRetry::exhausted().into())
                    }
                }
            } else {
                attempt.await
            }
        };
        let error = match result {
            Ok(message) => return Ok(message),
            Err(error) => error,
        };
        if let Some(offer) = error.downcast_ref::<AttachRecovery>() {
            let ui = &shared.snapshot().ui;
            let endpoint = ui.endpoint.as_ref().context("missing recovery endpoint")?;
            let host = ui.host_id.as_deref().context("missing recovery host")?;
            let epoch = ui.epoch.as_deref().context("missing recovery epoch")?;
            if offer.should_resume() {
                target = AttachTarget::RestoreSessions {
                    view: offer.view.clone(),
                    host_id: host.to_owned(),
                    pane_only: true,
                    automatic_epoch: Some(epoch.to_owned()),
                    mode: None,
                };
                explicit = false;
                requests.terminal = None;
                shared.update_ui(|ui| {
                    ui.connected = false;
                    ui.reconnecting = false;
                    ui.changing = true;
                    ui.message = "Restoring saved session…".into();
                });
                // A restored terminal starts on a new route. Discard requests for the retired writer.
                while requests.actions.try_recv().is_ok() {}
                continue;
            }
            let snapshot = match &retry {
                Some(retry) => corvid_async::time::timeout_at(
                    retry.deadline(),
                    endpoint.view_snapshot(host, epoch),
                )
                .await
                .map_err(|_| SshRetry::exhausted())??,
                None => endpoint.view_snapshot(host, epoch).await?,
            };
            let inventory = Arc::new(Inventory::read(&snapshot));
            let selected = offer.view.clone();
            let restore_results = vec![offer.pane.clone()];
            shared.update_ui(move |ui| {
                ui.inventory = Some(inventory);
                ui.selected = Some(selected);
                ui.restore_results = restore_results;
            });
            return Ok(offer.to_string());
        }
        let snapshot = shared.snapshot();
        let ui = &snapshot.ui;
        let transient = if ssh {
            SshRetry::is_transient(&error)
        } else {
            error
                .downcast_ref::<ProtocolFault>()
                .is_none_or(|fault| matches!(fault.code.as_str(), "Offline" | "DaemonUnavailable"))
        };
        if !transient || (!reconnecting && !ui.connected) {
            return Err(error);
        }
        let Some(selected) = ui.selected.clone() else {
            return Err(error);
        };
        if ssh {
            if ui.connected {
                retry = Some(SshRetry::default());
                target = if let Some(terminal_id) = ui.terminal_id.clone() {
                    AttachTarget::Reconnect {
                        view: selected,
                        host_id: ui.host_id.clone().context("missing reconnect host")?,
                        epoch: ui.epoch.clone().context("missing reconnect epoch")?,
                        terminal_id,
                        writer_resume_token: requests.writer_resume_token,
                        endpoint: ui.endpoint.clone(),
                    }
                } else {
                    AttachTarget::Pane(selected, false)
                };
            } else if let Some(previous) = &ui.reconnect_target {
                target = previous.clone();
            }
        } else {
            target = AttachTarget::Pane(selected, false);
            requests.terminal = ui.terminal_id.clone();
        }
        explicit = false;
        reconnecting = true;
        let retry_target = ssh.then(|| target.clone());
        shared.update_ui(move |ui| {
            ui.connected = false;
            ui.reconnecting = true;
            ui.inventory_ready = false;
            ui.inventory_offline = false;
            ui.changing = ssh;
            ui.reconnect_target = retry_target;
            ui.message = "Reconnecting to the existing Corvid terminal…".into();
        });
        // Disable new input before draining requests for the retired writer.
        while requests.actions.try_recv().is_ok() {}
        if let Some(retry) = &mut retry {
            let Some(next) = retry.next_attempt(&error) else {
                return Err(SshRetry::exhausted().into());
            };
            corvid_async::time::sleep_until(next).await;
            ensure!(Instant::now() < retry.deadline(), SshRetry::exhausted());
        } else {
            corvid_async::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

pub(crate) async fn prepare_destination(
    destination: &Destination,
    explicit: bool,
    expected_host: Option<&str>,
    prompts: &Prompts,
    progress: impl Fn(&str),
) -> Result<(ControlEndpoint, InteractiveConnection)> {
    if let Some(remote) = destination.remote() {
        let (remote, link) =
            remote_bootstrap::connect(remote, explicit, expected_host, prompts, progress).await?;
        Ok((remote.endpoint(), link))
    } else {
        local_bootstrap::connect(explicit, expected_host, prompts, progress).await
    }
}

pub(super) struct AttachedSession {
    pub(super) endpoint: ControlEndpoint,
    pub(super) link: InteractiveConnection,
    pub(super) host: String,
    pub(super) epoch: String,
    pub(super) selected: ViewSelection,
    pub(super) route: corvid_protocol::wire::RouteToken,
    pub(super) grid: Grid,
    pub(super) record_navigation: bool,
}

pub(super) enum AttachOutcome {
    Attached(Box<AttachedSession>),
    Finished(String),
}

fn known_host_for(target: &AttachTarget) -> Option<String> {
    match target {
        AttachTarget::Workspace { host_id, .. }
        | AttachTarget::NewWorkspace { host_id, .. }
        | AttachTarget::Takeover { host_id, .. }
        | AttachTarget::OpenPane { host_id, .. }
        | AttachTarget::Reconnect { host_id, .. }
        | AttachTarget::RestoreSessions { host_id, .. } => Some(host_id.clone()),
        AttachTarget::Restore(saved) => Some(saved.host_id.to_string()),
        AttachTarget::Terminal { run, .. } => Some(run.host_id.clone()),
        _ => None,
    }
}

fn expected_epoch_for(target: &AttachTarget) -> Option<&str> {
    match target {
        AttachTarget::Terminal { run, .. } => Some(run.remote_epoch.as_str()),
        AttachTarget::RestoreSessions {
            automatic_epoch, ..
        } => automatic_epoch.as_deref(),
        _ => None,
    }
}

fn cached_endpoint_for(target: &AttachTarget) -> Option<&corvid_client::ControlEndpoint> {
    match target {
        AttachTarget::Reconnect { endpoint, .. } => endpoint.as_ref(),
        _ => None,
    }
}

fn validate_attached_identity(
    expected_host: Option<&str>,
    expected_epoch: Option<&str>,
    session: &corvid_protocol::Session,
) -> Result<()> {
    ensure!(
        expected_host.is_none_or(|host| host == session.host_id),
        ProtocolFault::new(
            "HostMismatch",
            "the connection points to a different Corvid host"
        )
    );
    ensure!(
        expected_epoch.is_none_or(|epoch| epoch == session.server_epoch),
        ProtocolFault::new(
            "EpochMismatch",
            "The terminal belongs to a previous daemon session."
        )
    );
    Ok(())
}

fn publish_connected_session(
    shared: &Arc<Shared>,
    displayed_host: Option<String>,
    endpoint: &corvid_client::ControlEndpoint,
    session: &corvid_protocol::Session,
) {
    let displayed_epoch = session.server_epoch.clone();
    let displayed_endpoint = endpoint.clone();
    let driver_capabilities = DriverCapabilities::from_daemon_session(
        &session.capabilities,
        AttachRecovery::supported(session),
    );
    let daemon_upgrade_available = match corvid_protocol::evaluate_compatibility(
        env!("CARGO_PKG_VERSION"),
        corvid_protocol::MIN_COMPATIBLE_DAEMON_VERSION,
        session,
    ) {
        corvid_protocol::CompatibilityStatus::CompatibleUpgradeAvailable {
            running_version,
            target_version,
        } => Some((running_version, target_version)),
        _ => None,
    };
    shared.update_ui(move |ui| {
        ui.host_id = displayed_host;
        ui.epoch = Some(displayed_epoch);
        ui.endpoint = Some(displayed_endpoint);
        driver_capabilities.apply_to(ui);
        ui.daemon_upgrade_available = daemon_upgrade_available;
    });
}

async fn resolve_restore_target(
    saved: &corvid_client::view_state::SavedView,
    endpoint: &corvid_client::ControlEndpoint,
    session: &corvid_protocol::Session,
    shared: &Arc<Shared>,
) -> Result<AttachTarget> {
    let snapshot = endpoint
        .view_snapshot(&session.host_id, &session.server_epoch)
        .await?;
    let inventory = Arc::new(Inventory::read(&snapshot));
    shared.update_ui(move |ui| {
        ui.inventory = Some(inventory);
        ui.inventory_ready = true;
    });
    let view = saved.resolve(&snapshot)?;
    let selected = view.clone();
    shared.update_ui(move |ui| ui.selected = Some(selected));
    Ok(AttachTarget::Pane(view, false))
}

#[allow(clippy::too_many_arguments)]
async fn resolve_restore_sessions_target(
    view: &ViewSelection,
    pane_only: bool,
    automatic_epoch: Option<&str>,
    explicit_mode: Option<corvid_protocol::wire::SessionRestoreMode>,
    endpoint: &corvid_client::ControlEndpoint,
    link: &mut InteractiveConnection,
    terminal: &mut Option<String>,
    shared: &Arc<Shared>,
) -> Result<Result<AttachTarget, String>> {
    let view = view.clone();
    let snapshot = endpoint
        .view_snapshot(&link.session().host_id, &link.session().server_epoch)
        .await?;
    let selected = view.clone();
    let inventory = Arc::new(Inventory::read(&snapshot));
    shared.update_ui(move |ui| {
        ui.inventory = Some(inventory);
        ui.inventory_ready = true;
        ui.selected = Some(selected);
        ui.message = "Restoring saved sessions…".into();
    });
    let automatic = automatic_epoch.is_some();
    let mode = explicit_mode.unwrap_or(if automatic {
        corvid_protocol::wire::SessionRestoreMode::Resume
    } else {
        corvid_protocol::wire::SessionRestoreMode::Retry
    });
    let mut result = link
        .restore_workspace(corvid_protocol::wire::RestoreWorkspace {
            workspace_id: view.workspace_id.clone(),
            pane_id: pane_only.then(|| view.pane_id.clone()),
            mode: mode as i32,
        })
        .await?;
    if automatic {
        let pane = result.panes.first().context("missing recovered pane")?;
        if !matches!(
            pane.status(),
            corvid_protocol::wire::PaneRestoreStatus::Resumed
                | corvid_protocol::wire::PaneRestoreStatus::Existing
        ) {
            let message = pane
                .error
                .as_ref()
                .map_or("Could not restore the saved session.", |error| {
                    error.message.as_str()
                })
                .to_owned();
            shared.update_ui(move |ui| ui.restore_results = result.panes);
            return Ok(Err(message));
        }
        *terminal = Some(
            pane.terminal_id
                .clone()
                .context("missing recovered terminal")?,
        );
    } else if pane_only && mode != corvid_protocol::wire::SessionRestoreMode::Inspect {
        result = link
            .restore_workspace(corvid_protocol::wire::RestoreWorkspace {
                workspace_id: view.workspace_id.clone(),
                pane_id: None,
                mode: corvid_protocol::wire::SessionRestoreMode::Inspect as i32,
            })
            .await?;
    }
    let restore_results = result.panes.clone();
    shared.update_ui(move |ui| ui.restore_results = restore_results);
    // A workspace can recover partially. Prefer the requested pane, then a live sibling.
    let restored = result.panes.iter().filter(|pane| {
        matches!(
            pane.status(),
            corvid_protocol::wire::PaneRestoreStatus::Resumed
                | corvid_protocol::wire::PaneRestoreStatus::Existing
        )
    });
    let selected = restored
        .clone()
        .find(|pane| pane.location.as_ref() == Some(&view))
        .or_else(|| (!pane_only).then(|| restored.into_iter().next()).flatten())
        .and_then(|pane| pane.location.clone())
        .unwrap_or(view);
    Ok(Ok(AttachTarget::Pane(selected, false)))
}

#[allow(clippy::too_many_arguments)]
async fn attach_workspace_target(
    id: &str,
    host_id: &str,
    new_tab: Option<&str>,
    destination: &Destination,
    view_store: &ViewStore,
    endpoint: &corvid_client::ControlEndpoint,
    grid: Grid,
    resume: bool,
    link: &mut InteractiveConnection,
) -> Result<corvid_protocol::wire::Attached> {
    ensure!(
        link.session().host_id == host_id,
        "The connection points to a different Corvid host"
    );
    let mut request = Attach {
        workspace_id: Some(id.to_owned()),
        create_tab: new_tab.map(str::to_owned),
        launch: new_tab.map(|_| LaunchCommand::default()),
        ..Default::default()
    };
    if new_tab.is_none() {
        AttachRecovery::request(link.session(), &mut request);
    }
    let epoch = link.session().server_epoch.clone();
    let mut preferred = None;
    if new_tab.is_none()
        && let Some(saved) = view_store.for_workspace(&destination.saved_target(), host_id, id)
        && let Ok(snapshot) = endpoint.view_snapshot(host_id, &epoch).await
    {
        preferred = saved.preferred_live_pane(&snapshot);
    }
    loop {
        let mut attempt = request.clone();
        if let Some(view) = &preferred {
            attempt.tab_id = Some(view.tab_id.clone());
            attempt.pane_id = Some(view.pane_id.clone());
        }
        match attach(link, grid, resume, attempt).await {
            Ok(attached) => {
                ensure!(
                    preferred
                        .as_ref()
                        .is_none_or(|view| attached.selection.as_ref() == Some(view)),
                    "daemon attached to a different pane than requested"
                );
                return Ok(attached);
            }
            Err(error) if preferred.is_some() && workspace_preference_missed(&error) => {
                preferred = None;
            }
            Err(error)
                if new_tab.is_none()
                    && request.launch.is_none()
                    && error
                        .downcast_ref::<ProtocolFault>()
                        .is_some_and(|fault| fault.code == "NoTerminal") =>
            {
                request.launch = Some(LaunchCommand::default());
            }
            Err(error) => return Err(error),
        }
        *link = endpoint.interactive(Vec::new()).await?;
        ensure!(
            link.session().host_id == host_id && link.session().server_epoch == epoch,
            "The Corvid daemon changed while opening the workspace"
        );
    }
}

fn validate_initial_route(
    attached: &corvid_protocol::wire::Attached,
    terminal: Option<&str>,
    target: &AttachTarget,
) -> Result<(RouteToken, ViewSelection)> {
    let route = attached
        .route_token
        .clone()
        .context("missing input route")?;
    ensure!(
        terminal.is_none_or(|id| id == route.terminal_id),
        ProtocolFault::new(
            "TerminalChanged",
            "the previous terminal ended while the daemon was disconnected"
        )
    );
    let selected = attached
        .selection
        .clone()
        .context("missing attached view")?;
    validate_selection(&selected)?;
    let target_matches = match target {
        AttachTarget::Restore(_)
        | AttachTarget::OpenPane { .. }
        | AttachTarget::Direct { .. }
        | AttachTarget::RestoreSessions { .. }
        | AttachTarget::Reconnect { .. } => false,
        AttachTarget::Default
        | AttachTarget::FreshDefault
        | AttachTarget::NewWorkspace { .. }
        | AttachTarget::Terminal { .. } => true,
        AttachTarget::Pane(view, _) | AttachTarget::Takeover { view, .. } => *view == selected,
        AttachTarget::Workspace { id, .. } => *id == selected.workspace_id,
    };
    ensure!(
        route.view_revision == 1
            && route.connection_generation > 0
            && route.connection_generation == attached.connection_generation
            && route.client_id == attached.client_id
            && valid_route(&route)
            && route.writer_lease_generation > 0
            && target_matches,
        "invalid initial daemon route"
    );
    Ok((route, selected))
}

#[allow(clippy::too_many_arguments)]
async fn connect_for_attach(
    destination: &Destination,
    connect_destination: &Destination,
    target: &AttachTarget,
    explicit: bool,
    expected_host: Option<&str>,
    expected_epoch: Option<&str>,
    prompts: &Prompts,
    parked: &ParkedConnections,
    shared: &Arc<Shared>,
) -> Result<(corvid_client::ControlEndpoint, InteractiveConnection)> {
    let progress = |message: &str| {
        let message = message.to_owned();
        shared.update_ui(move |ui| ui.message = message);
    };
    if let Some(connection) = parked
        .take(destination, expected_host, expected_epoch)
        .await
    {
        return Ok(connection);
    }
    if let AttachTarget::NewWorkspace { endpoint, .. } | AttachTarget::Terminal { endpoint, .. } =
        target
    {
        return Ok((endpoint.clone(), endpoint.interactive(Vec::new()).await?));
    }
    prepare_destination(
        connect_destination,
        explicit,
        expected_host,
        prompts,
        progress,
    )
    .await
}

fn rewrite_reconnect_target(
    target: AttachTarget,
    session: &corvid_protocol::Session,
    terminal: &mut Option<String>,
) -> (AttachTarget, Option<Uuid>, bool) {
    match target {
        AttachTarget::Reconnect {
            view,
            epoch,
            terminal_id,
            writer_resume_token,
            ..
        } => {
            *terminal = (epoch == session.server_epoch).then_some(terminal_id);
            let resume_token = if terminal.is_some()
                && session
                    .capabilities
                    .iter()
                    .any(|cap| cap == WRITER_RESUME_CAPABILITY)
            {
                writer_resume_token
            } else {
                None
            };
            let reconnecting = terminal.is_some();
            (AttachTarget::Pane(view, false), resume_token, reconnecting)
        }
        other => (other, None, false),
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_attach_request(
    target: &AttachTarget,
    destination: &Destination,
    view_store: &ViewStore,
    endpoint: &corvid_client::ControlEndpoint,
    grid: Grid,
    resume: bool,
    resume_token: Option<Uuid>,
    terminal: Option<&str>,
    offer_recovery: bool,
    opening_pane: bool,
    link: &mut InteractiveConnection,
) -> Result<corvid_protocol::wire::Attached> {
    match target {
        AttachTarget::Terminal { run, .. } => attach_terminal(link, grid, run).await,
        AttachTarget::Restore(_)
        | AttachTarget::OpenPane { .. }
        | AttachTarget::Reconnect { .. } => {
            unreachable!("pane resolved before attach")
        }
        AttachTarget::RestoreSessions { .. } => {
            unreachable!("session restore resolved before attach")
        }
        AttachTarget::Direct { .. } => unreachable!("direct sessions bypass daemon attach"),
        AttachTarget::NewWorkspace {
            label, directory, ..
        } => {
            attach(
                link,
                grid,
                false,
                Attach {
                    create_workspace: Some(label.clone()),
                    workspace_directory: directory.clone(),
                    launch: Some(LaunchCommand::default()),
                    ..Default::default()
                },
            )
            .await
        }
        AttachTarget::Workspace {
            id,
            host_id,
            new_tab,
        } => {
            attach_workspace_target(
                id,
                host_id,
                new_tab.as_deref(),
                destination,
                view_store,
                endpoint,
                grid,
                resume,
                link,
            )
            .await
        }
        AttachTarget::Takeover {
            view,
            host_id,
            terminal_id,
        } => {
            ensure!(
                link.session().host_id == *host_id,
                "The connection points to a different Corvid host"
            );
            attach(
                link,
                grid,
                resume,
                Attach {
                    workspace_id: Some(view.workspace_id.clone()),
                    tab_id: Some(view.tab_id.clone()),
                    pane_id: Some(view.pane_id.clone()),
                    take_over: true,
                    expected_terminal_id: Some(terminal_id.clone()),
                    ..Default::default()
                },
            )
            .await
        }
        AttachTarget::Pane(view, open) => {
            let mut request = Attach {
                workspace_id: Some(view.workspace_id.clone()),
                tab_id: Some(view.tab_id.clone()),
                pane_id: Some(view.pane_id.clone()),
                launch: open.then(LaunchCommand::default),
                writer_resume_token: resume_token.map(|token| token.as_bytes().to_vec()),
                expected_terminal_id: resume_token.and_then(|_| terminal.map(str::to_owned)),
                ..Default::default()
            };
            if (!open && offer_recovery) || opening_pane {
                AttachRecovery::request(link.session(), &mut request);
            }
            attach(link, grid, resume, request).await
        }
        AttachTarget::Default | AttachTarget::FreshDefault => {
            let mut request = Attach {
                terminal_capabilities: vec![DEFAULT_SHELL_CAPABILITY.into()],
                launch: Some(LaunchCommand::default()),
                ..Default::default()
            };
            AttachRecovery::request(link.session(), &mut request);
            attach(link, grid, resume, request).await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn finalize_attach_target(
    target: AttachTarget,
    endpoint: &corvid_client::ControlEndpoint,
    link: &mut InteractiveConnection,
    terminal: &mut Option<String>,
    shared: &Arc<Shared>,
) -> Result<Result<AttachTarget, String>> {
    let target = match target {
        AttachTarget::OpenPane { view, .. } => AttachTarget::Pane(view, true),
        other => other,
    };
    if let AttachTarget::Restore(saved) = &target {
        return Ok(Ok(resolve_restore_target(
            saved,
            endpoint,
            link.session(),
            shared,
        )
        .await?));
    }
    if let AttachTarget::RestoreSessions {
        view,
        pane_only,
        automatic_epoch,
        mode,
        ..
    } = &target
    {
        return resolve_restore_sessions_target(
            view,
            *pane_only,
            automatic_epoch.as_deref(),
            *mode,
            endpoint,
            link,
            terminal,
            shared,
        )
        .await;
    }
    Ok(Ok(target))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn attach_session(
    destination: &Destination,
    mut target: AttachTarget,
    explicit: bool,
    view_store: &ViewStore,
    sizes: &watch::Receiver<(u64, u64, Grid)>,
    prompts: &Prompts,
    host: &mut Option<String>,
    terminal: &mut Option<String>,
    writer_resume_token: &mut Option<Uuid>,
    parked: &ParkedConnections,
    shared: &Arc<Shared>,
) -> Result<AttachOutcome> {
    let known_host = known_host_for(&target);
    let expected_epoch = expected_epoch_for(&target).map(str::to_owned);
    let connect_destination =
        destination_with_cached_endpoint(destination, cached_endpoint_for(&target));
    let expected_host = host.as_deref().or(known_host.as_deref());
    let (endpoint, mut link) = connect_for_attach(
        destination,
        &connect_destination,
        &target,
        explicit,
        expected_host,
        expected_epoch.as_deref(),
        prompts,
        parked,
        shared,
    )
    .await?;
    validate_attached_identity(expected_host, expected_epoch.as_deref(), link.session())?;
    *host = Some(link.session().host_id.clone());

    let reconnect_attempt = matches!(target, AttachTarget::Reconnect { .. });
    let (next_target, resume_token, reconnecting_terminal) =
        rewrite_reconnect_target(target, link.session(), terminal);
    target = next_target;
    publish_connected_session(shared, host.clone(), &endpoint, link.session());

    let restoring = matches!(target, AttachTarget::Restore(_));
    let is_plugin_target =
        is_plugin_pane_target(&target, shared.snapshot().ui.inventory.as_deref());
    let offer_recovery = !reconnecting_terminal
        && !is_plugin_target
        && !matches!(target, AttachTarget::RestoreSessions { .. });
    let opening_pane = matches!(target, AttachTarget::OpenPane { .. });
    target = match finalize_attach_target(target, &endpoint, &mut link, terminal, shared).await? {
        Ok(resolved) => resolved,
        Err(message) => return Ok(AttachOutcome::Finished(message)),
    };

    let grid = sizes.borrow().2;
    let resume = !is_plugin_target
        && terminal.is_none()
        && !restoring
        && !reconnect_attempt
        && shared.snapshot().ui.restore_results.is_empty();
    let record_navigation = !matches!(target, AttachTarget::Terminal { .. });
    let attached = send_attach_request(
        &target,
        destination,
        view_store,
        &endpoint,
        grid,
        resume,
        resume_token,
        terminal.as_deref(),
        offer_recovery,
        opening_pane,
        &mut link,
    )
    .await?;
    let (route, selected) = validate_initial_route(&attached, terminal.as_deref(), &target)?;
    *writer_resume_token = attached
        .writer_resume_token
        .as_deref()
        .map(Uuid::from_slice)
        .transpose()
        .context("invalid daemon writer resume token")?;

    let host = link.session().host_id.clone();
    let epoch = link.session().server_epoch.clone();
    let driver_capabilities = DriverCapabilities::from_daemon_session(
        &link.session().capabilities,
        AttachRecovery::supported(link.session()),
    );
    shared.update_ui(move |ui| driver_capabilities.apply_to(ui));
    Ok(AttachOutcome::Attached(Box::new(AttachedSession {
        endpoint,
        link,
        host,
        epoch,
        selected,
        route,
        grid,
        record_navigation,
    })))
}

async fn attach_terminal(
    link: &mut InteractiveConnection,
    grid: Grid,
    run: &super::super::focus::FocusRunKey,
) -> Result<Attached> {
    attach(
        link,
        grid,
        false,
        Attach {
            terminal_id: Some(run.terminal_id.clone()),
            ..Default::default()
        },
    )
    .await
}

pub(super) async fn attach(
    link: &mut InteractiveConnection,
    grid: Grid,
    resume: bool,
    mut request: Attach,
) -> Result<Attached> {
    let supports_resume = [
        SESSION_CLIENTS_CAPABILITY,
        corvid_protocol::RESUME_ATTACH_CAPABILITY,
    ]
    .iter()
    .all(|capability| {
        link.session()
            .capabilities
            .iter()
            .any(|name| name == capability)
    });
    let existing = request.create_workspace.is_none()
        && request.create_tab.is_none()
        && (request.launch.is_none()
            || request
                .terminal_capabilities
                .iter()
                .any(|name| name == DEFAULT_SHELL_CAPABILITY));
    request.take_over |= resume && supports_resume && existing;
    request.viewport = Some(grid.wire());
    apply_negotiated_attach_capabilities(&link.session().capabilities, &mut request);
    if request.requested_role == AttachRole::Unspecified as i32 {
        request.requested_role = AttachRole::Writer as i32;
    }
    let recovery_requested = request
        .terminal_capabilities
        .iter()
        .any(|cap| cap == corvid_protocol::ATTACH_RECOVERY_CAPABILITY);
    request
        .terminal_colors
        .get_or_insert_with(|| corvid_protocol::wire::TerminalColors {
            foreground_rgb: Some(corvid_protocol::DEFAULT_TERMINAL_FOREGROUND_RGB),
            background_rgb: Some(corvid_protocol::DEFAULT_TERMINAL_BACKGROUND_RGB),
            ansi_palette: corvid_protocol::DEFAULT_ANSI_PALETTE_16.to_vec(),
            dark_mode: Some(corvid_protocol::terminal_colors_is_dark_rgb(
                corvid_protocol::DEFAULT_TERMINAL_BACKGROUND_RGB,
            )),
            cursor_rgb: None,
            extended_palette: Vec::new(),
        });
    let id = link.send(Body::Attach(request.clone())).await?;
    let reply = timeout(COMMAND_TIMEOUT, link.receive()).await??;
    let (reply_id, reply) = envelope(link, reply)?;
    ensure!(
        reply_id.as_deref() == Some(&id),
        "unexpected attach response ID"
    );
    match reply {
        Body::Attached(attached) => Ok(attached),
        Body::WorkspaceRestored(reply) if recovery_requested => {
            Err(AttachRecovery::from_reply(&request, reply)?.into())
        }
        Body::Error(error) => Err(ProtocolFault::from_wire(&error).into()),
        _ => bail!("unexpected attach response"),
    }
}

pub(in crate::terminal::session) fn envelope(
    link: &InteractiveConnection,
    frame: Frame,
) -> Result<(Option<String>, Body)> {
    let Frame::Structured(payload) = frame else {
        bail!("expected structured daemon reply")
    };
    let message = decode_envelope(&payload)?;
    link.session().validate_scope(&message)?;
    Ok((
        message.request_id,
        message.body.context("missing daemon message")?,
    ))
}

pub(super) fn valid_route(route: &RouteToken) -> bool {
    Uuid::parse_str(&route.client_id).is_ok()
        && (route.terminal_id.is_empty() || Uuid::parse_str(&route.terminal_id).is_ok())
}

pub(super) fn is_plugin_pane_target(target: &AttachTarget, inventory: Option<&Inventory>) -> bool {
    match target {
        AttachTarget::Pane(view, false) => {
            inventory.is_some_and(|inventory| inventory.is_plugin_pane(view))
        }
        _ => false,
    }
}

pub(super) fn validate_selection(view: &ViewSelection) -> Result<()> {
    Uuid::parse_str(&view.workspace_id)?;
    Uuid::parse_str(&view.tab_id)?;
    Uuid::parse_str(&view.pane_id)?;
    Ok(())
}

fn apply_negotiated_attach_capabilities(session_capabilities: &[String], request: &mut Attach) {
    let has = |name: &str| session_capabilities.iter().any(|cap| cap == name);
    request.terminal_capabilities.push("legacy_vt.v1".into());
    for capability in [
        CLIPBOARD_WRITE_CAPABILITY,
        corvid_protocol::TERMINAL_NOTIFICATIONS_CAPABILITY,
        corvid_protocol::TERMINAL_COLORS_SYNC_CAPABILITY,
        corvid_protocol::KITTY_GRAPHICS_CAPABILITY,
        corvid_protocol::KITTY_DND_CAPABILITY,
        corvid_protocol::TERMINAL_HOST_RESTART_CAPABILITY,
    ] {
        if has(capability) {
            request.terminal_capabilities.push(capability.into());
        }
    }
    if request.create_tab.is_some() && has(corvid_protocol::VIEW_TITLES_CAPABILITY) {
        request.create_tab = Some(String::new());
    }
    for capability in [
        PANE_PREVIEW_CAPABILITY,
        WRITER_RESUME_CAPABILITY,
        PLUGIN_PANES_CAPABILITY,
    ] {
        if has(capability) {
            request.terminal_capabilities.push(capability.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_route_accepts_plugin_pane_empty_terminal_id_and_rejects_bad_ids() {
        let client_id = Uuid::new_v4().to_string();
        assert!(valid_route(&RouteToken {
            client_id: client_id.clone(),
            terminal_id: String::new(),
            connection_generation: 1,
            view_revision: 1,
            writer_lease_generation: 1,
        }));
        assert!(valid_route(&RouteToken {
            client_id: client_id.clone(),
            terminal_id: Uuid::new_v4().to_string(),
            connection_generation: 1,
            view_revision: 1,
            writer_lease_generation: 1,
        }));
        assert!(!valid_route(&RouteToken {
            client_id,
            terminal_id: "not-a-uuid".into(),
            connection_generation: 1,
            view_revision: 1,
            writer_lease_generation: 1,
        }));
    }

    #[test]
    fn bootstrap_hello_handshakes_with_v0_23_and_v0_24_daemons() {
        const V0_23_0_TUI_CAPABILITIES: &[&str] = &[
            corvid_protocol::ATTACH_RECOVERY_CAPABILITY,
            corvid_protocol::PROGRAM_RESUME_CAPABILITY,
            corvid_protocol::VIEW_TITLES_CAPABILITY,
            "attach.v1",
            SESSION_CLIENTS_CAPABILITY,
            WRITER_RESUME_CAPABILITY,
            corvid_protocol::GRACEFUL_DETACH_CAPABILITY,
            corvid_protocol::PARK_TERMINAL_CAPABILITY,
            corvid_protocol::RESUME_ATTACH_CAPABILITY,
            "render.v1",
            "ping.v1",
            "paste.v1",
            "tabs.v1",
            "select_view.v1",
            corvid_protocol::CREATE_VIEW_CAPABILITY,
            corvid_protocol::CREATE_VIEW_LAUNCH_CAPABILITY,
            corvid_protocol::CLOSE_VIEW_CAPABILITY,
            PANE_PREVIEW_CAPABILITY,
            corvid_protocol::TAB_PREVIEW_CAPABILITY,
            corvid_protocol::TERMINAL_HISTORY_CAPABILITY,
            corvid_protocol::COMMAND_HISTORY_CAPABILITY,
            CLIPBOARD_WRITE_CAPABILITY,
            corvid_protocol::MOVE_TAB_CAPABILITY,
            corvid_protocol::REORDER_TAB_CAPABILITY,
            corvid_protocol::STATUS_BAR_CAPABILITY,
            corvid_protocol::WORKSPACE_UI_CAPABILITY,
            corvid_protocol::TUI_PALETTE_V2_CAPABILITY,
            corvid_protocol::TERMINAL_NOTIFICATIONS_CAPABILITY,
            corvid_protocol::TERMINAL_COLORS_SYNC_CAPABILITY,
            corvid_protocol::KITTY_GRAPHICS_CAPABILITY,
            corvid_protocol::KITTY_DND_CAPABILITY,
            corvid_protocol::TERMINAL_HOST_RESTART_CAPABILITY,
            DEFAULT_SHELL_CAPABILITY,
        ];
        let greeting = corvid_protocol::hello_with_version(
            "hello-1".into(),
            None,
            Vec::new(),
            Some(env!("CARGO_PKG_VERSION").into()),
        );
        let (_, reply) = corvid_protocol::accept_hello_with_compatibility(
            &greeting,
            corvid_protocol::PeerRole::Tui,
            "host-1",
            "epoch-1",
            V0_23_0_TUI_CAPABILITIES,
            Some(corvid_protocol::MIN_COMPATIBLE_DAEMON_VERSION),
            Some(corvid_protocol::MIN_COMPATIBLE_CLIENT_VERSION),
        )
        .expect("v0.23.0 daemon should accept bootstrap Hello");
        let session =
            corvid_protocol::check_hello_result(&greeting, &reply, corvid_protocol::PeerRole::Tui)
                .expect("Desktop should accept v0.23.0 HelloResult");
        let compatibility = corvid_protocol::evaluate_compatibility(
            env!("CARGO_PKG_VERSION"),
            corvid_protocol::MIN_COMPATIBLE_DAEMON_VERSION,
            &session,
        );
        assert!(
            matches!(
                compatibility,
                corvid_protocol::CompatibilityStatus::CompatibleUpgradeAvailable { .. }
                    | corvid_protocol::CompatibilityStatus::CompatibleCurrent
            ),
            "unexpected compatibility status: {compatibility:?}"
        );
        assert!(
            !DriverCapabilities::from_daemon_session(&session.capabilities, false)
                .plugin_panes_supported
        );

        let mut modern_capabilities = V0_23_0_TUI_CAPABILITIES.to_vec();
        modern_capabilities.push(PLUGIN_PANES_CAPABILITY);
        let (_, reply) = corvid_protocol::accept_hello_with_compatibility(
            &greeting,
            corvid_protocol::PeerRole::Tui,
            "host-1",
            "epoch-2",
            &modern_capabilities,
            Some(env!("CARGO_PKG_VERSION")),
            Some(corvid_protocol::MIN_COMPATIBLE_CLIENT_VERSION),
        )
        .expect("v0.24+ daemon should accept bootstrap Hello");
        let session =
            corvid_protocol::check_hello_result(&greeting, &reply, corvid_protocol::PeerRole::Tui)
                .expect("Desktop should accept v0.24+ HelloResult");
        assert!(
            DriverCapabilities::from_daemon_session(&session.capabilities, false)
                .plugin_panes_supported
        );
    }

    #[test]
    fn apply_negotiated_attach_capabilities_gates_plugin_panes_on_session_capabilities() {
        let legacy_session = vec![
            CLIPBOARD_WRITE_CAPABILITY.to_owned(),
            PANE_PREVIEW_CAPABILITY.to_owned(),
            WRITER_RESUME_CAPABILITY.to_owned(),
        ];
        let mut legacy_request = Attach::default();
        apply_negotiated_attach_capabilities(&legacy_session, &mut legacy_request);
        assert!(
            !legacy_request
                .terminal_capabilities
                .contains(&PLUGIN_PANES_CAPABILITY.into())
        );

        let mut modern_session = legacy_session;
        modern_session.push(PLUGIN_PANES_CAPABILITY.to_owned());
        let mut modern_request = Attach::default();
        apply_negotiated_attach_capabilities(&modern_session, &mut modern_request);
        assert!(
            modern_request
                .terminal_capabilities
                .contains(&PLUGIN_PANES_CAPABILITY.into())
        );
    }

    #[test]
    fn is_plugin_pane_target_skips_resume_and_recovery_for_plugin_panes() {
        use corvid_protocol::wire::{
            LayoutNodeState, PluginPaneState, TabState, WorkspaceState, layout_node_state,
        };

        let ws_id = Uuid::new_v4().to_string();
        let tab_id = Uuid::new_v4().to_string();
        let plugin_pane_id = Uuid::new_v4().to_string();
        let term_pane_id = Uuid::new_v4().to_string();
        let inv = Inventory {
            workspaces: vec![WorkspaceState {
                workspace_id: ws_id.clone(),
                label: "Main".into(),
                tabs: vec![TabState {
                    tab_id: tab_id.clone(),
                    label: "Tab 1".into(),
                    manual_name: None,
                    nodes: vec![
                        LayoutNodeState {
                            body: Some(layout_node_state::Body::PaneId(plugin_pane_id.clone())),
                            title: "Code Reader".into(),
                            plugin_pane: Some(PluginPaneState {
                                plugin_id: "corvid.code-reader".into(),
                                view_kind: "code_reader".into(),
                                state_json: None,
                                status_summary: None,
                            }),
                            resume_info: None,
                            saved_snapshot_unix_secs: None,
                        },
                        LayoutNodeState {
                            body: Some(layout_node_state::Body::PaneId(term_pane_id.clone())),
                            title: "Shell".into(),
                            plugin_pane: None,
                            resume_info: None,
                            saved_snapshot_unix_secs: None,
                        },
                    ],
                }],
            }],
            ..Inventory::default()
        };

        let plugin_sel = ViewSelection {
            workspace_id: ws_id.clone(),
            tab_id: tab_id.clone(),
            pane_id: plugin_pane_id,
        };
        let term_sel = ViewSelection {
            workspace_id: ws_id,
            tab_id,
            pane_id: term_pane_id,
        };
        assert!(is_plugin_pane_target(
            &AttachTarget::Pane(plugin_sel.clone(), false),
            Some(&inv)
        ));
        assert!(!is_plugin_pane_target(
            &AttachTarget::Pane(plugin_sel, true),
            Some(&inv)
        ));
        assert!(!is_plugin_pane_target(
            &AttachTarget::Pane(term_sel, false),
            Some(&inv)
        ));
        assert!(!is_plugin_pane_target(&AttachTarget::Default, Some(&inv)));
    }
}
