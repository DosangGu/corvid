mod actor;
mod close;
mod controllers;
mod focus;
mod restore;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::executor::time::timeout;
use crate::executor::{Task, blocking};
use anyhow::{Context, Result};
use corvid_async::{mpsc, oneshot};
use corvid_core::agent::Provider;
use corvid_core::layout::{
    Axis, CloseTarget, CwdObservation, CwdSource, Layout, Location, TabPlacement,
};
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
use crate::metadata::MetadataUpdates;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::process::{self, ProbeBudget};
use crate::projection;
use crate::provider_registry::ProviderRegistry;
use crate::publication::{Capture, Group, Projection, Publication};
use crate::terminal::{
    AttachSpec, Event, HostConfig, InputMode, Keymap, Launch, LaunchScope, RetainedTerminal,
    TabCommand, TerminalHandle, TuiViewport,
};

use actor::RegistryActor;
pub(crate) use actor::WeakRegistry;
pub(crate) use close::Closed;
pub(crate) use controllers::ControllerCommand;
use controllers::Controllers;
pub(crate) use focus::{FocusDispatch, FocusRecovery};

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
struct View {
    location: Location,
    viewport: TuiViewport,
    route: InputRoute,
}

impl Active {
    fn view(&self) -> View {
        View {
            location: self.location,
            viewport: self.viewport,
            route: self.route,
        }
    }
}

#[derive(Clone)]
pub(crate) enum LaunchTarget {
    CreateTab(String),
    Split(Axis),
    SplitPane(Uuid, Axis),
    Open(Location),
}

#[derive(Clone)]
pub(crate) enum Destination {
    Exact(Location),
    Open(Location, Option<Provider>),
    CreateWorkspace(String, Option<Vec<u8>>),
    CreateTab(String, Option<Provider>),
    Split(Axis, Option<Provider>),
    SplitPane(Uuid, Axis, Option<Provider>),
    LaunchAgentId {
        target: LaunchTarget,
        provider: Provider,
        program: String,
        label: String,
    },
    Tab(TabCommand),
}

pub(crate) struct Switched {
    pub(crate) active: Active,
    pub(crate) paste_discarded: bool,
}

pub(super) struct SlotReservation {
    registry: RegistryActor,
    pane: Uuid,
    release_pane_claim: Option<Uuid>,
    release_all_claims: Option<Uuid>,
    cleanup_created_layout: Option<Location>,
    armed: bool,
}

impl SlotReservation {
    fn for_pane(registry: RegistryActor, pane: Uuid) -> Self {
        Self {
            registry,
            pane,
            release_pane_claim: None,
            release_all_claims: None,
            cleanup_created_layout: None,
            armed: true,
        }
    }

    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for SlotReservation {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let pane = self.pane;
        let release_pane_claim = self.release_pane_claim;
        let release_all_claims = self.release_all_claims;
        let cleanup_created_layout = self.cleanup_created_layout;
        self.registry.defer(move |registry| {
            if let Some(slot) = registry.slots.get_mut(&pane) {
                slot.reserved = false;
            }
            if let Some(client) = release_pane_claim {
                registry.remove_pane_claim(pane, client);
            }
            if let Some(client) = release_all_claims {
                registry.release_claims(client);
            }
            if let Some(location) = cleanup_created_layout
                && !registry.has_live_at(location)
            {
                if let Some(slot) = registry.slots.remove(&location.pane) {
                    registry.retired.push(slot.task);
                }
                let mut current = registry.metadata.layout();
                if Arc::make_mut(&mut current)
                    .close(CloseTarget::Pane(location))
                    .is_ok()
                {
                    registry.publish_layout(current, Vec::new());
                }
            }
        });
    }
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
    #[allow(dead_code)]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    notices: Option<mpsc::Sender<Provider>>,
}

struct ClientView {
    route: InputRoute,
    location: Location,
    viewport: Viewport,
    input_mode: InputMode,
}

#[derive(Clone, Copy)]
struct Claim {
    client: Uuid,
    generation: u64,
}

