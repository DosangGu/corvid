mod actor;
mod close;
mod controllers;
pub(crate) mod directories;
mod focus;
pub(crate) mod io;
mod leases;
mod resolver;
mod restore;
pub(crate) mod scm_pr;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::runtime::executor::Task;
use crate::runtime::executor::time::timeout;
use anyhow::{Context, Result};
use corvid_async::{mpsc, oneshot};
use corvid_core::layout::{CloseTarget, CwdObservation, CwdSource, Layout, Location, TabPlacement};
use corvid_core::{InputRoute, Viewport};
use corvid_protocol::wire::snapshot_entity::Body as EntityBody;
use corvid_protocol::wire::{
    AgentList, ClientKeymap, ClientList, ClientState, PaneWriterView, TabMoved, TerminalState,
    TuiInputMode, Viewport as WireViewport, WriterLeaseState,
};
use corvid_protocol::{COMMAND_TIMEOUT, ProtocolFault};
use futures_util::stream::{FuturesUnordered, StreamExt};
use uuid::Uuid;

use crate::agents::Agents;
use crate::agents::provider_registry::ProviderRegistry;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::process::{self, ProbeBudget};
use crate::sync::metadata::MetadataUpdates;
use crate::sync::projection;
use crate::sync::publication::{Capture, Group, Projection, Publication};
use crate::terminal::{
    AttachSpec, Event, HostConfig, InputMode, Keymap, Launch, LaunchScope, RetainedTerminal,
    TerminalHandle, TuiViewport,
};

use actor::RegistryActor;
pub(crate) use actor::WeakRegistry;
pub(crate) use close::Closed;
pub(crate) use controllers::ControllerCommand;
use controllers::Controllers;
pub(crate) use focus::{FocusDispatch, FocusRecovery};
use leases::{Claim, Slot, SlotReservation};
use resolver::{
    CheckedCwd, CwdPaths, Reservation, ReservationError, resolve, resolve_switch, saved_directory,
};
pub(crate) use resolver::{Destination, LaunchTarget};

pub(crate) const MAX_PTY_WORKERS: usize = 32;
const EVENT_CAPACITY: usize = 32;
const WORKSPACE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

type Reply<T> = Result<T, ProtocolFault>;

pub(crate) struct AttachTarget {
    pub(crate) agent_run: Option<Uuid>,
    pub(crate) workspace: Option<Uuid>,
    pub(crate) tab: Option<Uuid>,
    pub(crate) pane: Option<Uuid>,
    pub(crate) new_workspace: Option<String>,
    pub(crate) workspace_directory: Option<Vec<u8>>,
    pub(crate) fallback_directory: Option<PathBuf>,
    pub(crate) new_tab: Option<String>,
    pub(crate) keymap: Keymap,
    pub(crate) viewport: TuiViewport,
    pub(crate) launch: Option<Launch>,
    pub(crate) take_over: bool,
    pub(crate) expected_terminal: Option<Uuid>,
    pub(crate) resume_token: Option<Uuid>,
    pub(crate) issue_resume_token: bool,
    pub(crate) offer_recovery: bool,
    pub(crate) terminal_colors: Option<Box<corvid_protocol::wire::TerminalColors>>,
}

#[derive(Debug)]
pub(crate) enum AttachFailure {
    Fault(ProtocolFault),
    Recovery(Box<corvid_protocol::wire::PaneRestoreResult>),
}

impl From<ProtocolFault> for AttachFailure {
    fn from(fault: ProtocolFault) -> Self {
        Self::Fault(fault)
    }
}

pub(crate) struct Active {
    pub(crate) location: Location,
    pub(crate) viewport: TuiViewport,
    pub(crate) route: InputRoute,
    pub(crate) terminal: TerminalHandle,
    pub(crate) events: mpsc::Receiver<Event>,
    pub(crate) resume_token: Option<Uuid>,
    pub(crate) terminal_colors: Option<Box<corvid_protocol::wire::TerminalColors>>,
}

#[derive(Clone, Copy)]
pub(super) struct View {
    pub(super) location: Location,
    pub(super) viewport: TuiViewport,
    pub(super) route: InputRoute,
}

impl Active {
    pub(super) fn view(&self) -> View {
        View {
            location: self.location,
            viewport: self.viewport,
            route: self.route,
        }
    }
}

pub(crate) struct Switched {
    pub(crate) active: Active,
    pub(crate) paste_discarded: bool,
}

struct ReservedAttach {
    location: Location,
    generation: u64,
    terminal: TerminalHandle,
    previous: Option<InputRoute>,
    resume_token: Option<Uuid>,
    reservation: SlotReservation,
}

struct ReservedSwitch {
    location: Location,
    terminal: TerminalHandle,
    spec: AttachSpec,
    events: mpsc::Receiver<Event>,
    created_layout: bool,
    pub(super) reservation: SlotReservation,
}

#[derive(Clone)]
pub(crate) struct Workspaces {
    registry: RegistryActor,
    metadata: MetadataUpdates,
    providers: Arc<ProviderRegistry>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    boot_id: Option<Uuid>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    probes: Arc<ProbeBudget>,
    host: Option<HostConfig>,
    agent_launcher_enabled: Arc<std::sync::atomic::AtomicBool>,
}

pub(crate) struct Registry {
    pub(crate) agents: Agents,
    metadata: MetadataUpdates,
    publication: Publication,
    titles: Arc<HashMap<Uuid, String>>,
    terminals: HashMap<Uuid, Location>,
    terminal_hosts: HashMap<Uuid, (Option<String>, bool)>,
    clients: HashMap<Uuid, Client>,
    controllers: Controllers,
    generation: u64,
    claims: HashMap<Uuid, Claim>,
    pane_claims: HashMap<Uuid, Claim>,
    closing: Vec<CloseTarget>,
    slots: HashMap<Uuid, Slot>,
    retired: Vec<Task>,
    restores: HashMap<Uuid, restore::Attempt>,
    program_resumes: crate::agents::program_resume::ProgramResumeTracker,
    epoch: Uuid,
}

struct Client {
    generation: u64,
    keymap: Keymap,
    resume_token: Option<Uuid>,
    terminal_colors: Option<Box<corvid_protocol::wire::TerminalColors>>,
    view: Option<ClientView>,
    tabs: HashMap<Uuid, Location>,
    workspaces: HashMap<Uuid, Location>,
    focuses: mpsc::Sender<FocusDispatch>,
    disconnect: Option<oneshot::Sender<()>>,
}

struct ClientView {
    route: InputRoute,
    location: Location,
    viewport: Viewport,
    input_mode: InputMode,
}

fn workspaces_local_hostname() -> Option<&'static str> {
    static HOSTNAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    HOSTNAME
        .get_or_init(|| {
            #[cfg(unix)]
            {
                nix::unistd::gethostname()
                    .ok()
                    .and_then(|name| name.into_string().ok())
                    .filter(|name| !name.is_empty())
            }
            #[cfg(windows)]
            {
                std::env::var("COMPUTERNAME")
                    .ok()
                    .filter(|name| !name.is_empty())
            }
        })
        .as_deref()
}

impl Workspaces {
    pub(crate) async fn rename_tab(&self, active: &Active, name: String) -> Reply<()> {
        let active = active.view();
        self.registry
            .request(move |registry| {
                registry.require_pane_writer(active.route.client_id, active.location)?;
                if !registry
                    .clients
                    .get(&active.route.client_id)
                    .and_then(|client| client.view.as_ref())
                    .is_some_and(|view| view.route == active.route)
                {
                    return Err(target_gone());
                }
                let mut layout = registry.metadata.layout();
                Arc::make_mut(&mut layout)
                    .rename_tab(active.location, (!name.is_empty()).then_some(name))
                    .map_err(|_| ProtocolFault::new("InvalidMessage", "invalid view name"))?;
                registry.publish_layout(layout, Vec::new());
                Ok(())
            })
            .await
    }
    #[cfg(test)]
    pub(crate) fn new(metadata: MetadataUpdates) -> Self {
        Self::new_with_epoch(metadata, Uuid::new_v4())
    }

