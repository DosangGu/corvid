use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use corvid_async::time::{Instant, timeout};
use corvid_async::{oneshot, watch};
use corvid_client::view_state::{ViewStore, workspace_preference_missed};
use corvid_client::{AttachRecovery, ControlEndpoint, InteractiveConnection, RemoteHost, SshRetry};
use corvid_companion::{Config, HostEndpoint};
use corvid_extension_host::PluginSurfaceJob;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    Attach, AttachRole, Attached, LaunchCommand, RouteToken, ViewSelection,
};
use corvid_protocol::{
    CLAIM_WORKSPACE_CAPABILITY, CLIPBOARD_WRITE_CAPABILITY, COMMAND_TIMEOUT,
    CREATE_VIEW_CAPABILITY, DEFAULT_SHELL_CAPABILITY, Frame, PANE_PREVIEW_CAPABILITY,
    ProtocolFault, SESSION_CLIENTS_CAPABILITY, WRITER_RESUME_CAPABILITY, decode_envelope,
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
    state_dir: PathBuf,
    mut target: AttachTarget,
    mut explicit: bool,
    mut requests: Requests,
    shared: &Arc<Shared>,
    plugin_surfaces: &mut PluginSurfaceJob,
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
                state_dir.clone(),
                target.clone(),
                explicit,
                &mut requests,
                shared,
                plugin_surfaces,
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
                target = AttachTarget::ResumeAgents {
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
                    ui.message = "Restoring saved agent conversation…".into();
                });
                // A restored agent starts on a new route. Discard requests for the retired writer.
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
                target = AttachTarget::Reconnect {
                    view: selected,
                    host_id: ui.host_id.clone().context("missing reconnect host")?,
                    epoch: ui.epoch.clone().context("missing reconnect epoch")?,
                    terminal_id: ui
                        .terminal_id
                        .clone()
                        .context("missing reconnect terminal")?,
                    writer_resume_token: requests.writer_resume_token,
                    endpoint: ui.endpoint.clone(),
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
    state_dir: &Path,
    capabilities: Vec<String>,
    explicit: bool,
    expected_host: Option<&str>,
    prompts: &Prompts,
    progress: impl Fn(&str),
) -> Result<(ControlEndpoint, InteractiveConnection)> {
    if let Some(remote) = destination.remote() {
        let configured_host = Config::read_if_present(state_dir)?.and_then(|config| {
            let matches = match (&config.endpoint, &remote) {
                (HostEndpoint::Ssh { alias }, RemoteHost::Ssh(target)) => alias == target.as_str(),
                (HostEndpoint::Wsl { distribution }, RemoteHost::Wsl(target)) => {
                    distribution == target.as_str()
                }
                _ => false,
            };
            matches.then(|| config.host_id.to_string())
        });
        let expected_host = expected_host.or(configured_host.as_deref());
        let (remote, link) = remote_bootstrap::connect(
            remote,
            capabilities,
            explicit,
            expected_host,
            prompts,
            progress,
        )
        .await?;
        Ok((remote.endpoint(), link))
    } else {
        local_bootstrap::connect(capabilities, explicit, expected_host, prompts, progress).await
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
    pub(super) reconnect_attempt: bool,
    pub(super) record_navigation: bool,
}

pub(super) enum AttachOutcome {
    Attached(Box<AttachedSession>),
    Finished(String),
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn attach_session(
    destination: &Destination,
    state_dir: &Path,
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
    // Older daemons can attach without supporting agent conversation restoration.
    let mut capabilities: Vec<_> = [
        "attach.v1",
        "render.v1",
        "paste.v1",
        "select_view.v1",
        CREATE_VIEW_CAPABILITY,
        CLAIM_WORKSPACE_CAPABILITY,
        PANE_PREVIEW_CAPABILITY,
        DEFAULT_SHELL_CAPABILITY,
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    if matches!(target, AttachTarget::Takeover { .. }) {
        capabilities.push(SESSION_CLIENTS_CAPABILITY.into());
        capabilities.push(corvid_protocol::PANE_WRITERS_CAPABILITY.into());
    }
    let known_host = match &target {
        AttachTarget::Workspace { host_id, .. }
        | AttachTarget::NewWorkspace { host_id, .. }
        | AttachTarget::Takeover { host_id, .. }
        | AttachTarget::OpenPane { host_id, .. }
        | AttachTarget::Reconnect { host_id, .. }
        | AttachTarget::ResumeAgents { host_id, .. } => Some(host_id.clone()),
        AttachTarget::Restore(saved) => Some(saved.host_id.to_string()),
        AttachTarget::Agent { run, .. } => Some(run.host_id.clone()),
        _ => None,
    };
    let progress = |message: &str| {
        let message = message.to_owned();
        shared.update_ui(move |ui| ui.message = message);
    };
    let expected_epoch = match &target {
        AttachTarget::Agent { run, .. } => Some(run.remote_epoch.as_str()),
        AttachTarget::ResumeAgents {
            automatic_epoch, ..
        } => automatic_epoch.as_deref(),
        _ => None,
    };
    let cached_endpoint = match &target {
        AttachTarget::Reconnect { endpoint, .. } => endpoint.as_ref(),
        _ => None,
    };
    let connect_destination = destination_with_cached_endpoint(destination, cached_endpoint);
    let warmed = parked
        .take(
            destination,
            host.as_deref().or(known_host.as_deref()),
            expected_epoch,
        )
        .await;
    let (endpoint, mut link) = if let Some(connection) = warmed {
        connection
    } else if let AttachTarget::NewWorkspace { endpoint, .. }
    | AttachTarget::Agent { endpoint, .. } = &target
    {
        (
            endpoint.clone(),
            endpoint.interactive(capabilities.clone()).await?,
        )
    } else {
        prepare_destination(
            &connect_destination,
            state_dir,
            capabilities.clone(),
            explicit,
            host.as_deref().or(known_host.as_deref()),
            prompts,
            progress,
        )
        .await?
    };
    ensure!(
        host.as_deref()
            .or(known_host.as_deref())
            .is_none_or(|host| host == link.session().host_id),
        ProtocolFault::new(
            "HostMismatch",
            "the connection points to a different Corvid host"
        )
    );
    ensure!(
        expected_epoch.is_none_or(|epoch| epoch == link.session().server_epoch),
        ProtocolFault::new(
            "EpochMismatch",
            "The agent belongs to a previous daemon session."
        )
    );
    *host = Some(link.session().host_id.clone());
    let reconnect_attempt = matches!(target, AttachTarget::Reconnect { .. });
    let mut resume_token = None;
    let reconnecting_terminal = match target {
        AttachTarget::Reconnect {
            view,
            epoch,
            terminal_id,
            writer_resume_token,
            ..
        } => {
            *terminal = (epoch == link.session().server_epoch).then_some(terminal_id);
            if terminal.is_some()
                && link
                    .session()
                    .capabilities
                    .iter()
                    .any(|cap| cap == WRITER_RESUME_CAPABILITY)
            {
                resume_token = writer_resume_token;
            }
            target = AttachTarget::Pane(view, false);
            terminal.is_some()
        }
        _ => false,
    };
    // Keep the verified endpoint available to Sessions even when attach is busy.
    let displayed_host = host.clone();
    let displayed_epoch = link.session().server_epoch.clone();
    let displayed_endpoint = endpoint.clone();
    let driver_capabilities = DriverCapabilities::from_daemon_session(
        &link.session().capabilities,
        AttachRecovery::supported(link.session()),
    );
    let daemon_upgrade_available = match corvid_protocol::evaluate_compatibility(
        env!("CARGO_PKG_VERSION"),
        corvid_protocol::MIN_COMPATIBLE_DAEMON_VERSION,
        link.session(),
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
    let restoring = matches!(target, AttachTarget::Restore(_));
    let offer_recovery =
        !reconnecting_terminal && !matches!(target, AttachTarget::ResumeAgents { .. });
    let opening_pane = matches!(target, AttachTarget::OpenPane { .. });
    if let AttachTarget::OpenPane { view, .. } = target {
        target = AttachTarget::Pane(view, true);
    }
    if let AttachTarget::Restore(saved) = &target {
        let snapshot = endpoint
            .view_snapshot(&link.session().host_id, &link.session().server_epoch)
            .await?;
        let inventory = Arc::new(Inventory::read(&snapshot));
        shared.update_ui(move |ui| {
            ui.inventory = Some(inventory);
            ui.inventory_ready = true;
        });
        let view = saved.resolve(&snapshot)?;
        let selected = view.clone();
        shared.update_ui(move |ui| ui.selected = Some(selected));
        target = AttachTarget::Pane(view, false);
    }
    if let AttachTarget::ResumeAgents {
        view,
        pane_only,
        automatic_epoch,
        mode: explicit_mode,
        ..
    } = &target
    {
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
            ui.message = "Restoring saved agent sessions…".into();
        });
        let automatic = automatic_epoch.is_some();
        let mode = explicit_mode.unwrap_or(if automatic {
            corvid_protocol::wire::AgentRestoreMode::Resume
        } else {
            corvid_protocol::wire::AgentRestoreMode::Retry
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
                    .map_or("Could not restore the saved agent conversation.", |error| {
                        error.message.as_str()
                    })
                    .to_owned();
                shared.update_ui(move |ui| ui.restore_results = result.panes);
                return Ok(AttachOutcome::Finished(message));
            }
            *terminal = Some(
                pane.terminal_id
                    .clone()
                    .context("missing recovered terminal")?,
            );
        } else if *pane_only && mode != corvid_protocol::wire::AgentRestoreMode::Inspect {
            result = link
                .restore_workspace(corvid_protocol::wire::RestoreWorkspace {
                    workspace_id: view.workspace_id.clone(),
                    pane_id: None,
                    mode: corvid_protocol::wire::AgentRestoreMode::Inspect as i32,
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
            .or_else(|| (!*pane_only).then(|| restored.into_iter().next()).flatten())
            .and_then(|pane| pane.location.clone())
            .unwrap_or(view);
        target = AttachTarget::Pane(selected, false);
    }
    let grid = sizes.borrow().2;
    let resume = terminal.is_none()
        && !restoring
        && !reconnect_attempt
        && shared.snapshot().ui.restore_results.is_empty();
    let record_navigation = !matches!(target, AttachTarget::Agent { .. });
    let attached = match &target {
        AttachTarget::Agent { run, .. } => attach_agent(&endpoint, &mut link, grid, run).await?,
        AttachTarget::Restore(_)
        | AttachTarget::OpenPane { .. }
        | AttachTarget::Reconnect { .. } => {
            unreachable!("pane resolved before attach")
        }
        AttachTarget::ResumeAgents { .. } => unreachable!("agent restore resolved before attach"),
        AttachTarget::Direct { .. } => unreachable!("direct sessions bypass daemon attach"),
        AttachTarget::NewWorkspace {
            label, directory, ..
        } => {
            attach(
                &mut link,
                grid,
                false,
                Attach {
                    create_workspace: Some(label.clone()),
                    workspace_directory: directory.clone(),
                    launch: Some(LaunchCommand::default()),
                    ..Default::default()
                },
            )
            .await?
        }
        AttachTarget::Workspace {
            id,
            host_id,
            new_tab,
        } => {
            ensure!(
                link.session().host_id == *host_id,
                "The connection points to a different Corvid host"
            );
            let mut request = Attach {
                workspace_id: Some(id.clone()),
                create_tab: new_tab.clone(),
                launch: new_tab.as_ref().map(|_| LaunchCommand::default()),
                ..Default::default()
            };
            if new_tab.is_none() {
                AttachRecovery::request(link.session(), &mut request);
            }
            let epoch = link.session().server_epoch.clone();
            let mut preferred = None;
            if new_tab.is_none()
                && let Some(saved) =
                    view_store.for_workspace(&destination.saved_target(), host_id, id)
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
                match attach(&mut link, grid, resume, attempt).await {
                    Ok(attached) => {
                        ensure!(
                            preferred
                                .as_ref()
                                .is_none_or(|view| attached.selection.as_ref() == Some(view)),
                            "daemon attached to a different pane than requested"
                        );
                        break attached;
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
                drop(link);
                link = endpoint.interactive(capabilities.clone()).await?;
                ensure!(
                    link.session().host_id == *host_id && link.session().server_epoch == epoch,
                    "The Corvid daemon changed while opening the workspace"
                );
            }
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
                &mut link,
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
            .await?
        }
        AttachTarget::Pane(view, open) => {
            let mut request = Attach {
                workspace_id: Some(view.workspace_id.clone()),
                tab_id: Some(view.tab_id.clone()),
                pane_id: Some(view.pane_id.clone()),
                launch: open.then(LaunchCommand::default),
                writer_resume_token: resume_token.map(|token| token.as_bytes().to_vec()),
                expected_terminal_id: resume_token.and(terminal.clone()),
                ..Default::default()
            };
            if (!open && offer_recovery) || opening_pane {
                AttachRecovery::request(link.session(), &mut request);
            }
            attach(&mut link, grid, resume, request).await?
        }
        AttachTarget::Default => {
            let mut request = Attach {
                terminal_capabilities: vec![DEFAULT_SHELL_CAPABILITY.into()],
                launch: Some(LaunchCommand::default()),
                ..Default::default()
            };
            AttachRecovery::request(link.session(), &mut request);
            attach(&mut link, grid, resume, request).await?
        }
    };
    let route = attached.route_token.context("missing input route")?;
    ensure!(
        terminal.as_ref().is_none_or(|id| *id == route.terminal_id),
        ProtocolFault::new(
            "TerminalChanged",
            "the previous terminal ended while the daemon was disconnected"
        )
    );
    let selected = attached.selection.context("missing attached view")?;
    validate_selection(&selected)?;
    ensure!(
        route.view_revision == 1
            && route.connection_generation > 0
            && route.connection_generation == attached.connection_generation
            && route.client_id == attached.client_id
            && valid_route(&route)
            && route.writer_lease_generation > 0
            && match &target {
                AttachTarget::Restore(_)
                | AttachTarget::OpenPane { .. }
                | AttachTarget::Direct { .. } => false,
                AttachTarget::ResumeAgents { .. } | AttachTarget::Reconnect { .. } => false,
                AttachTarget::Default
                | AttachTarget::NewWorkspace { .. }
                | AttachTarget::Agent { .. } => true,
                AttachTarget::Pane(view, _) | AttachTarget::Takeover { view, .. } =>
                    *view == selected,
                AttachTarget::Workspace { id, .. } => *id == selected.workspace_id,
            },
        "invalid initial daemon route"
    );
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
    shared.update_ui(move |ui| {
        driver_capabilities.apply_to(ui);
    });
    Ok(AttachOutcome::Attached(Box::new(AttachedSession {
        endpoint,
        link,
        host,
        epoch,
        selected,
        route,
        grid,
        reconnect_attempt,
        record_navigation,
    })))
}

async fn attach_agent(
    endpoint: &ControlEndpoint,
    link: &mut InteractiveConnection,
    grid: Grid,
    run: &corvid_protocol::wire::PresentedRunKey,
) -> Result<Attached> {
    if link
        .session()
        .capabilities
        .iter()
        .any(|cap| cap == corvid_protocol::ATTACH_AGENT_CAPABILITY)
    {
        return attach(
            link,
            grid,
            false,
            Attach {
                agent_run_id: Some(run.agent_run_id.clone()),
                ..Default::default()
            },
        )
        .await;
    }
    // Verify the exact pane and run on both sides of attach on older daemons.
    let (view, terminal) = agent_location(endpoint, run).await?;
    let attached = attach(
        link,
        grid,
        false,
        Attach {
            workspace_id: Some(view.workspace_id.clone()),
            tab_id: Some(view.tab_id.clone()),
            pane_id: Some(view.pane_id.clone()),
            ..Default::default()
        },
    )
    .await?;
    ensure!(
        attached.selection.as_ref() == Some(&view)
            && attached
                .route_token
                .as_ref()
                .is_some_and(|route| route.terminal_id == terminal)
            && agent_location(endpoint, run).await? == (view, terminal),
        ProtocolFault::new("TargetGone", "The agent pane is no longer available.")
    );
    Ok(attached)
}

async fn agent_location(
    endpoint: &ControlEndpoint,
    run: &corvid_protocol::wire::PresentedRunKey,
) -> Result<(ViewSelection, String)> {
    let snapshot = endpoint
        .view_snapshot(&run.host_id, &run.remote_epoch)
        .await?;
    let inventory = Inventory::read(&snapshot);
    inventory
        .agents
        .into_iter()
        .find(|agent| agent.agent_run_id == run.agent_run_id && agent.terminal_available)
        .and_then(|agent| {
            let view = agent.location?;
            let terminal = inventory
                .terminals
                .iter()
                .find(|terminal| terminal.location.as_ref() == Some(&view))?;
            Some((view, terminal.terminal_id.clone()))
        })
        .ok_or_else(|| {
            ProtocolFault::new("TargetGone", "The agent pane is no longer available.").into()
        })
}

pub(super) async fn attach(
    link: &mut InteractiveConnection,
    grid: Grid,
    resume: bool,
    mut request: Attach,
) -> Result<Attached> {
    if request.workspace_directory.is_some() {
        ensure!(
            link.session()
                .capabilities
                .iter()
                .any(|name| name == corvid_protocol::WORKSPACE_DIRECTORY_CAPABILITY),
            ProtocolFault::new(
                "UnsupportedCapability",
                "Update Corvid on this host to choose a workspace folder."
            )
        );
    }
    let supports_resume = [
        corvid_protocol::PANE_WRITERS_CAPABILITY,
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
    request.terminal_capabilities.push("legacy_vt.v1".into());
    if link
        .session()
        .capabilities
        .iter()
        .any(|cap| cap == CLIPBOARD_WRITE_CAPABILITY)
    {
        request
            .terminal_capabilities
            .push(CLIPBOARD_WRITE_CAPABILITY.into());
    }
    if link
        .session()
        .capabilities
        .iter()
        .any(|cap| cap == corvid_protocol::TERMINAL_NOTIFICATIONS_CAPABILITY)
    {
        request
            .terminal_capabilities
            .push(corvid_protocol::TERMINAL_NOTIFICATIONS_CAPABILITY.into());
    }
    if link
        .session()
        .capabilities
        .iter()
        .any(|cap| cap == corvid_protocol::TERMINAL_COLORS_SYNC_CAPABILITY)
    {
        request
            .terminal_capabilities
            .push(corvid_protocol::TERMINAL_COLORS_SYNC_CAPABILITY.into());
    }
    if link
        .session()
        .capabilities
        .iter()
        .any(|cap| cap == corvid_protocol::KITTY_GRAPHICS_CAPABILITY)
    {
        request
            .terminal_capabilities
            .push(corvid_protocol::KITTY_GRAPHICS_CAPABILITY.into());
    }
    if link
        .session()
        .capabilities
        .iter()
        .any(|cap| cap == corvid_protocol::KITTY_DND_CAPABILITY)
    {
        request
            .terminal_capabilities
            .push(corvid_protocol::KITTY_DND_CAPABILITY.into());
    }
    if link
        .session()
        .capabilities
        .iter()
        .any(|cap| cap == corvid_protocol::TERMINAL_HOST_RESTART_CAPABILITY)
    {
        request
            .terminal_capabilities
            .push(corvid_protocol::TERMINAL_HOST_RESTART_CAPABILITY.into());
    }
    if request.create_tab.is_some()
        && link
            .session()
            .capabilities
            .iter()
            .any(|name| name == corvid_protocol::VIEW_TITLES_CAPABILITY)
    {
        request.create_tab = Some(String::new());
    }
    if link
        .session()
        .capabilities
        .iter()
        .any(|name| name == corvid_protocol::PANE_WRITERS_CAPABILITY)
    {
        request
            .terminal_capabilities
            .push(corvid_protocol::PANE_WRITERS_CAPABILITY.into());
    }
    if link
        .session()
        .capabilities
        .iter()
        .any(|cap| cap == PANE_PREVIEW_CAPABILITY)
    {
        request
            .terminal_capabilities
            .push(PANE_PREVIEW_CAPABILITY.into());
    }
    if link
        .session()
        .capabilities
        .iter()
        .any(|cap| cap == WRITER_RESUME_CAPABILITY)
    {
        request
            .terminal_capabilities
            .push(WRITER_RESUME_CAPABILITY.into());
    }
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
    Uuid::parse_str(&route.client_id).is_ok() && Uuid::parse_str(&route.terminal_id).is_ok()
}

pub(super) fn validate_selection(view: &ViewSelection) -> Result<()> {
    Uuid::parse_str(&view.workspace_id)?;
    Uuid::parse_str(&view.tab_id)?;
    Uuid::parse_str(&view.pane_id)?;
    Ok(())
}