struct Slot {
    workspace: Uuid,
    terminal: TerminalHandle,
    task: Task,
    reserved: bool,
    // Keep the last writer's token while this PTY is detached so a lost attach
    // reply can be retried with the same token.
    resume_token: Option<(Uuid, Uuid)>,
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
        let publication = Publication::seed(projection::layout(&metadata.layout()));
        Self {
            registry: RegistryActor::start(Registry {
                agents: Agents::with_providers(providers),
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
            }),
            metadata,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            boot_id: process::boot_id(),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            probes: Arc::new(ProbeBudget::default()),
            host: None,
            agent_launcher_enabled: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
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
        #[cfg(any(target_os = "linux", target_os = "macos"))] notices: Option<
            mpsc::Sender<Provider>,
        >,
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
                                #[cfg(any(target_os = "linux", target_os = "macos"))]
                                notices,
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
        if target.new_workspace.is_some() || target.new_tab.is_some() {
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
                cleanup_created_layout: None,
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

    pub(crate) async fn disconnect_others(&self, active: &Active) -> Reply<u32> {
        let active = active.view();
        self.registry
            .request(move |registry| {
                let caller = active.route.client_id;
                let workspace = active.location.workspace;
                registry.require_route(active.route)?;
                registry.require_pane_writer(caller, active.location)?;
                let mut count = 0;
                for (id, client) in &mut registry.clients {
                    if *id != caller
                        && client
                            .view
                            .as_ref()
                            .is_some_and(|view| view.location.workspace == workspace)
                    {
                        count += u32::from(disconnect_client(&mut client.disconnect));
                    }
                }
                Ok(count)
            })
            .await
    }

    pub(crate) async fn release(&self, client: Uuid) {
        self.registry
            .request(move |registry| {
                registry.release_claims(client);
                registry.controllers.disconnect(client);
                if registry.clients.remove(&client).is_some() {
                    registry.publish(vec![(Group::Client(client), Vec::new())]);
                }
            })
            .await
    }

    pub(crate) async fn claim(
        &self,
        client: Uuid,
        workspace: Uuid,
        viewport: Viewport,
    ) -> Reply<u64> {
        self.registry
            .request(move |registry| {
                if registry
                    .metadata
                    .layout()
                    .locate(Some(workspace), None)
                    .is_none()
                {
                    return Err(target_gone());
                }
                if registry.clients[&client].keymap.pane_writer {
                    registry.check_workspace_writer(client, workspace)?;
                    return Ok(registry.clients[&client].generation);
                }
                if let Some(claim) = registry.claims.get(&workspace) {
                    return if claim.client == client {
                        Ok(claim.generation)
                    } else {
                        Err(busy())
                    };
                }
                if registry.has_shared_writer_or_reservation(workspace) {
                    return Err(busy());
                }
                let generation = registry.next_generation()?;
                registry
                    .claims
                    .insert(workspace, Claim { client, generation });
                registry.resize_hidden(client, viewport, None);
                registry.publish_client(client);
                Ok(generation)
            })
            .await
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
            let reserved = workspaces.reserve_view(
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
            }
            if reserved.spec.launch.is_some() {
                registry.publish_layout(layout, Vec::new());
            }
            Ok(Some(reserved))
        })
        .await
    }

    fn reserve_view(
        &self,
        registry: &mut Registry,
        old: &View,
        location: Location,
        lease_generation: u64,
        launch: Option<Launch>,
        created_layout: bool,
    ) -> Reply<ReservedSwitch> {
        let revision = old.route.view_revision.checked_add(1).ok_or_else(limit)?;
        let keymap = registry.clients[&old.route.client_id].keymap;
        let terminal_colors = registry.clients[&old.route.client_id]
            .terminal_colors
            .clone();
        registry.check_not_closing(location)?;
        let terminal = self.reserve_slot(registry, location, launch.is_some())?;
        if keymap.pane_writer {
            registry.insert_claim(location, keymap, old.route.client_id, lease_generation);
        }
        let (events, receiver) = mpsc::channel(EVENT_CAPACITY);
        let spec = AttachSpec {
            location,
            client_id: old.route.client_id,
            generation: old.route.connection_generation,
            lease_generation,
            revision,
            dormant: true,
            keymap,
            viewport: old.viewport,
            launch,
            terminal_colors,
            events,
        };
        Ok(ReservedSwitch {
            location,
            terminal,
            spec,
            events: receiver,
            created_layout,
            reservation: SlotReservation {
                registry: self.registry.clone(),
                pane: location.pane,
                release_pane_claim: keymap.pane_writer.then_some(old.route.client_id),
                release_all_claims: None,
                cleanup_created_layout: created_layout.then_some(location),
                armed: true,
            },
        })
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

    fn reserve_slot(
        &self,
        registry: &mut Registry,
        location: Location,
        launch: bool,
    ) -> Reply<TerminalHandle> {
        if let Some(slot) = registry.slots.get_mut(&location.pane) {
            if slot.reserved {
                return Err(busy());
            }
            slot.reserved = true;
            return Ok(slot.terminal.clone());
        }
        if !launch {
            return Err(ProtocolFault::new(
                "NoTerminal",
                "use corvid attach --new to start a terminal",
            ));
        }
        if registry.slots.len() + registry.retired.len() >= MAX_PTY_WORKERS {
            return Err(limit());
        }
        let scope = self.launch_scope(location);
        let (terminal, task) = TerminalHandle::start(scope);
        registry.slots.insert(
            location.pane,
            Slot {
                workspace: location.workspace,
                terminal: terminal.clone(),
                task,
                reserved: true,
                resume_token: None,
            },
        );
        Ok(terminal)
    }
}

fn terminal_host_ended(error: &anyhow::Error) -> bool {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if error.downcast_ref::<nix::errno::Errno>() == Some(&nix::errno::Errno::ENOENT) {
        return true;
    }
    error.downcast_ref::<std::io::Error>().is_some_and(|error| {
        matches!(
            error.kind(),
            std::io::ErrorKind::NotFound
                | std::io::ErrorKind::ConnectionRefused
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::UnexpectedEof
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

    fn publish_layout(&mut self, layout: Arc<Layout>, mut projections: Vec<Projection>) {
        self.restores
            .retain(|pane, _| layout.locations().any(|location| location.pane == *pane));
        projections.push(projection::named_layout(&layout, &self.titles));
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
            Vec::new(),
            host_version,
            host_outdated,
        )]);
    }

    pub(crate) fn record_title(&mut self, id: Uuid, title: String) {
        let Some(location) = self.terminals.get(&id) else {
            return;
        };
        let titles = Arc::make_mut(&mut self.titles);
        if title.is_empty() {
            titles.remove(&location.pane);
        } else {
            titles.insert(location.pane, title);
        }
        self.metadata.publish_display(&self.titles);
        self.publish(vec![projection::named_layout(
            &self.metadata.layout(),
            &self.titles,
        )]);
    }

    pub(crate) fn record_program_status(
        &mut self,
        id: Uuid,
        status: Option<corvid_protocol::wire::ProgramStatus>,
    ) {
        self.record_program_status_transitions(id, vec![status]);
    }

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
        self.publish(vec![terminal_projection(
            id,
            location,
            final_status,
            directory,
            context,
            user_vars,
            host_version,
            host_outdated,
        )]);
    }