    pub(crate) fn new_with_epoch(metadata: MetadataUpdates, epoch: Uuid) -> Self {
        Self::new_with_providers(metadata, ProviderRegistry::load_default(), epoch)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn with_providers(metadata: MetadataUpdates, providers: ProviderRegistry) -> Self {
        Self::new_with_providers(metadata, providers, Uuid::new_v4())
    }

    fn new_with_providers(
        metadata: MetadataUpdates,
        providers: ProviderRegistry,
        epoch: Uuid,
    ) -> Self {
        let providers = Arc::new(providers);
        let initial_resumes = metadata.pane_resume_summaries(&providers);
        let publication = Publication::seed(projection::named_layout_with_resumes(
            &metadata.layout(),
            &HashMap::new(),
            &initial_resumes,
        ));
        Self {
            registry: RegistryActor::start(Registry {
                agents: Agents::with_providers(Arc::clone(&providers)),
                metadata: metadata.clone(),
                publication,
                epoch,
                titles: Arc::default(),
                terminals: HashMap::new(),
                terminal_hosts: HashMap::new(),
                clients: HashMap::new(),
                controllers: Controllers::default(),
                generation: 0,
                claims: HashMap::new(),
                pane_claims: HashMap::new(),
                closing: Vec::new(),
                slots: HashMap::new(),
                retired: Vec::new(),
                restores: HashMap::new(),
                program_resumes: crate::agents::program_resume::ProgramResumeTracker::default(),
            }),
            metadata,
            providers,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            boot_id: process::boot_id(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            probes: Arc::new(ProbeBudget::default()),
            host: None,
            agent_launcher_enabled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
    }

    pub(crate) fn providers(&self) -> &Arc<ProviderRegistry> {
        &self.providers
    }

    pub(crate) fn agent_launcher_enabled(&self) -> bool {
        self.agent_launcher_enabled
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn set_agent_launcher_enabled(&self, enabled: bool) {
        self.agent_launcher_enabled
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn enable_terminal_hosts(mut self, runtime: &Path) -> Result<Self> {
        self.host = Some(HostConfig::new(runtime)?);
        Ok(self)
    }

    pub(crate) async fn is_idle(&self) -> bool {
        self.registry
            .request(move |registry| {
                registry.sweep();
                registry.clients.is_empty()
                    && registry.claims.is_empty()
                    && registry.pane_claims.is_empty()
                    && registry.slots.is_empty()
                    && registry.retired.is_empty()
            })
            .await
    }

    pub(crate) async fn retain_terminals(
        &self,
        retain: bool,
    ) -> Result<Vec<(Location, RetainedTerminal)>> {
        let terminals: Vec<_> = self
            .registry
            .request(|registry| {
                anyhow::ensure!(
                    !registry.slots.values().any(|slot| slot.reserved),
                    "terminal restoration or transition is in progress"
                );
                Ok(registry
                    .slots
                    .iter()
                    .filter_map(|(pane, slot)| {
                        registry.terminals.iter().find_map(|(_, location)| {
                            (location.pane == *pane).then(|| (*location, slot.terminal.clone()))
                        })
                    })
                    .collect())
            })
            .await?;
        let mut saved = Vec::new();
        for (location, terminal) in &terminals {
            match terminal.retain(retain).await {
                Ok(Some(terminal)) => saved.push((*location, terminal)),
                Ok(None) => {}
                Err(error) => {
                    if retain {
                        for (_, terminal) in &terminals {
                            let _ = terminal.retain(false).await;
                        }
                    }
                    return Err(error.into());
                }
            }
        }
        Ok(saved)
    }

    pub(crate) async fn recover_terminals(
        &self,
        terminals: Vec<(Location, RetainedTerminal)>,
    ) -> Result<()> {
        for (location, saved) in terminals {
            anyhow::ensure!(
                self.metadata.layout().contains(location),
                "handoff pane is absent from the saved layout"
            );
            let recovered = TerminalHandle::recover(self.launch_scope(location), saved).await;
            let (terminal, task) = match recovered {
                Ok(recovered) => recovered,
                Err(error) if terminal_host_ended(&error) => continue,
                Err(error) => return Err(error),
            };
            self.registry
                .request(move |registry| {
                    registry.slots.insert(
                        location.pane,
                        Slot {
                            workspace: location.workspace,
                            terminal,
                            task,
                            reserved: false,
                            resume_token: None,
                        },
                    )
                })
                .await;
        }
        Ok(())
    }

    fn launch_scope(&self, location: Location) -> LaunchScope {
        LaunchScope {
            location,
            metadata: self.metadata.clone(),
            registry: self.registry.downgrade(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            boot_id: self.boot_id,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            probes: Arc::clone(&self.probes),
            host: self.host.clone(),
        }
    }

    async fn transaction<T: Send + 'static>(
        &self,
        apply: impl FnOnce(&mut Registry, &Self) -> T + Send + 'static,
    ) -> T {
        let workspaces = self.clone();
        self.registry
            .request(move |registry| apply(registry, &workspaces))
            .await
    }

    pub(crate) async fn agents(&self) -> AgentList {
        self.registry
            .request(|registry| registry.agents.inventory())
            .await
    }

    pub(crate) async fn clients(&self) -> ClientList {
        self.registry
            .request(move |registry| {
                let mut clients: Vec<_> = registry
                    .clients
                    .keys()
                    .filter_map(|id| registry.client_state(*id))
                    .collect();
                clients.sort_by(|first, second| first.client_id.cmp(&second.client_id));
                ClientList { clients }
            })
            .await
    }

    pub(crate) async fn snapshot(&self, watch: bool) -> Reply<Capture> {
        self.registry
            .request(move |registry| registry.publication.capture(watch))
            .await
    }

    pub(crate) async fn public_sequence(&self) -> Reply<u64> {
        self.registry
            .request(|registry| registry.publication.sequence())
            .await
    }

    pub(crate) async fn subscribe_sequence(&self) -> corvid_async::watch::Receiver<u64> {
        self.registry
            .request(|registry| registry.publication.subscribe_sequence())
            .await
    }

    pub(crate) async fn runtime_status(&self) -> bool {
        self.registry
            .request(|registry| {
                registry
                    .slots
                    .values()
                    .any(|slot| slot.terminal.has_live_terminal())
            })
            .await
    }

    pub(crate) async fn attach(
        &self,
        client: Uuid,
        mut target: AttachTarget,
        focuses: mpsc::Sender<FocusDispatch>,
        disconnect: Option<oneshot::Sender<()>>,
    ) -> Result<Active, AttachFailure> {
        target.keymap.agent_launcher =
            target.keymap.agent_launcher && self.agent_launcher_enabled();
        let mut checked = None;
        let ReservedAttach {
            location,
            generation,
            terminal,
            previous,
            resume_token,
            mut reservation,
        } = loop {
            let validation = checked.clone();
            let (original, reservation) = self
                .transaction(move |registry, workspaces| {
                    let reserved =
                        workspaces.reserve(registry, client, &mut target, validation.as_deref());
                    (target, reserved)
                })
                .await;
            target = original;
            match reservation {
                Ok(reserved) => break reserved,
                Err(ReservationError::Fault(fault)) => return Err(fault.into()),
                Err(ReservationError::Recovery(pane)) => return Err(AttachFailure::Recovery(pane)),
                Err(ReservationError::Check(paths)) => {
                    checked = Some(Arc::new(paths.validate().await?))
                }
            }
        };
        let (events, receiver) = mpsc::channel(EVENT_CAPACITY);
        let terminal_colors = target.terminal_colors.clone();
        let spec = AttachSpec {
            location,
            client_id: client,
            generation,
            lease_generation: generation,
            revision: 1,
            dormant: false,
            keymap: target.keymap,
            viewport: target.viewport,
            launch: target.launch,
            terminal_colors: target.terminal_colors,
            events,
        };
        let opened = if let Some(route) = previous {
            terminal.transfer(route, spec).await.map(|(route, events)| {
                (
                    Active {
                        location,
                        viewport: target.viewport,
                        route,
                        terminal,
                        events: receiver,
                        resume_token: None,
                        terminal_colors,
                    },
                    Some(events),
                )
            })
        } else {
            open_pane(terminal, location, spec, receiver)
                .await
                .map(|active| (active, None))
        };

        let metadata = self.metadata.clone();
        let outcome = self
            .registry
            .request(move |registry| {
                reservation.disarm();
                if let Some(slot) = registry.slots.get_mut(&location.pane) {
                    slot.reserved = false;
                }
                match opened {
                    Ok((active, _))
                        if target.agent_run.is_some_and(|run| {
                            !registry
                                .agent_terminal(run)
                                .is_ok_and(|found| found == (location, active.route.terminal_id))
                        }) =>
                    {
                        Ok((active, true))
                    }
                    Ok((mut active, _previous_events)) => {
                        active.resume_token = resume_token;
                        if let Some(previous) = previous {
                            registry.pane_claims.remove(&location.pane);
                            registry.claims.remove(&location.workspace);
                            registry.insert_claim(location, target.keymap, client, generation);
                            if let Some(client) = registry.clients.get_mut(&previous.client_id) {
                                client.view = None;
                                disconnect_client(&mut client.disconnect);
                            }
                        }
                        registry.resize_hidden(
                            client,
                            active.viewport.content(),
                            Some(active.location.pane),
                        );
                        registry.clients.insert(
                            client,
                            Client {
                                generation,
                                keymap: target.keymap,
                                resume_token,
                                terminal_colors: active.terminal_colors.clone(),
                                view: None,
                                tabs: HashMap::new(),
                                workspaces: HashMap::new(),
                                focuses,
                                disconnect,
                            },
                        );
                        if let Some(previous) = previous {
                            registry.set_view(&active.view());
                            let projections = vec![
                                registry.client_projection(previous.client_id),
                                registry.client_projection(client),
                            ];
                            registry.publish(projections);
                        } else {
                            registry.record_view(&active.view());
                        }
                        Ok((active, false))
                    }
                    Err(fault) => {
                        registry.release_claims(client);
                        if (target.new_workspace.is_some() || target.new_tab.is_some())
                            && !registry.has_live_at(location)
                        {
                            if let Some(slot) = registry.slots.remove(&location.pane) {
                                registry.retired.push(slot.task);
                            }
                            let mut current = metadata.layout();
                            if Arc::make_mut(&mut current)
                                .close(CloseTarget::Pane(location))
                                .is_ok()
                            {
                                registry.publish_layout(current, Vec::new());
                            }
                        }
                        if target.resume_token.is_some()
                            && matches!(
                                fault.code.as_str(),
                                "StaleRoute" | "InputBusy" | "WorkspaceBusy"
                            )
                        {
                            return Err(resume_pending());
                        }
                        Err(fault)
                    }
                }
            })
            .await?;
        let (stale, changed) = outcome;
        if !changed {
            return Ok(stale);
        }
        let _ = stale.terminal.retire_view(stale.route).await;
        self.release(client).await;
        Err(target_gone().into())
    }

    fn reserve(
        &self,
        registry: &mut Registry,
        client: Uuid,
        target: &mut AttachTarget,
        checked: Option<&CheckedCwd>,
    ) -> Reservation<ReservedAttach> {
        registry.sweep();
        let mut layout = self.metadata.layout();
        let mut location = if let Some(run) = target.agent_run {
            registry.agent_terminal(run)?.0
        } else {
            resolve(
                registry,
                &mut layout,
                target,
                target.keymap.pane_writer && !target.take_over,
            )?
        };
        if target.take_over
            && target.tab.is_none()
            && target.pane.is_none()
            && let Some(view) = registry.writer_view(location.workspace)
        {
            location = view.location;
        }
        if let Some(terminal) = target.expected_terminal
            && registry.terminals.get(&terminal) != Some(&location)
        {
            return Err(
                ProtocolFault::new("TargetGone", "the selected terminal has changed").into(),
            );
        }
        let resume_token = registry
            .slots
            .get(&location.pane)
            .and_then(|slot| slot.resume_token)
            .filter(|(terminal, token)| {
                Some(*terminal) == target.expected_terminal && Some(*token) == target.resume_token
            })
            .map(|(_, token)| token);
        let previous = if target.resume_token.is_some() {
            registry.resume_source(location, resume_token)?
        } else if target.take_over {
            registry.takeover_source(location)?
        } else {
            None
        };
        if previous.is_none() {
            registry.check_attach(location, target.keymap)?;
        }
        if target.offer_recovery
            && let Some(pane) = registry.attach_recovery(location)
        {
            return Err(ReservationError::Recovery(Box::new(pane)));
        }
        if let Some(launch) = &mut target.launch
            && (!launch.if_empty || !registry.has_live_at(location))
        {
            let paths =
                CwdPaths::for_launch(&layout, location, launch, target.fallback_directory.clone());
            launch.cwd = paths.resolved(checked)?;
        }
        let generation = registry.next_generation()?;
        let resume_token = target
            .issue_resume_token
            .then(|| resume_token.unwrap_or_else(Uuid::new_v4));
        let terminal = self
            .reserve_slot(registry, location, target.launch.is_some())
            .map_err(|fault| {
                if target.resume_token.is_some() && fault.code == "WorkspaceBusy" {
                    resume_pending()
                } else {
                    fault
                }
            })?;
        let created_layout = target.new_workspace.is_some() || target.new_tab.is_some();
        if created_layout {
            registry.publish_layout(layout, Vec::new());
        }
        if previous.is_none() {
            registry.insert_claim(location, target.keymap, client, generation);
        }
        Ok(ReservedAttach {
            location,
            generation,
            terminal,
            previous,
            resume_token,
            reservation: SlotReservation {
                registry: self.registry.clone(),
                pane: location.pane,
                release_pane_claim: None,
                release_all_claims: previous.is_none().then_some(client),
                release_workspace_claim: None,
                cleanup_created_layout: created_layout.then_some(location),
                armed: true,
            },
        })
    }

    pub(crate) async fn set_client_colors(
        &self,
        client_id: Uuid,
        colors: corvid_protocol::wire::TerminalColors,
    ) {
        self.registry
            .request(move |registry| {
                if let Some(client) = registry.clients.get_mut(&client_id) {
                    client.terminal_colors = Some(Box::new(colors));
                }
            })
            .await;
    }

    pub(crate) async fn move_tab(
        &self,
        active: &Active,
        tab: Uuid,
        destination: Uuid,
    ) -> Reply<TabMoved> {
        let active = active.view();
        self.registry
            .request(move |registry| {
                registry.require_publication()?;
                registry.require_route(active.route)?;

                let source_workspace = active.location.workspace;
                let client = active.route.client_id;
                registry.require_pane_writer(client, active.location)?;
                let pane_writer = registry.clients[&client].keymap.pane_writer;
                if pane_writer {
                    registry.check_workspace_writer(client, destination)?;
                } else {
                    registry.require_writer(client, destination)?;
                }

                let mut layout = registry.metadata.layout();
                let source = layout
                    .locate(Some(source_workspace), Some(tab))
                    .ok_or_else(target_gone)?;
                registry.check_pane_available(client, source)?;
                if registry.closing.iter().any(|target| {
                    target.contains(source)
                        || matches!(target, CloseTarget::Workspace(id) if *id == destination)
                }) {
                    return Err(input_busy());
                }
                let terminal = registry.movable_terminal(source)?;
                let location = Arc::make_mut(&mut layout)
                    .move_pane_tab(source, destination)
                    .map_err(|_| {
                        ProtocolFault::new(
                            "InvalidLayout",
                            "move requires a single-pane tab and a different workspace",
                        )
                    })?;

                registry
                    .slots
                    .get_mut(&location.pane)
                    .expect("validated terminal slot")
                    .workspace = destination;
                registry.terminals.insert(terminal, location);
                registry.agents.relocate_terminal(terminal, location);
                let display = registry.metadata.display();
                let status = display.program_statuses.get(&location.pane).cloned();
                let resume = display.program_resumes.get(&location.pane).cloned();
                let directory = display.reported_directories.get(&location.pane).cloned();
                let context = display.execution_contexts.get(&location.pane).cloned();
                let user_vars = display
                    .user_vars
                    .get(&location.pane)
                    .cloned()
                    .unwrap_or_default();
                let (host_version, host_outdated) = registry
                    .terminal_hosts
                    .get(&terminal)
                    .cloned()
                    .unwrap_or_default();
                registry.publish_layout(
                    layout,
                    vec![terminal_projection(
                        terminal,
                        location,
                        status,
                        resume,
                        directory,
                        context,
                        user_vars,
                        host_version,
                        host_outdated,
                    )],
                );
                Ok(TabMoved {
                    location: Some(projection::selection(location)),
                    commit_sequence: registry.publication.sequence()?,
                })
            })
            .await
    }

    pub(crate) async fn restart_terminal(
        &self,
        client_id: Uuid,
        target: Location,
    ) -> Reply<(Uuid, Option<InputRoute>)> {
        let (handle, cwd, old_view, pane_writer, client_resume_token, mut reservation) = self
            .transaction(move |registry, workspaces| {
                let client = registry.clients.get(&client_id).ok_or_else(target_gone)?;
                let pane_writer = client.keymap.pane_writer;
                if pane_writer {
                    registry.require_pane_writer(client_id, target)?;
                } else {
                    registry.require_writer(client_id, target.workspace)?;
                }
                let layout = registry.metadata.layout();
                if !layout.contains(target) {
                    return Err(target_gone());
                }
                registry.check_pane_available(client_id, target)?;
                if registry
                    .closing
                    .iter()
                    .any(|closing| closing.contains(target))
                {
                    return Err(input_busy());
                }
                let old_view = client
                    .view
                    .as_ref()
                    .filter(|view| view.location == target)
                    .map(|view| (view.viewport, view.input_mode));
                let client_resume_token = client.resume_token;
                let slot = registry
                    .slots
                    .get_mut(&target.pane)
                    .ok_or_else(target_gone)?;
                if slot.reserved {
                    return Err(busy());
                }
                slot.reserved = true;
                let cwd = saved_directory(&layout, target);
                Ok((
                    slot.terminal.clone(),
                    cwd,
                    old_view,
                    pane_writer,
                    client_resume_token,
                    SlotReservation::for_pane(workspaces.registry.clone(), target.pane),
                ))
            })
            .await?;

        let result = handle.restart(cwd).await;
        self.transaction(move |registry, _| {
            reservation.disarm();
            if let Some(slot) = registry.slots.get_mut(&target.pane) {
                slot.reserved = false;
            }
            let (new_id, new_route) = result?;
            if let Some(route) = new_route
                && let Some(client) = registry.clients.get_mut(&client_id)
                && client.generation == route.connection_generation
                && let Some((viewport, input_mode)) = old_view
            {
                client.view = Some(ClientView {
                    route,
                    location: target,
                    viewport,
                    input_mode,
                });
                if pane_writer {
                    registry.pane_claims.insert(
                        target.pane,
                        Claim {
                            client: client_id,
                            generation: route.writer_lease_generation,
                        },
                    );
                }
                if let Some(slot) = registry.slots.get_mut(&target.pane) {
                    slot.resume_token = client_resume_token.map(|token| (new_id, token));
                }
                registry.publish_client(client_id);
            }
            Ok((new_id, new_route))
        })
        .await
    }

    pub(crate) async fn reorder_tab(
        &self,
        route: InputRoute,
        workspace: Uuid,
        tab: Uuid,
        placement: TabPlacement,
    ) -> Reply<u64> {
        self.registry
            .request(move |registry| registry.reorder_tab(route, workspace, tab, placement))
            .await
    }

    pub(crate) async fn resize_hidden(&self, active: &Active) {
        let active = active.view();
        self.registry
            .request(move |registry| {
                registry.resize_hidden(
                    active.route.client_id,
                    active.viewport.content(),
                    Some(active.location.pane),
                );
                registry.record_view(&active);
            })
            .await
    }

    pub(crate) async fn preview_handles(
        &self,
        active: &Active,
        tab: Uuid,
    ) -> Vec<(Uuid, TerminalHandle)> {
        let active = active.view();
        self.registry
            .request(move |registry| registry.preview_handles(active.location, tab))
            .await
    }

    pub(crate) async fn switch(
        &self,
        old: &Active,
        destination: Destination,
    ) -> Reply<Option<Switched>> {
        let mut checked = None;
        let ReservedSwitch {
            location,
            terminal,
            spec,
            events,
            created_layout,
            mut reservation,
        } = loop {
            match self
                .reserve_switch(old, destination.clone(), checked.clone())
                .await
            {
                Ok(Some(reserved)) => break reserved,
                Ok(None) => return Ok(None),
                Err(ReservationError::Fault(fault)) => return Err(fault),
                Err(ReservationError::Recovery(_)) => {
                    unreachable!("selection does not offer recovery")
                }
                Err(ReservationError::Check(paths)) => {
                    checked = Some(Arc::new(paths.validate().await?))
                }
            }
        };
        let result = transition(old, terminal, location, spec, events).await;
        let client = old.route.client_id;
        self.transaction(move |registry, workspaces| {
            reservation.disarm();
            if let Some(slot) = registry.slots.get_mut(&location.pane) {
                slot.reserved = false;
            }
            if let Ok(switched) = &result {
                registry.record_view(&switched.active.view());
            } else {
                registry.remove_pane_claim(location.pane, client);
                if registry
                    .claims
                    .get(&location.workspace)
                    .is_some_and(|claim| claim.client == client)
                    && !workspaces.metadata.layout().contains(location)
                {
                    registry.claims.remove(&location.workspace);
                }
                if created_layout && !registry.has_live_at(location) {
                    if let Some(slot) = registry.slots.remove(&location.pane) {
                        registry.retired.push(slot.task);
                    }
                    let mut current = workspaces.metadata.layout();
                    if Arc::make_mut(&mut current)
                        .close(CloseTarget::Pane(location))
                        .is_ok()
                    {
                        registry.publish_layout(current, Vec::new());
                    }
                    if registry
                        .claims
                        .get(&location.workspace)
                        .is_some_and(|claim| claim.client == client)
                        && workspaces
                            .metadata
                            .layout()
                            .locate(Some(location.workspace), None)
                            .is_none()
                    {
                        registry.claims.remove(&location.workspace);
                    }
                }
            }
            result.map(Some)
        })
        .await
    }

    async fn reserve_switch(
        &self,
        old: &Active,
        destination: Destination,
        checked: Option<Arc<CheckedCwd>>,
    ) -> Reservation<Option<ReservedSwitch>> {
        let old = old.view();
        self.transaction(move |registry, workspaces| {
            registry.require_route(old.route)?;
            registry.sweep();
            let mut layout = workspaces.metadata.layout();
            let Some((location, launch)) =
                resolve_switch(registry, &mut layout, &old, destination, checked.as_deref())?
            else {
                return Ok(None);
            };
            if location == old.location {
                return Ok(None);
            }
            let client = old.route.client_id;
            let creates_workspace = workspaces
                .metadata
                .layout()
                .locate(Some(location.workspace), None)
                .is_none();
            let pane_writer = registry.clients[&client].keymap.pane_writer;
            let lease_generation = if pane_writer {
                registry.check_pane_available(client, location)?;
                old.route.writer_lease_generation
            } else if creates_workspace {
                registry.next_generation()?
            } else {
                registry.require_writer(client, location.workspace)?
            };
            let existed = workspaces.metadata.layout().contains(location);
            let mut reserved = workspaces.reserve_view(
                registry,
                &old,
                location,
                lease_generation,
                launch,
                !existed,
            )?;
            if creates_workspace && !pane_writer {
                registry.claims.insert(
                    location.workspace,
                    Claim {
                        client,
                        generation: lease_generation,
                    },
                );
                reserved.reservation.release_workspace_claim = Some((location.workspace, client));
            }
            if reserved.spec.launch.is_some() {
                registry.publish_layout(layout, Vec::new());
            }
            Ok(Some(reserved))
        })
        .await
    }

    pub(crate) async fn shutdown(&self) -> Result<()> {
        let (slots, mut workers) = timeout(
            COMMAND_TIMEOUT,
            self.registry.request(|registry| {
                (
                    std::mem::take(&mut registry.slots),
                    std::mem::take(&mut registry.retired),
                )
            }),
        )
        .await
        .context("workspace registry shutdown timed out")?;
        for slot in slots.into_values() {
            workers.push(slot.task);
        }
        shutdown_workers(workers, WORKSPACE_SHUTDOWN_TIMEOUT).await
    }
}

fn terminal_host_ended(error: &anyhow::Error) -> bool {
    corvid_protocol::is_endpoint_absent(error)
        || error.downcast_ref::<std::io::Error>().is_some_and(|error| {
            matches!(
                error.kind(),
                std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::UnexpectedEof
            )
        })
}

impl Registry {
    pub(crate) fn preview_handles(
        &self,
        location: Location,
        tab: Uuid,
    ) -> Vec<(Uuid, TerminalHandle)> {
        self.metadata
            .layout()
            .panes(location.workspace, tab)
            .into_iter()
            .filter(|pane| *pane != location)
            .filter_map(|pane| {
                let terminal = &self.slots.get(&pane.pane)?.terminal;
                terminal
                    .has_live_terminal()
                    .then(|| (pane.pane, terminal.clone()))
            })
            .collect()
    }

    fn has_live_at(&self, location: Location) -> bool {
        self.slots
            .get(&location.pane)
            .is_some_and(|slot| slot.terminal.has_live_terminal())
    }

    pub(crate) fn reorder_tab(
        &mut self,
        route: InputRoute,
        workspace: Uuid,
        tab: Uuid,
        placement: TabPlacement,
    ) -> Reply<u64> {
        self.require_route(route)?;
        let active = self.clients[&route.client_id]
            .view
            .as_ref()
            .expect("validated route");
        if workspace != active.location.workspace {
            return Err(writer_required());
        }
        self.require_pane_writer(route.client_id, active.location)?;
        self.require_publication()?;

        let affects_reorder = |id| id == tab || placement.anchor() == Some(id);
        if self.closing.iter().any(|target| {
            target.workspace() == workspace
                && match target {
                    CloseTarget::Workspace(_) => true,
                    CloseTarget::Tab { tab, .. } => affects_reorder(*tab),
                    CloseTarget::Pane(location) => affects_reorder(location.tab),
                }
        }) {
            return Err(input_busy());
        }

        let mut layout = self.metadata.layout();
        let current = Arc::make_mut(&mut layout)
            .workspaces
            .iter_mut()
            .find(|item| item.id == workspace)
            .ok_or_else(target_gone)?;
        if current
            .reorder_tab(tab, placement)
            .map_err(|_| target_gone())?
        {
            self.publish_layout(layout, Vec::new());
        }
        self.publication.sequence()
    }

    pub(crate) fn publish(&mut self, projections: Vec<Projection>) {
        self.commit(projections, None);
    }

    fn layout_projection_for(&self, layout: &Layout) -> Projection {
        let resumes = self.metadata.pane_resume_summaries(self.agents.providers());
        projection::named_layout_with_resumes(layout, &self.titles, &resumes)
    }

    fn layout_projection(&self) -> Projection {
        self.layout_projection_for(&self.metadata.layout())
    }

    fn publish_layout(&mut self, layout: Arc<Layout>, mut projections: Vec<Projection>) {
        self.restores
            .retain(|pane, _| layout.locations().any(|location| location.pane == *pane));
        projections.push(self.layout_projection_for(&layout));
        self.commit(projections, Some(layout));
    }

    fn commit(&mut self, mut projections: Vec<Projection>, layout: Option<Arc<Layout>>) {
        let layout_changed = layout.is_some();
        self.metadata.update(layout, std::iter::empty());
        if layout_changed {
            self.metadata.publish_display(&self.titles);
        }
        let previous = projections.len();
        projections.extend(self.agents.take_projections());
        if projections.len() != previous {
            self.metadata
                .publish_pending_input_panes(self.agents.pending_input_panes());
        }
        self.publication.commit(projections);
    }

    pub(crate) fn register_program_resume_terminal(&mut self, id: Uuid, pty_root_pid: Option<u32>) {
        self.program_resumes.register_terminal(id, pty_root_pid);
    }

    pub(crate) fn terminal_started(
        &mut self,
        id: Uuid,
        location: Location,
        host_version: Option<String>,
        host_outdated: bool,
    ) {
        if let Some(attempt) = self.restores.get(&location.pane)
            && attempt.is_failed()
        {
            self.restores.remove(&location.pane);
        }
        self.terminals.insert(id, location);
        self.terminal_hosts
            .insert(id, (host_version.clone(), host_outdated));
        self.publish(vec![terminal_projection(
            id,
            location,
            None,
            None,
            None,
            None,
            Vec::new(),
            host_version,
            host_outdated,
        )]);
    }

    pub(crate) fn record_terminal_observation(&mut self, id: Uuid, obs: RegistryObservation) {
        let Some(&location) = self.terminals.get(&id) else {
            return;
        };
        let mut emit_layout = false;
        let mut emit_terminal = false;

        if let Some(title) = obs.title {
            let titles = Arc::make_mut(&mut self.titles);
            if title.is_empty() {
                titles.remove(&location.pane);
            } else {
                titles.insert(location.pane, title);
            }
            self.metadata.publish_display(&self.titles);
            emit_layout = true;
        }

        let display = self.metadata.display();
        let mut status = display.program_statuses.get(&location.pane).cloned();
        let mut program_resume = display.program_resumes.get(&location.pane).cloned();
        let mut directory = display.reported_directories.get(&location.pane).cloned();
        let mut context = display.execution_contexts.get(&location.pane).cloned();
        let mut user_vars = display
            .user_vars
            .get(&location.pane)
            .cloned()
            .unwrap_or_default();

        if let Some(ctx) = obs.execution_context {
            self.metadata
                .publish_execution_context(location.pane, ctx.clone());
            context = ctx;
            emit_terminal = true;
        }

        if !obs.program_status_transitions.is_empty() {
            for item in &obs.program_status_transitions {
                self.agents
                    .record_program_status(id, location, item.as_ref());
            }
            self.sync_user_var_session(id, location, context.as_ref(), &user_vars);
            for item in &obs.program_status_transitions {
                if let Some(status_ref) = item.as_ref()
                    && let Some(sid) = status_ref
                        .session_id
                        .as_deref()
                        .filter(|sid| corvid_core::agent::valid_session_id(sid))
                    && let Some(provider_id) = self
                        .agents
                        .provider_id_for_terminal(id)
                        .filter(|pid| pid.as_str() != corvid_core::agent::ProviderId::TERMINAL)
                {
                    self.agents.record_session_id(
                        id,
                        location,
                        Some(provider_id.clone()),
                        Some(sid.to_owned()),
                    );
                    if self.can_persist_provider_session(
                        context.as_ref(),
                        &provider_id,
                        Some(status_ref.osc_7501),
                    ) {
                        self.metadata.observe_provider_session(
                            location,
                            Some((provider_id, sid.to_owned())),
                        );
                        emit_layout = true;
                    }
                }
            }
            status = obs.program_status_transitions.into_iter().last().flatten();
            self.metadata
                .publish_program_status(location.pane, status.clone());
            emit_terminal = true;
        }

        if let Some(dir) = obs.reported_directory {
            self.metadata
                .publish_reported_directory(location.pane, dir.clone());
            directory = dir;
            emit_terminal = true;
        }

        if let Some(vars) = obs.user_vars {
            self.metadata.publish_user_vars(location.pane, vars.clone());
            if self.sync_user_var_session(id, location, context.as_ref(), &vars) {
                emit_layout = true;
            }
            user_vars = vars;
            emit_terminal = true;
        }

        if let Some(cwd) = obs.cwd {
            self.record_cwd(id, &cwd, CwdSource::ProcessDirectory);
        }

        if !obs.program_resume_events.is_empty()
            || (obs.sweep_program_resumes && self.program_resumes.has_records(id))
        {
            let is_nested_remote = corvid_protocol::execution_context::is_nested_remote(
                context.as_ref(),
                workspaces_local_hostname(),
            );
            let fallback_cwd = self
                .metadata
                .layout()
                .last_cwd(location)
                .and_then(|obs| crate::runtime::platform::decode_os_string(&obs.path))
                .map(PathBuf::from)
                .filter(|path| path.is_absolute());
            let terminal_provider = self.agents.provider_id_for_terminal(id);
            let now = std::time::Instant::now();
            let mut next_resume: Option<Option<crate::sync::metadata::SavedProgramResume>> = None;
            let mut explicit_clear = false;
            for event in obs.program_resume_events {
                let is_clear = matches!(event, corvid_vt::ProgramResumeEvent::Cleared { .. });
                if let Some(updated) = self.program_resumes.apply_event(
                    id,
                    event,
                    is_nested_remote,
                    fallback_cwd.as_ref(),
                    terminal_provider.as_ref(),
                    self.agents.providers(),
                    now,
                ) {
                    if is_clear && updated.is_none() {
                        explicit_clear = true;
                    } else if updated.is_some() {
                        explicit_clear = false;
                    }
                    next_resume = Some(updated);
                }
            }
            if obs.sweep_program_resumes
                && let Some(updated) = self.program_resumes.sweep_exited_owners(id, now)
            {
                next_resume = Some(updated);
            }
            if let Some(updated) = next_resume {
                let next_summary = updated.as_ref().map(|saved| saved.summary());
                let meta_changed = if explicit_clear && updated.is_none() {
                    self.metadata.clear_pane_resume_records(location.pane)
                } else {
                    self.metadata.observe_program_resume(location, updated)
                };
                if next_summary != program_resume {
                    self.metadata
                        .publish_program_resume(location.pane, next_summary.clone());
                    program_resume = next_summary;
                    emit_terminal = true;
                }
                if meta_changed {
                    emit_layout = true;
                }
            }
        }

        let notif_changed = !obs.notifications.is_empty()
            && self
                .agents
                .record_terminal_notifications(id, location, &obs.notifications);

        if emit_layout || emit_terminal || notif_changed {
            let mut projections = Vec::new();
            if emit_layout {
                projections.push(self.layout_projection());
            }
            if emit_terminal {
                let (host_version, host_outdated) =
                    self.terminal_hosts.get(&id).cloned().unwrap_or_default();
                projections.push(terminal_projection(
                    id,
                    location,
                    status,
                    program_resume,
                    directory,
                    context,
                    user_vars,
                    host_version,
                    host_outdated,
                ));
            }
            self.publish(projections);
        }
    }

    #[cfg(test)]
    pub(crate) fn record_program_status(
        &mut self,
        id: Uuid,
        status: Option<corvid_protocol::wire::ProgramStatus>,
    ) {
        self.record_program_status_transitions(id, vec![status]);
    }

    #[cfg(test)]
    pub(crate) fn record_program_status_transitions(
        &mut self,
        id: Uuid,
        transitions: Vec<Option<corvid_protocol::wire::ProgramStatus>>,
    ) {
        if transitions.is_empty() {
            return;
        }
        let Some(&location) = self.terminals.get(&id) else {
            return;
        };
        let display = self.metadata.display();
        let directory = display.reported_directories.get(&location.pane).cloned();
        let context = display.execution_contexts.get(&location.pane).cloned();
        let user_vars = display
            .user_vars
            .get(&location.pane)
            .cloned()
            .unwrap_or_default();
        for status in &transitions {
            self.agents
                .record_program_status(id, location, status.as_ref());
        }
        self.sync_user_var_session(id, location, context.as_ref(), &user_vars);
        for status in &transitions {
            if let Some(status_ref) = status.as_ref()
                && let Some(sid) = status_ref
                    .session_id
                    .as_deref()
                    .filter(|sid| corvid_core::agent::valid_session_id(sid))
                && let Some(provider_id) = self
                    .agents
                    .provider_id_for_terminal(id)
                    .filter(|pid| pid.as_str() != corvid_core::agent::ProviderId::TERMINAL)
            {
                self.agents.record_session_id(
                    id,
                    location,
                    Some(provider_id.clone()),
                    Some(sid.to_owned()),
                );
                if self.can_persist_provider_session(
                    context.as_ref(),
                    &provider_id,
                    Some(status_ref.osc_7501),
                ) {
                    self.metadata
                        .observe_provider_session(location, Some((provider_id, sid.to_owned())));
                }
            }
        }
        let final_status = transitions.into_iter().last().flatten();
        self.metadata
            .publish_program_status(location.pane, final_status.clone());
        let (host_version, host_outdated) =
            self.terminal_hosts.get(&id).cloned().unwrap_or_default();
        let program_resume = display.program_resumes.get(&location.pane).cloned();
        self.publish(vec![terminal_projection(
            id,
            location,
            final_status,
            program_resume,
            directory,
            context,
            user_vars,
            host_version,
            host_outdated,
        )]);
    }

    pub(crate) fn record_terminal_input(&mut self, id: Uuid) {
        if self.terminals.contains_key(&id) && self.agents.record_terminal_input(id) {
            self.publish(Vec::new());
        }
    }

    #[cfg(test)]
    pub(crate) fn record_execution_context(
        &mut self,
        id: Uuid,
        context: Option<corvid_protocol::wire::ExecutionContext>,
    ) {
        let Some(&location) = self.terminals.get(&id) else {
            return;
        };
        let display = self.metadata.display();
        let status = display.program_statuses.get(&location.pane).cloned();
        let program_resume = display.program_resumes.get(&location.pane).cloned();
        let directory = display.reported_directories.get(&location.pane).cloned();
        let user_vars = display
            .user_vars
            .get(&location.pane)
            .cloned()
            .unwrap_or_default();
        self.metadata
            .publish_execution_context(location.pane, context.clone());
        let (host_version, host_outdated) =
            self.terminal_hosts.get(&id).cloned().unwrap_or_default();
        self.publish(vec![terminal_projection(
            id,
            location,
            status,
            program_resume,
            directory,
            context,
            user_vars,
            host_version,
            host_outdated,
        )]);
    }

    #[cfg(test)]
    pub(crate) fn record_user_vars(
        &mut self,
        id: Uuid,
        user_vars: Vec<corvid_protocol::wire::UserVar>,
    ) {
        let Some(&location) = self.terminals.get(&id) else {
            return;
        };
        let display = self.metadata.display();
        let status = display.program_statuses.get(&location.pane).cloned();
        let program_resume = display.program_resumes.get(&location.pane).cloned();
        let directory = display.reported_directories.get(&location.pane).cloned();
        let context = display.execution_contexts.get(&location.pane).cloned();
        self.metadata
            .publish_user_vars(location.pane, user_vars.clone());
        self.sync_user_var_session(id, location, context.as_ref(), &user_vars);
        let (host_version, host_outdated) =
            self.terminal_hosts.get(&id).cloned().unwrap_or_default();
        self.publish(vec![terminal_projection(
            id,
            location,
            status,
            program_resume,
            directory,
            context,
            user_vars,
            host_version,
            host_outdated,
        )]);
    }

    fn can_persist_provider_session(
        &self,
        context: Option<&corvid_protocol::wire::ExecutionContext>,
        provider_id: &corvid_core::agent::ProviderId,
        osc_7501: Option<bool>,
    ) -> bool {
        if corvid_protocol::execution_context::is_nested_remote(
            context,
            workspaces_local_hostname(),
        ) {
            return false;
        }
        if osc_7501 == Some(false) {
            return false;
        }
        self.agents.providers().contains_id(provider_id)
    }

    fn sync_user_var_session(
        &mut self,
        id: Uuid,
        location: Location,
        context: Option<&corvid_protocol::wire::ExecutionContext>,
        user_vars: &[corvid_protocol::wire::UserVar],
    ) -> bool {
        let Some((session_id, explicit_provider)) = extract_session_user_vars(user_vars) else {
            return false;
        };
        match session_id {
            None => {
                self.agents.record_session_id(id, location, None, None);
                if !corvid_protocol::execution_context::is_nested_remote(
                    context,
                    workspaces_local_hostname(),
                ) {
                    self.metadata.observe_provider_session(location, None);
                    return true;
                }
                false
            }
            Some(session_id) => {
                if !corvid_core::agent::valid_session_id(session_id) {
                    return false;
                }
                let provider_id = explicit_provider
                    .filter(|raw| !raw.trim().is_empty())
                    .and_then(|raw| self.agents.providers().resolve_osc_app(raw).1)
                    .filter(|pid| pid.as_str() != corvid_core::agent::ProviderId::TERMINAL)
                    .or_else(|| self.agents.provider_id_for_terminal(id));
                let Some(provider_id) = provider_id else {
                    return false;
                };
                self.agents.record_session_id(
                    id,
                    location,
                    Some(provider_id.clone()),
                    Some(session_id.to_owned()),
                );
                if self.can_persist_provider_session(context, &provider_id, None) {
                    self.metadata.observe_provider_session(
                        location,
                        Some((provider_id, session_id.to_owned())),
                    );
                    return true;
                }
                false
            }
        }
    }

    pub(crate) fn record_cwd(&self, terminal: Uuid, cwd: &Path, source: CwdSource) {
        let Some(&location) = self.terminals.get(&terminal) else {
            return;
        };
        let path = cwd.as_os_str().as_encoded_bytes();
        let mut layout = self.metadata.layout();
        if layout
            .last_cwd(location)
            .is_some_and(|saved| saved.path == path)
        {
            return;
        }

        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let observation = CwdObservation {
            path: path.to_vec(),
            observed_unix_ms: u64::try_from(time.as_millis()).unwrap_or(u64::MAX),
            source,
        };
        if Arc::make_mut(&mut layout)
            .record_cwd(location, observation.clone())
            .is_ok()
        {
            self.metadata.update(Some(layout), std::iter::empty());
            self.metadata
                .refresh_saved_session_cwd(location, observation);
            self.metadata.publish_display(&self.titles);
        }
    }

    #[cfg(test)]
    pub(crate) fn terminal_closed(&mut self, id: Uuid, association: Option<Uuid>) {
        self.terminal_closed_with_exit(id, association, false);
    }

    pub(crate) fn terminal_closed_with_exit(
        &mut self,
        id: Uuid,
        _association: Option<Uuid>,
        clean_exit: bool,
    ) {
        if let Some(record) = self.agents.retire_osc_terminal(id, self.epoch) {
            self.metadata.update(None, std::iter::once(record));
        }
        let clear_resume = self.program_resumes.terminal_closed(id, clean_exit);
        self.terminal_hosts.remove(&id);
        if let Some(location) = self.terminals.remove(&id) {
            self.metadata.publish_program_status(location.pane, None);
            self.metadata.publish_program_resume(location.pane, None);
            self.metadata
                .publish_reported_directory(location.pane, None);
            self.metadata.publish_execution_context(location.pane, None);
            self.metadata.publish_user_vars(location.pane, Vec::new());
            if clear_resume {
                self.metadata.clear_program_resume(location.pane);
            }
            if self.titles.contains_key(&location.pane) {
                Arc::make_mut(&mut self.titles).remove(&location.pane);
                self.metadata.publish_display(&self.titles);
            }
        }
        let mut projections = vec![(Group::Terminal(id), Vec::new()), self.layout_projection()];
        let mut cleared = Vec::new();
        for (client_id, client) in &mut self.clients {
            if client
                .view
                .as_ref()
                .is_some_and(|view| view.route.terminal_id == id)
            {
                if let Some(view) = &client.view {
                    self.pane_claims.remove(&view.location.pane);
                }
                client.view = None;
                cleared.push(*client_id);
            }
        }
        projections.extend(
            cleared
                .into_iter()
                .map(|client| self.client_projection(client)),
        );
        self.publish(projections);
    }

    fn record_view(&mut self, active: &View) {
        if self.set_view(active) {
            self.publish_client(active.route.client_id);
        }
    }

    fn set_view(&mut self, active: &View) -> bool {
        let route = active.route;
        let view = self
            .terminals
            .contains_key(&route.terminal_id)
            .then_some(ClientView {
                route,
                location: active.location,
                viewport: active.viewport.outer,
                input_mode: InputMode::Passthrough,
            });
        if let Some(client) = self.clients.get_mut(&route.client_id)
            && client.generation == route.connection_generation
        {
            if view.is_some()
                && let Some(slot) = self.slots.get_mut(&active.location.pane)
            {
                slot.resume_token = client.resume_token.map(|token| (route.terminal_id, token));
            }
            if view.is_some() {
                let layout = self.metadata.layout();
                client.tabs.retain(|_, location| layout.contains(*location));
                client
                    .workspaces
                    .retain(|_, location| layout.contains(*location));
                client.tabs.insert(active.location.tab, active.location);
                client
                    .workspaces
                    .insert(active.location.workspace, active.location);
            }
            client.view = view;
            self.pane_claims.retain(|pane, claim| {
                claim.client != route.client_id || *pane == active.location.pane
            });
            return true;
        }
        false
    }

    pub(crate) fn record_input_mode(&mut self, route: InputRoute, mode: InputMode) {
        if let Some(view) = self
            .clients
            .get_mut(&route.client_id)
            .and_then(|client| client.view.as_mut())
            && view.route == route
            && view.input_mode != mode
        {
            view.input_mode = mode;
            self.publish_client(route.client_id);
        }
    }

    fn publish_client(&mut self, client: Uuid) {
        self.publish(vec![self.client_projection(client)]);
    }

    fn client_projection(&self, client: Uuid) -> Projection {
        let entries = self
            .client_state(client)
            .map(|state| projection::entry(EntityBody::Client(state)))
            .into_iter()
            .collect();
        (Group::Client(client), entries)
    }

    fn client_state(&self, id: Uuid) -> Option<ClientState> {
        let client = self.clients.get(&id)?;
        let view = client.view.as_ref();
        let mut writer_leases: Vec<_> = self
            .claims
            .iter()
            .filter(|(_, claim)| claim.client == id)
            .map(|(workspace, claim)| WriterLeaseState {
                workspace_id: workspace.to_string(),
                generation: claim.generation,
            })
            .collect();
        writer_leases.sort_by(|first, second| first.workspace_id.cmp(&second.workspace_id));
        let viewport = |view: &ClientView| WireViewport {
            cols: u32::from(view.viewport.cols.get()),
            rows: u32::from(view.viewport.rows.get()),
            cell_width_px: None,
            cell_height_px: None,
        };
        let mode = |view: &ClientView| match view.input_mode {
            InputMode::Passthrough => TuiInputMode::Passthrough as i32,
            InputMode::Command => TuiInputMode::Command as i32,
        };
        let legacy = view.filter(|_| !client.keymap.pane_writer);
        Some(ClientState {
            client_id: id.to_string(),
            connection_generation: client.generation,
            terminal_id: legacy.map(|view| view.route.terminal_id.to_string()),
            selection: legacy.map(|view| projection::selection(view.location)),
            view_revision: legacy.map(|view| view.route.view_revision),
            viewport: legacy.map(viewport),
            writer_leases,
            bindings: self.controllers.bindings(id),
            input_mode: legacy.map(mode),
            keymap: Some(ClientKeymap {
                tabs: client.keymap.tabs,
                pairing: client.keymap.pairing,
                panes: client.keymap.panes,
            }),
            pane_writer_view: view.filter(|_| client.keymap.pane_writer).map(|view| {
                PaneWriterView {
                    terminal_id: view.route.terminal_id.to_string(),
                    selection: Some(projection::selection(view.location)),
                    view_revision: view.route.view_revision,
                    viewport: Some(viewport(view)),
                    input_mode: mode(view),
                    lease_generation: view.route.writer_lease_generation,
                }
            }),
        })
    }

    fn resize_hidden(&self, client: Uuid, viewport: Viewport, visible: Option<Uuid>) {
        for (pane, slot) in &self.slots {
            if Some(*pane) != visible
                && !slot.reserved
                && self
                    .claims
                    .get(&slot.workspace)
                    .is_some_and(|claim| claim.client == client)
            {
                slot.terminal.resize_hidden(viewport);
            }
        }
    }

    pub(crate) fn live_tab(&self, layout: &Layout, workspace: Uuid, tab: Uuid) -> Option<Location> {
        layout
            .panes(workspace, tab)
            .into_iter()
            .find(|pane| self.has_live_at(*pane))
    }
}

#[derive(Default)]
pub(crate) struct RegistryObservation {
    pub(crate) title: Option<String>,
    pub(crate) program_status_transitions: Vec<Option<corvid_protocol::wire::ProgramStatus>>,
    pub(crate) reported_directory: Option<Option<corvid_protocol::wire::ReportedDirectory>>,
    pub(crate) execution_context: Option<Option<corvid_protocol::wire::ExecutionContext>>,
    pub(crate) user_vars: Option<Vec<corvid_protocol::wire::UserVar>>,
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) notifications: Vec<corvid_protocol::wire::TerminalNotification>,
    pub(crate) program_resume_events: Vec<corvid_vt::ProgramResumeEvent>,
    pub(crate) sweep_program_resumes: bool,
}

impl RegistryObservation {
    pub(crate) fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.program_status_transitions.is_empty()
            && self.reported_directory.is_none()
            && self.execution_context.is_none()
            && self.user_vars.is_none()
            && self.cwd.is_none()
            && self.notifications.is_empty()
            && self.program_resume_events.is_empty()
            && !self.sweep_program_resumes
    }
}

#[allow(clippy::too_many_arguments)]
fn terminal_projection(
    id: Uuid,
    location: Location,
    program_status: Option<corvid_protocol::wire::ProgramStatus>,
    program_resume: Option<corvid_protocol::wire::ProgramResumeInfo>,
    reported_directory: Option<corvid_protocol::wire::ReportedDirectory>,
    execution_context: Option<corvid_protocol::wire::ExecutionContext>,
    user_vars: Vec<corvid_protocol::wire::UserVar>,
    host_version: Option<String>,
    host_outdated: bool,
) -> Projection {
    let state = TerminalState {
        terminal_id: id.to_string(),
        location: Some(projection::selection(location)),
        program_status,
        program_resume,
        reported_directory,
        execution_context,
        user_vars,
        host_version,
        host_outdated,
    };
    (
        Group::Terminal(id),
        vec![projection::entry(EntityBody::Terminal(state))],
    )
}

async fn open_pane(
    terminal: TerminalHandle,
    location: Location,
    spec: AttachSpec,
    receiver: mpsc::Receiver<Event>,
) -> Reply<Active> {
    let viewport = spec.viewport;
    let terminal_colors = spec.terminal_colors.clone();
    let route = timeout(COMMAND_TIMEOUT, terminal.attach(spec))
        .await
        .map_err(|_| ProtocolFault::new("Timeout", "terminal attach timed out"))??;
    Ok(Active {
        location,
        viewport,
        route,
        terminal,
        events: receiver,
        resume_token: None,
        terminal_colors,
    })
}

async fn transition(
    old: &Active,
    terminal: TerminalHandle,
    location: Location,
    spec: AttachSpec,
    events: mpsc::Receiver<Event>,
) -> Reply<Switched> {
    let active = open_pane(terminal, location, spec, events).await?;
    let paste_discarded = old.terminal.fence(old.route).await?;
    active
        .terminal
        .activate(active.route, active.viewport)
        .await?;
    Ok(Switched {
        active,
        paste_discarded,
    })
}

fn target_gone() -> ProtocolFault {
    ProtocolFault::new("TargetGone", "workspace or tab does not exist")
}

fn disconnect_client(signal: &mut Option<oneshot::Sender<()>>) -> bool {
    signal.take().is_some_and(|signal| signal.send(()).is_ok())
}

fn busy() -> ProtocolFault {
    ProtocolFault::new("WorkspaceBusy", "pane or workspace already has a writer")
}

fn resume_pending() -> ProtocolFault {
    ProtocolFault::new(
        "WriterResumePending",
        "waiting for the terminal input route to settle",
    )
}

fn input_busy() -> ProtocolFault {
    ProtocolFault::new("InputBusy", "the layout is changing")
}

fn writer_required() -> ProtocolFault {
    ProtocolFault::new(
        "WriterRequired",
        "claim the destination workspace before switching",
    )
}

fn limit() -> ProtocolFault {
    ProtocolFault::new("LimitExceeded", "terminal worker limit reached")
}

fn invalid_layout() -> ProtocolFault {
    ProtocolFault::new(
        "InvalidMessage",
        "invalid workspace label, tab label, or layout size",
    )
}

fn extract_session_user_vars(
    vars: &[corvid_protocol::wire::UserVar],
) -> Option<(Option<&str>, Option<&str>)> {
    let mut primary_session = None;
    let mut fallback_session = None;
    let mut provider = None;
    for var in vars {
        if var.key.eq_ignore_ascii_case("corvid_session_id") {
            primary_session = Some(var.value.trim());
        } else if var.key.eq_ignore_ascii_case("agent_session_id") {
            fallback_session = Some(var.value.trim());
        } else if var.key.eq_ignore_ascii_case("corvid_provider_id") {
            provider = Some(var.value.trim());
        }
    }
    let session = primary_session.or(fallback_session)?;
    let session = (!session.is_empty()).then_some(session);
    Some((session, provider))
}

async fn shutdown_workers(workers: Vec<Task>, limit: Duration) -> Result<()> {
    let mut pending: FuturesUnordered<_> = workers.into_iter().map(Task::finish).collect();
    let drain = async {
        while let Some(result) = pending.next().await {
            result?;
        }
        Ok::<(), anyhow::Error>(())
    };
    match timeout(limit, drain).await {
        Ok(result) => result,
        Err(_) => anyhow::bail!(
            "workspace terminal shutdown timed out ({} worker(s) remaining)",
            pending.len()
        ),
    }
}

#[cfg(test)]
mod observation_tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use corvid_core::layout::Layout;
    use corvid_protocol::wire::{ProgramPhase, ProgramStatus};
    use uuid::Uuid;

    use super::{
        Agents, Controllers, MetadataUpdates, Publication, Registry, RegistryObservation,
        projection,
    };

    #[test]
    fn batched_observation_updates_all_fields_in_one_sequence_bump() {
        let layout = Layout::empty_terminal();
        let location = layout.primary().expect("primary");
        let metadata = MetadataUpdates::in_memory(layout.clone());
        let mut registry = Registry {
            agents: Agents::default(),
            metadata: metadata.clone(),
            publication: Publication::seed(projection::layout(&layout)),
            titles: Arc::default(),
            terminals: HashMap::new(),
            terminal_hosts: HashMap::new(),
            clients: HashMap::new(),
            controllers: Controllers::default(),
            generation: 0,
            claims: HashMap::new(),
            pane_claims: HashMap::new(),
            closing: Vec::new(),
            slots: HashMap::new(),
            retired: Vec::new(),
            restores: HashMap::new(),
            program_resumes: crate::agents::program_resume::ProgramResumeTracker::default(),
            epoch: Uuid::new_v4(),
        };
        let terminal_id = Uuid::new_v4();
        registry.terminal_started(terminal_id, location, None, false);
        let seq_before = registry.publication.sequence().unwrap();

        let obs = RegistryObservation {
            title: Some("Batched Title".to_owned()),
            program_status_transitions: vec![Some(ProgramStatus {
                phase: ProgramPhase::Working as i32,
                app: "claude".to_owned(),
                osc_7501: true,
                ..Default::default()
            })],
            ..RegistryObservation::default()
        };
        assert!(!obs.is_empty());
        registry.record_terminal_observation(terminal_id, obs);

        assert_eq!(registry.publication.sequence().unwrap(), seq_before + 1);
        assert_eq!(
            registry.titles.get(&location.pane).map(String::as_str),
            Some("Batched Title")
        );
        assert_eq!(
            metadata
                .display()
                .program_statuses
                .get(&location.pane)
                .map(|s| s.app.as_str()),
            Some("claude")
        );
    }
}

#[cfg(test)]
mod shutdown_tests {
    use std::time::Duration;

    use corvid_async::oneshot;

    use super::shutdown_workers;
    use crate::runtime::executor::{spawn, spawn_worker};

    #[test]
    fn shutdown_workers_drains_finished_workers_and_reports_remaining_on_timeout() {
        let runtime = compio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let immediate = spawn(async {});
            shutdown_workers(vec![immediate], Duration::from_secs(1))
                .await
                .unwrap();

            let (release, released) = oneshot::channel::<()>();
            let blocked = spawn_worker(move || {
                let _ = released.blocking_recv();
            });
            let error = shutdown_workers(vec![blocked], Duration::from_millis(50))
                .await
                .unwrap_err();
            let _ = release.send(());
            assert!(
                error
                    .to_string()
                    .contains("workspace terminal shutdown timed out (1 worker(s) remaining)"),
                "unexpected error: {error:#}"
            );
        });
    }
}

#[cfg(test)]
mod restart_tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use corvid_core::layout::Layout;
    use uuid::Uuid;

    use super::{Agents, Controllers, MetadataUpdates, Publication, Registry, projection};

    #[test]
    fn registry_terminal_started_projects_host_version_and_outdated_flag() {
        let layout = Layout::empty_terminal();
        let initial = layout.primary().expect("initial pane");
        let metadata = MetadataUpdates::in_memory(layout.clone());
        let mut registry = Registry {
            agents: Agents::default(),
            metadata,
            publication: Publication::seed(projection::layout(&layout)),
            titles: Arc::default(),
            terminals: HashMap::new(),
            terminal_hosts: HashMap::new(),
            clients: HashMap::new(),
            controllers: Controllers::default(),
            generation: 0,
            claims: HashMap::new(),
            pane_claims: HashMap::new(),
            closing: Vec::new(),
            slots: HashMap::new(),
            retired: Vec::new(),
            restores: HashMap::new(),
            program_resumes: crate::agents::program_resume::ProgramResumeTracker::default(),
            epoch: Uuid::new_v4(),
        };
        let old_id = Uuid::new_v4();
        registry.terminal_started(old_id, initial, Some("0.8.2".into()), true);
        assert_eq!(
            registry.terminal_hosts.get(&old_id),
            Some(&(Some("0.8.2".into()), true))
        );
        registry.terminal_closed(old_id, None);
        assert!(!registry.terminal_hosts.contains_key(&old_id));

        let new_id = Uuid::new_v4();
        registry.terminal_started(
            new_id,
            initial,
            Some(env!("CARGO_PKG_VERSION").into()),
            false,
        );
        assert_eq!(
            registry.terminal_hosts.get(&new_id),
            Some(&(Some(env!("CARGO_PKG_VERSION").into()), false))
        );
    }

    #[compio::test]
    async fn slot_reservation_drop_releases_reserved_flag_and_restart_keeps_view_and_claim() {
        use super::{SlotReservation, Workspaces};
        use crate::terminal::Keymap;
        use corvid_core::Viewport;

        let layout = Layout::empty_terminal();
        let location = layout.primary().unwrap();
        let metadata = MetadataUpdates::in_memory(layout);
        let workspaces = Workspaces::new(metadata);
        let client_id = Uuid::new_v4();
        let (focus_tx, _focus_rx) = corvid_async::mpsc::channel(1);
        let active = workspaces
            .attach(
                client_id,
                super::AttachTarget {
                    workspace: None,
                    tab: None,
                    pane: None,
                    new_workspace: None,
                    workspace_directory: None,
                    new_tab: None,
                    fallback_directory: None,
                    keymap: Keymap {
                        pane_writer: true,
                        ..Default::default()
                    },
                    viewport: super::TuiViewport {
                        outer: Viewport::new(80, 24).unwrap(),
                        status_bar: false,
                        cell_width_px: 0,
                        cell_height_px: 0,
                    },
                    launch: Some(crate::terminal::Launch::default()),
                    take_over: false,
                    resume_token: None,
                    expected_terminal: None,
                    agent_run: None,
                    issue_resume_token: true,
                    offer_recovery: false,
                    terminal_colors: None,
                },
                focus_tx,
                None,
            )
            .await
            .expect("attach");
        let old_id = active.route.terminal_id;
        assert!(active.resume_token.is_some());

        // B-08: Dropping an armed SlotReservation clears slot.reserved cleanly.
        workspaces
            .registry
            .request(move |registry| {
                registry.slots.get_mut(&location.pane).unwrap().reserved = true;
            })
            .await;
        let guard = SlotReservation::for_pane(workspaces.registry.clone(), location.pane);
        drop(guard);
        let reserved_after_drop = workspaces
            .registry
            .request(move |registry| registry.slots[&location.pane].reserved)
            .await;
        assert!(!reserved_after_drop);

        // B-02: restart_terminal preserves client.view, pane_claims, and resume_token.
        let (new_id, new_route) = workspaces
            .restart_terminal(client_id, location)
            .await
            .expect("restart_terminal");
        assert_ne!(new_id, old_id);
        let new_route = new_route.expect("active writer route");
        let (view_ok, claim_ok, token_ok) = workspaces
            .registry
            .request(move |registry| {
                let view_ok = registry.clients[&client_id]
                    .view
                    .as_ref()
                    .is_some_and(|v| v.route == new_route && v.location == location);
                let claim_ok = registry
                    .pane_claims
                    .get(&location.pane)
                    .is_some_and(|c| c.client == client_id);
                let token_ok = registry.slots[&location.pane]
                    .resume_token
                    .is_some_and(|(tid, _)| tid == new_id);
                (view_ok, claim_ok, token_ok)
            })
            .await;
        assert!(view_ok, "client.view should be restored after restart");
        assert!(claim_ok, "pane_claims should be restored after restart");
        assert!(token_ok, "slot.resume_token should follow new terminal_id");

        drop(active);
        workspaces.release(client_id).await;
        workspaces.shutdown().await.unwrap();
    }
}