    pub(crate) fn record_terminal_notifications(
        &mut self,
        id: Uuid,
        notifications: Vec<corvid_protocol::wire::TerminalNotification>,
    ) {
        let Some(&location) = self.terminals.get(&id) else {
            return;
        };
        if self
            .agents
            .record_terminal_notifications(id, location, &notifications)
        {
            self.publish(Vec::new());
        }
    }

    pub(crate) fn record_terminal_input(&mut self, id: Uuid) {
        if self.terminals.contains_key(&id) && self.agents.record_terminal_input(id) {
            self.publish(Vec::new());
        }
    }

    pub(crate) fn record_reported_directory(
        &mut self,
        id: Uuid,
        directory: Option<corvid_protocol::wire::ReportedDirectory>,
    ) {
        let Some(&location) = self.terminals.get(&id) else {
            return;
        };
        let display = self.metadata.display();
        let status = display.program_statuses.get(&location.pane).cloned();
        let context = display.execution_contexts.get(&location.pane).cloned();
        let user_vars = display
            .user_vars
            .get(&location.pane)
            .cloned()
            .unwrap_or_default();
        self.metadata
            .publish_reported_directory(location.pane, directory.clone());
        let (host_version, host_outdated) =
            self.terminal_hosts.get(&id).cloned().unwrap_or_default();
        self.publish(vec![terminal_projection(
            id,
            location,
            status,
            directory,
            context,
            user_vars,
            host_version,
            host_outdated,
        )]);
    }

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
            directory,
            context,
            user_vars,
            host_version,
            host_outdated,
        )]);
    }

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
    ) {
        let Some((session_id, explicit_provider)) = extract_session_user_vars(user_vars) else {
            return;
        };
        match session_id {
            None => {
                self.agents.record_session_id(id, location, None, None);
                if !corvid_protocol::execution_context::is_nested_remote(
                    context,
                    workspaces_local_hostname(),
                ) {
                    self.metadata.observe_provider_session(location, None);
                }
            }
            Some(session_id) => {
                if !corvid_core::agent::valid_session_id(session_id) {
                    return;
                }
                let provider_id = explicit_provider
                    .filter(|raw| !raw.trim().is_empty())
                    .and_then(|raw| self.agents.providers().resolve_osc_app(raw).1)
                    .filter(|pid| pid.as_str() != corvid_core::agent::ProviderId::TERMINAL)
                    .or_else(|| self.agents.provider_id_for_terminal(id));
                let Some(provider_id) = provider_id else {
                    return;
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
                }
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

    pub(crate) fn terminal_closed(&mut self, id: Uuid, _association: Option<Uuid>) {
        if let Some(record) = self.agents.retire_osc_terminal(id, self.epoch) {
            self.metadata.update(None, std::iter::once(record));
        }
        self.terminal_hosts.remove(&id);
        if let Some(location) = self.terminals.remove(&id) {
            self.metadata.publish_program_status(location.pane, None);
            self.metadata
                .publish_reported_directory(location.pane, None);
            self.metadata.publish_execution_context(location.pane, None);
            self.metadata.publish_user_vars(location.pane, Vec::new());
            if self.titles.contains_key(&location.pane) {
                Arc::make_mut(&mut self.titles).remove(&location.pane);
                self.metadata.publish_display(&self.titles);
            }
        }
        let mut projections = vec![
            (Group::Terminal(id), Vec::new()),
            projection::named_layout(&self.metadata.layout(), &self.titles),
        ];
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

    fn sweep(&mut self) {
        self.retired.retain(|worker| !worker.is_finished());
        let inactive: Vec<_> = self
            .slots
            .iter()
            .filter_map(|(pane, slot)| {
                (!slot.reserved && !slot.terminal.has_live_terminal() && !slot.terminal.has_view())
                    .then_some(*pane)
            })
            .collect();
        for pane in inactive {
            if let Some(slot) = self.slots.remove(&pane) {
                self.retired.push(slot.task);
            }
        }
    }

    fn check_attach(&self, location: Location, keymap: Keymap) -> Reply<()> {
        self.check_not_closing(location)?;
        if self.claims.contains_key(&location.workspace)
            || if keymap.pane_writer {
                self.pane_claims.contains_key(&location.pane)
            } else {
                self.has_shared_writer_or_reservation(location.workspace)
            }
        {
            return Err(busy());
        }
        Ok(())
    }

    pub(crate) fn live_tab(&self, layout: &Layout, workspace: Uuid, tab: Uuid) -> Option<Location> {
        layout
            .panes(workspace, tab)
            .into_iter()
            .find(|pane| self.has_live_at(*pane))
    }

    fn require_writer(&self, client: Uuid, workspace: Uuid) -> Reply<u64> {
        let claim = self.claims.get(&workspace).ok_or_else(writer_required)?;
        if claim.client != client {
            return Err(busy());
        }
        Ok(claim.generation)
    }

    fn has_shared_writer_or_reservation(&self, workspace: Uuid) -> bool {
        self.slots.iter().any(|(pane, slot)| {
            slot.workspace == workspace && (slot.reserved || self.pane_claims.contains_key(pane))
        })
    }

    fn writer_at(&self, location: Location) -> Option<&Claim> {
        self.claims
            .get(&location.workspace)
            .or_else(|| self.pane_claims.get(&location.pane))
    }

    fn writer_view(&self, workspace: Uuid) -> Option<&ClientView> {
        self.clients
            .values()
            .filter_map(|client| client.view.as_ref())
            .filter(|view| view.location.workspace == workspace)
            .max_by_key(|view| view.route.connection_generation)
    }

    fn takeover_source(&self, location: Location) -> Reply<Option<InputRoute>> {
        self.check_not_closing(location)?;
        let Some(claim) = self.writer_at(location) else {
            return Ok(None);
        };
        self.clients
            .get(&claim.client)
            .and_then(|client| client.view.as_ref())
            .filter(|view| view.location == location)
            .map(|view| Some(view.route))
            .ok_or_else(busy)
    }

    fn resume_source(&self, location: Location, token: Option<Uuid>) -> Reply<Option<InputRoute>> {
        self.check_not_closing(location)?;
        let Some(claim) = self.writer_at(location) else {
            return Ok(None);
        };
        let token = token.ok_or_else(busy)?;
        self.clients
            .get(&claim.client)
            .filter(|client| client.resume_token == Some(token))
            .and_then(|client| client.view.as_ref())
            .filter(|view| {
                view.location == location && view.route.writer_lease_generation == claim.generation
            })
            .map(|view| Some(view.route))
            .ok_or_else(busy)
    }

    fn require_pane_writer(&self, client: Uuid, location: Location) -> Reply<u64> {
        let claim = self.writer_at(location).ok_or_else(writer_required)?;
        if claim.client != client {
            return Err(busy());
        }
        Ok(claim.generation)
    }

    fn check_workspace_writer(&self, client: Uuid, workspace: Uuid) -> Reply<()> {
        if self
            .claims
            .get(&workspace)
            .is_some_and(|claim| claim.client != client)
        {
            return Err(busy());
        }
        Ok(())
    }

    fn check_not_closing(&self, location: Location) -> Reply<()> {
        if self.closing.iter().any(|target| target.contains(location)) {
            return Err(input_busy());
        }
        Ok(())
    }

    fn check_pane_available(&self, client: Uuid, location: Location) -> Reply<()> {
        self.check_not_closing(location)?;
        if self
            .writer_at(location)
            .is_some_and(|claim| claim.client != client)
        {
            return Err(busy());
        }
        Ok(())
    }

    fn insert_claim(&mut self, location: Location, keymap: Keymap, client: Uuid, generation: u64) {
        let claim = Claim { client, generation };
        if keymap.pane_writer {
            self.pane_claims.insert(location.pane, claim);
        } else {
            self.claims.insert(location.workspace, claim);
        }
    }

    fn remove_pane_claim(&mut self, pane: Uuid, client: Uuid) {
        if self
            .pane_claims
            .get(&pane)
            .is_some_and(|claim| claim.client == client)
        {
            self.pane_claims.remove(&pane);
        }
    }

    fn release_claims(&mut self, client: Uuid) {
        self.claims.retain(|_, claim| claim.client != client);
        self.pane_claims.retain(|_, claim| claim.client != client);
    }

    fn movable_terminal(&self, location: Location) -> Reply<Uuid> {
        let slot = self.slots.get(&location.pane).ok_or_else(target_gone)?;
        if slot.reserved || slot.terminal.has_view() {
            return Err(ProtocolFault::new(
                "InputBusy",
                "select another tab before moving this terminal",
            ));
        }
        if !slot.terminal.has_live_terminal() {
            return Err(target_gone());
        }
        self.terminals
            .iter()
            .find_map(|(id, current)| (*current == location).then_some(*id))
            .ok_or_else(target_gone)
    }

    fn next_generation(&mut self) -> Reply<u64> {
        self.generation = self.generation.checked_add(1).ok_or_else(limit)?;
        Ok(self.generation)
    }
}

#[allow(clippy::too_many_arguments)]
fn terminal_projection(
    id: Uuid,
    location: Location,
    program_status: Option<corvid_protocol::wire::ProgramStatus>,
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

fn resolve_switch(
    registry: &Registry,
    layout: &mut Arc<Layout>,
    old: &View,
    destination: Destination,
    checked: Option<&CheckedCwd>,
) -> Reservation<Option<(Location, Option<Launch>)>> {
    match destination {
        Destination::Exact(location) => {
            if !layout.contains(location) {
                return Err(target_gone().into());
            }
            Ok(Some((location, None)))
        }
        Destination::Open(location, provider) => {
            if !layout.contains(location) {
                return Err(target_gone().into());
            }
            let launch = if !registry.has_live_at(location) {
                let mut launch = new_launch(provider);
                launch.if_empty = true;
                launch.cwd =
                    CwdPaths::for_launch(layout, location, &launch, None).resolved(checked)?;
                Some(launch)
            } else {
                None
            };
            Ok(Some((location, launch)))
        }
        Destination::Tab(TabCommand::Pane(pane)) => resolve_switch(
            registry,
            layout,
            old,
            Destination::Exact(Location {
                pane,
                ..old.location
            }),
            checked,
        ),
        Destination::Tab(TabCommand::SplitAt(pane, axis)) => resolve_switch(
            registry,
            layout,
            old,
            Destination::SplitPane(pane, axis, None),
            checked,
        ),
        Destination::Tab(TabCommand::Workspace(workspace)) => {
            let Some(target) = layout.workspaces.iter().find(|item| item.id == workspace) else {
                return Err(target_gone().into());
            };
            let client = old.route.client_id;
            let preferred = registry.clients[&client]
                .workspaces
                .get(&workspace)
                .copied();
            let available = |pane| {
                layout.contains(pane)
                    && registry.has_live_at(pane)
                    && registry.check_pane_available(client, pane).is_ok()
            };
            let location = preferred
                .filter(|pane| available(*pane))
                .or_else(|| {
                    target
                        .tabs
                        .iter()
                        .flat_map(|tab| layout.panes(workspace, tab.id))
                        .find(|pane| available(*pane))
                })
                .ok_or_else(|| {
                    ProtocolFault::new("NoTerminal", "workspace has no available terminal")
                })?;
            Ok(Some((location, None)))
        }
        Destination::Tab(TabCommand::Create) => {
            let workspace = layout
                .workspaces
                .iter()
                .find(|item| item.id == old.location.workspace)
                .ok_or_else(target_gone)?;
            let label = format!("Shell {}", workspace.tabs.len() + 1);
            let result = resolve_switch(
                registry,
                layout,
                old,
                Destination::CreateTab(label, None),
                checked,
            )?;
            if let Some((location, _)) = &result {
                Arc::make_mut(layout)
                    .rename_tab(*location, None)
                    .map_err(|_| target_gone())?;
            }
            Ok(result)
        }
        Destination::Tab(TabCommand::LaunchAgent(provider, axis)) => {
            let destination = match axis {
                Some(axis) => Destination::Split(axis, Some(provider)),
                None => Destination::CreateTab(provider.label().to_owned(), Some(provider)),
            };
            let result = resolve_switch(registry, layout, old, destination, checked)?;
            if axis.is_none()
                && let Some((location, _)) = &result
            {
                Arc::make_mut(layout)
                    .rename_tab(*location, None)
                    .map_err(|_| target_gone())?;
            }
            Ok(result)
        }
        Destination::Tab(TabCommand::LaunchAgentId {
            provider_id,
            provider,
            program,
            label,
            axis,
        }) => {
            let target = match axis {
                Some(axis) => LaunchTarget::Split(axis),
                None => LaunchTarget::CreateTab(String::new()),
            };
            let provider = provider.unwrap_or(Provider::Terminal);
            let _ = provider_id;
            let result = resolve_switch(
                registry,
                layout,
                old,
                Destination::LaunchAgentId {
                    target,
                    provider,
                    program,
                    label,
                },
                checked,
            )?;
            if axis.is_none()
                && let Some((location, _)) = &result
            {
                Arc::make_mut(layout)
                    .rename_tab(*location, None)
                    .map_err(|_| target_gone())?;
            }
            Ok(result)
        }
        Destination::Tab(TabCommand::Split(axis)) => resolve_switch(
            registry,
            layout,
            old,
            Destination::Split(axis, None),
            checked,
        ),
        Destination::Tab(TabCommand::NextPane) => {
            let panes = layout.panes(old.location.workspace, old.location.tab);
            let Some(index) = panes.iter().position(|pane| *pane == old.location) else {
                return Err(target_gone().into());
            };
            let client = old.route.client_id;
            Ok((1..panes.len())
                .map(|offset| panes[(index + offset) % panes.len()])
                .find(|pane| {
                    registry.has_live_at(*pane)
                        && registry.check_pane_available(client, *pane).is_ok()
                })
                .map(|pane| (pane, None)))
        }
        Destination::LaunchAgentId {
            target,
            provider,
            program,
            label,
        } => {
            let mut launch = new_launch(Some(provider));
            launch.provider_program = Some(program);
            launch.provider_label = Some(label.clone());
            let inherited = saved_directory(layout, old.location);
            let layout = Arc::make_mut(layout);
            let location = match target {
                LaunchTarget::CreateTab(tab_label) => {
                    let resolved_label = if tab_label.is_empty() {
                        label
                    } else {
                        tab_label
                    };
                    layout.add_tab(old.location.workspace, resolved_label)
                }
                LaunchTarget::Split(axis) => layout.split_pane(old.location, axis),
                LaunchTarget::SplitPane(pane, axis) => layout.split_pane(
                    Location {
                        pane,
                        ..old.location
                    },
                    axis,
                ),
                LaunchTarget::Open(loc) => {
                    if !layout.contains(loc) {
                        return Err(target_gone().into());
                    }
                    let mut launch = launch;
                    launch.if_empty = true;
                    launch.cwd =
                        CwdPaths::for_launch(layout, loc, &launch, None).resolved(checked)?;
                    return Ok(Some((loc, Some(launch))));
                }
            }
            .map_err(|_| invalid_layout())?;
            let fallback = inherited.map(CwdFallback::Inherited);
            launch.cwd = CwdPaths::defaults(layout, location, None, fallback).resolved(checked)?;
            Ok(Some((location, Some(launch))))
        }
        Destination::Tab(command) => {
            Ok(select_tab(registry, layout, old, command).map(|location| (location, None)))
        }
        creation => {
            let provider = match &creation {
                Destination::CreateWorkspace(_, _) => None,
                Destination::CreateTab(_, provider)
                | Destination::Split(_, provider)
                | Destination::SplitPane(_, _, provider) => *provider,
                _ => unreachable!("all other destinations have already been handled"),
            };
            let mut launch = new_launch(provider);
            let inherited = saved_directory(layout, old.location);
            let layout = Arc::make_mut(layout);
            let location = match creation {
                Destination::CreateWorkspace(label, directory) => {
                    layout.add_workspace_in(label, "Shell".into(), directory)
                }
                Destination::CreateTab(label, provider) => {
                    let label = if label.is_empty()
                        && let Some(provider) = provider
                    {
                        provider.label().to_owned()
                    } else {
                        label
                    };
                    layout.add_tab(old.location.workspace, label)
                }
                Destination::Split(axis, _) => layout.split_pane(old.location, axis),
                Destination::SplitPane(pane, axis, _) => layout.split_pane(
                    Location {
                        pane,
                        ..old.location
                    },
                    axis,
                ),
                _ => unreachable!("all other destinations have already been handled"),
            }
            .map_err(|_| invalid_layout())?;
            let fallback = inherited.map(CwdFallback::Inherited);
            launch.cwd = CwdPaths::defaults(layout, location, None, fallback).resolved(checked)?;
            Ok(Some((location, Some(launch))))
        }
    }
}

fn new_launch(provider: Option<Provider>) -> Launch {
    Launch {
        argv: Vec::new(),
        cwd: None,
        provider,
        if_empty: false,
        ..Default::default()
    }
}

fn select_tab(
    registry: &Registry,
    layout: &Layout,
    active: &View,
    command: TabCommand,
) -> Option<Location> {
    let old = active.location;
    let client = active.route.client_id;
    let select = |tab| {
        let available = |pane| {
            layout.contains(pane)
                && registry.has_live_at(pane)
                && registry.check_pane_available(client, pane).is_ok()
        };
        registry.clients[&client]
            .tabs
            .get(&tab)
            .copied()
            .filter(|pane| available(*pane))
            .or_else(|| {
                layout
                    .panes(old.workspace, tab)
                    .into_iter()
                    .find(|pane| available(*pane))
            })
    };
    let workspace = layout
        .workspaces
        .iter()
        .find(|item| item.id == old.workspace)?;
    match command {
        TabCommand::Index(index) => {
            let tab = workspace.tabs.get(index)?.id;
            return select(tab).or_else(|| registry.live_tab(layout, old.workspace, tab));
        }
        TabCommand::Select(tab) => {
            return select(tab).or_else(|| registry.live_tab(layout, old.workspace, tab));
        }
        TabCommand::Next | TabCommand::Previous => {}
        TabCommand::Create
        | TabCommand::LaunchAgent(_, _)
        | TabCommand::LaunchAgentId { .. }
        | TabCommand::Split(_)
        | TabCommand::SplitAt(_, _)
        | TabCommand::NextPane
        | TabCommand::Pane(_)
        | TabCommand::Workspace(_) => return None,
    }

    let index = workspace.tabs.iter().position(|tab| tab.id == old.tab)?;
    let len = workspace.tabs.len();
    (1..len).find_map(|offset| {
        let index = if matches!(command, TabCommand::Next) {
            (index + offset) % len
        } else {
            (index + len - offset) % len
        };
        select(workspace.tabs[index].id)
    })
}

fn resolve(
    registry: &Registry,
    layout: &mut Arc<Layout>,
    target: &AttachTarget,
    prefer_available: bool,
) -> Reply<Location> {
    if (target.new_workspace.is_some() && (target.workspace.is_some() || target.tab.is_some()))
        || (target.new_tab.is_some() && target.tab.is_some())
        || (target.pane.is_some() && (target.tab.is_none() || target.workspace.is_none()))
        || ((target.new_workspace.is_some() || target.new_tab.is_some()) && target.launch.is_none())
        || (target.workspace_directory.is_some() && target.new_workspace.is_none())
    {
        return Err(ProtocolFault::new(
            "InvalidMessage",
            "conflicting workspace or tab selection",
        ));
    }
    if let Some(label) = &target.new_workspace {
        let manual = target
            .new_tab
            .as_ref()
            .filter(|name| !name.is_empty())
            .cloned();
        let tab = manual.clone().unwrap_or_else(|| "Shell".to_owned());
        let location = Arc::make_mut(layout)
            .add_workspace_in(label.clone(), tab, target.workspace_directory.clone())
            .map_err(|_| invalid_layout())?;
        Arc::make_mut(layout)
            .rename_tab(location, manual)
            .map_err(|_| invalid_layout())?;
        return Ok(location);
    }
    let location = layout
        .locate(target.workspace, target.tab)
        .ok_or_else(target_gone)?;
    if let Some(pane) = target.pane {
        let exact = Location { pane, ..location };
        return layout
            .contains(exact)
            .then_some(exact)
            .ok_or_else(target_gone);
    }
    if let Some(label) = &target.new_tab {
        let automatic = label.is_empty();
        let label = if automatic {
            "Shell".to_owned()
        } else {
            label.clone()
        };
        let location = Arc::make_mut(layout)
            .add_tab(location.workspace, label)
            .map_err(|_| invalid_layout())?;
        if automatic {
            Arc::make_mut(layout)
                .rename_tab(location, None)
                .map_err(|_| invalid_layout())?;
        }
        return Ok(location);
    }
    if target.launch.as_ref().is_none_or(|launch| launch.if_empty) {
        let workspace = layout
            .workspaces
            .iter()
            .find(|item| item.id == location.workspace);
        let mut live = workspace
            .into_iter()
            .flat_map(|item| &item.tabs)
            .filter(|tab| target.tab.is_none_or(|id| id == tab.id))
            .flat_map(|tab| layout.panes(location.workspace, tab.id))
            .filter(|location| registry.has_live_at(*location));
        if let Some(first) = live.next() {
            if prefer_available && registry.check_attach(first, target.keymap).is_err() {
                return Ok(live
                    .find(|location| registry.check_attach(*location, target.keymap).is_ok())
                    .unwrap_or(first));
            }
            return Ok(first);
        }
    }
    Ok(location)
}

fn saved_directory(layout: &Layout, location: Location) -> Option<PathBuf> {
    layout
        .last_cwd(location)
        .and_then(|cwd| crate::platform::decode_os_string(&cwd.path))
        .map(PathBuf::from)
}

type Reservation<T> = Result<T, ReservationError>;

enum ReservationError {
    Fault(ProtocolFault),
    Recovery(Box<corvid_protocol::wire::PaneRestoreResult>),
    Check(CwdPaths),
}

impl From<ProtocolFault> for ReservationError {
    fn from(fault: ProtocolFault) -> Self {
        Self::Fault(fault)
    }
}

#[derive(PartialEq, Eq)]
enum CwdFallback {
    Provided(PathBuf),
    Inherited(PathBuf),
}

#[derive(PartialEq, Eq)]
enum CwdPaths {
    Explicit(PathBuf),
    Defaults {
        preferred: Option<PathBuf>,
        workspace: Option<Vec<u8>>,
        fallback: Option<CwdFallback>,
    },
}

struct CheckedCwd {
    paths: CwdPaths,
    result: Reply<Option<PathBuf>>,
}

impl CwdPaths {
    fn for_launch(
        layout: &Layout,
        location: Location,
        launch: &Launch,
        fallback: Option<PathBuf>,
    ) -> Self {
        if let Some(path) = &launch.cwd {
            return Self::Explicit(path.clone());
        }
        let preferred = fallback
            .is_none()
            .then(|| saved_directory(layout, location))
            .flatten();
        Self::defaults(
            layout,
            location,
            preferred,
            fallback.map(CwdFallback::Provided),
        )
    }

    fn defaults(
        layout: &Layout,
        location: Location,
        preferred: Option<PathBuf>,
        fallback: Option<CwdFallback>,
    ) -> Self {
        Self::Defaults {
            preferred,
            workspace: layout
                .workspace_directory(location.workspace)
                .map(<[u8]>::to_vec),
            fallback,
        }
    }

    fn resolved(self, checked: Option<&CheckedCwd>) -> Reservation<Option<PathBuf>> {
        // Re-resolve under the registry after checking the filesystem. A concurrent
        // layout edit can change the selected paths while the check is in flight.
        if let Some(checked) = checked.filter(|checked| checked.paths == self) {
            return Ok(checked.result.clone()?);
        }
        if matches!(
            &self,
            Self::Defaults {
                preferred: None,
                workspace: None,
                fallback: None
            }
        ) {
            return Ok(None);
        }
        Err(ReservationError::Check(self))
    }

    async fn validate(self) -> Reply<CheckedCwd> {
        blocking(move || {
            let result = self.check();
            CheckedCwd {
                paths: self,
                result,
            }
        })
        .await
        .map_err(|_| {
            ProtocolFault::new(
                "DirectoryUnavailable",
                "could not check the launch directory",
            )
        })
    }

    fn check(&self) -> Reply<Option<PathBuf>> {
        match self {
            Self::Explicit(path) => {
                if !path.is_dir() {
                    return Err(ProtocolFault::new(
                        "InvalidMessage",
                        "launch directory does not exist",
                    ));
                }
                Ok(Some(path.clone()))
            }
            Self::Defaults {
                preferred,
                workspace,
                fallback,
            } => {
                let directory = if let Some(path) = preferred.as_ref().filter(|path| path.is_dir())
                {
                    Some(path.clone())
                } else if let Some(path) = workspace {
                    let path = crate::platform::decode_os_string(path)
                        .map(PathBuf::from)
                        .ok_or_else(|| {
                            ProtocolFault::new(
                                "InvalidDirectory",
                                "The saved workspace folder is invalid.",
                            )
                        })?;
                    Some(path)
                } else {
                    match fallback {
                        Some(CwdFallback::Provided(path)) => Some(path.clone()),
                        Some(CwdFallback::Inherited(path)) if path.is_dir() => Some(path.clone()),
                        _ => None,
                    }
                };
                if let Some(path) = &directory {
                    crate::directories::validate(path)?;
                }
                Ok(directory)
            }
        }
    }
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

#[cfg(test)]
mod directory_tests {
    use super::{CwdFallback, CwdPaths};

    #[test]
    fn workspace_directory_takes_priority_over_the_source_pane_directory() {
        let workspace = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        let paths = CwdPaths::Defaults {
            preferred: None,
            workspace: Some(workspace.path().as_os_str().as_encoded_bytes().to_vec()),
            fallback: Some(CwdFallback::Inherited(source.path().to_owned())),
        };
        assert_eq!(paths.check().unwrap().as_deref(), Some(workspace.path()));
    }

    #[test]
    fn a_missing_inherited_directory_leaves_the_shell_default() {
        let workspace = tempfile::tempdir().unwrap();
        let paths = CwdPaths::Defaults {
            preferred: None,
            workspace: None,
            fallback: Some(CwdFallback::Inherited(workspace.path().join("missing"))),
        };
        assert_eq!(paths.check().unwrap(), None);
    }
}

#[cfg(test)]
mod title_tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use corvid_core::agent::Provider;
    use corvid_core::layout::Layout;
    use corvid_core::{InputRoute, Viewport};
    use uuid::Uuid;

    use super::{Destination, Registry, View, projection, resolve_switch};
    use crate::agents::Agents;
    use crate::metadata::MetadataUpdates;
    use crate::publication::Publication;
    use crate::terminal::{TabCommand, TuiViewport};
    use crate::workspaces::controllers::Controllers;

    #[test]
    fn launched_agent_tab_follows_automatic_terminal_title() {
        let mut layout = Arc::new(Layout::empty_terminal());
        let initial = layout.primary().expect("initial pane");
        let metadata = MetadataUpdates::in_memory((*layout).clone());
        let registry = Registry {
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
            epoch: Uuid::new_v4(),
        };
        let old = View {
            location: initial,
            viewport: TuiViewport {
                outer: Viewport::new(80, 24).expect("valid viewport"),
                status_bar: false,
                cell_width_px: 0,
                cell_height_px: 0,
            },
            route: InputRoute {
                client_id: Uuid::new_v4(),
                connection_generation: 1,
                view_revision: 1,
                terminal_id: Uuid::new_v4(),
                writer_lease_generation: 1,
            },
        };

        let Ok(Some((location, launch))) = resolve_switch(
            &registry,
            &mut layout,
            &old,
            Destination::Tab(TabCommand::LaunchAgent(Provider::Claude, None)),
            None,
        ) else {
            panic!("expected resolved launch for new agent tab");
        };

        assert_eq!(
            launch.and_then(|item| item.provider),
            Some(Provider::Claude)
        );
        let tab = layout.workspaces[0]
            .tabs
            .iter()
            .find(|tab| tab.id == location.tab)
            .expect("created agent tab");
        assert_eq!(tab.manual_name, None);

        let mut titles = HashMap::new();
        titles.insert(location.pane, "✳ Working on task".to_owned());
        let displayed = layout.display(&titles);
        assert_eq!(displayed.workspaces[0].tabs[1].label, "✳ Working on task");
    }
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
mod shutdown_tests {
    use std::time::Duration;

    use corvid_async::oneshot;

    use super::shutdown_workers;
    use crate::executor::{spawn, spawn_worker};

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
                #[cfg(any(target_os = "linux", target_os = "macos"))]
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
