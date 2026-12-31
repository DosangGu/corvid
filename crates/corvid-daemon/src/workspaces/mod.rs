mod actor;
mod close;
pub(crate) mod directories;
mod focus;
pub(crate) mod io;
mod leases;
#[cfg(all(test, unix))]
mod plugin_panes_tests;
mod resolver;
mod restore;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::runtime::executor::Task;
use crate::runtime::executor::time::timeout;
use anyhow::{Context, Result};
use corvid_async::{mpsc, oneshot};
use corvid_core::layout::{
    CloseTarget, CwdObservation, CwdSource, Layout, Location, PanePlacement, TabPlacement,
};

pub(crate) enum TabPaneRearrange {
    FlipSplitAxis(Uuid),
    SwapPanes(Uuid, Uuid),
    MovePane {
        source: Uuid,
        target: Uuid,
        placement: PanePlacement,
    },
}
use corvid_core::{InputRoute, Viewport};
use corvid_protocol::wire::snapshot_entity::Body as EntityBody;
use corvid_protocol::wire::{
    ClientKeymap, ClientList, ClientState, PaneWriterView, TabMoved, TerminalExitStatus,
    TerminalNotificationAction, TerminalNotificationObservation, TerminalState, TuiInputMode,
    Viewport as WireViewport,
};
use corvid_protocol::{COMMAND_TIMEOUT, ProtocolFault};
use futures_util::stream::{FuturesUnordered, StreamExt};
use uuid::Uuid;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use crate::process::ProbeBudget;
use crate::programs::resume::ProgramResumeTracker;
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
pub(crate) use focus::FocusRecovery;
use leases::{Claim, Slot, SlotReservation};
pub(crate) use resolver::Destination;
use resolver::{
    CheckedCwd, CwdPaths, Reservation, ReservationError, resolve, resolve_switch, saved_directory,
};

pub(crate) const MAX_PTY_WORKERS: usize = 32;
const EVENT_CAPACITY: usize = 32;
const WORKSPACE_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

type Reply<T> = Result<T, ProtocolFault>;

pub(crate) struct AttachTarget {
    pub(crate) terminal_id: Option<Uuid>,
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
    pub(crate) palette_shortcut_hint: Option<String>,
    pub(crate) plugin_panes_enabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ClientRoute {
    pub(crate) client_id: Uuid,
    pub(crate) connection_generation: u64,
    pub(crate) view_revision: u64,
    pub(crate) writer_lease_generation: u64,
    pub(crate) terminal_id: Option<Uuid>,
}

impl ClientRoute {
    pub(crate) fn terminal_route(self) -> Option<InputRoute> {
        self.terminal_id.map(|terminal_id| InputRoute {
            client_id: self.client_id,
            connection_generation: self.connection_generation,
            view_revision: self.view_revision,
            terminal_id,
            writer_lease_generation: self.writer_lease_generation,
        })
    }
}

impl From<InputRoute> for ClientRoute {
    fn from(route: InputRoute) -> Self {
        Self {
            client_id: route.client_id,
            connection_generation: route.connection_generation,
            view_revision: route.view_revision,
            writer_lease_generation: route.writer_lease_generation,
            terminal_id: Some(route.terminal_id),
        }
    }
}

pub(crate) enum ActiveTarget {
    Terminal {
        terminal: TerminalHandle,
        events: mpsc::Receiver<Event>,
    },
    Plugin,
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
    pub(crate) route: ClientRoute,
    pub(crate) target: ActiveTarget,
    pub(crate) resume_token: Option<Uuid>,
    pub(crate) terminal_colors: Option<Box<corvid_protocol::wire::TerminalColors>>,
}

#[derive(Clone, Copy)]
pub(super) struct View {
    pub(super) location: Location,
    pub(super) viewport: TuiViewport,
    pub(super) route: ClientRoute,
}

impl Active {
    pub(super) fn view(&self) -> View {
        View {
            location: self.location,
            viewport: self.viewport,
            route: self.route,
        }
    }

    pub(crate) fn terminal_handle(&self) -> Option<(&TerminalHandle, InputRoute)> {
        match (&self.target, self.route.terminal_route()) {
            (ActiveTarget::Terminal { terminal, .. }, Some(route)) => Some((terminal, route)),
            _ => None,
        }
    }

    pub(crate) fn terminal_events_mut(&mut self) -> Option<&mut mpsc::Receiver<Event>> {
        match &mut self.target {
            ActiveTarget::Terminal { events, .. } => Some(events),
            ActiveTarget::Plugin => None,
        }
    }

    pub(crate) fn is_plugin_pane(&self) -> bool {
        matches!(self.target, ActiveTarget::Plugin)
    }
}

pub(crate) struct Switched {
    pub(crate) active: Active,
    pub(crate) paste_discarded: bool,
}

struct ReservedAttachTerminal {
    location: Location,
    generation: u64,
    terminal: TerminalHandle,
    previous: Option<InputRoute>,
    resume_token: Option<Uuid>,
    reservation: SlotReservation,
}

enum ReservedAttach {
    Terminal(Box<ReservedAttachTerminal>),
    Plugin { location: Location, generation: u64 },
}

struct ReservedSwitchTerminal {
    location: Location,
    terminal: TerminalHandle,
    spec: AttachSpec,
    events: mpsc::Receiver<Event>,
    created_layout: bool,
    reservation: SlotReservation,
}

enum ReservedSwitch {
    Terminal(Box<ReservedSwitchTerminal>),
    Plugin {
        location: Location,
        created_layout: bool,
    },
}

#[derive(Clone, Debug, Default)]
pub(crate) struct McpFocusHints {
    pub(crate) focused_locations: Vec<(Uuid, Uuid)>,
    pub(crate) last_input_unix_ms: HashMap<Uuid, u64>,
}

#[derive(Clone)]
pub(crate) struct Workspaces {
    registry: RegistryActor,
    metadata: MetadataUpdates,
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    probes: Arc<ProbeBudget>,
    host: Option<HostConfig>,
    plugins: crate::plugins::PluginBridge,
    snapshots: Option<Arc<crate::sync::cold_snapshots::ColdSnapshotManager>>,
    host_id: Option<String>,
    runtime_dir: Option<std::path::PathBuf>,
}

#[derive(Default)]
pub(crate) struct TerminalObservation {
    pub(crate) program_status_observed_unix_ms: Option<u64>,
    pub(crate) last_input_unix_ms: Option<u64>,
    pub(crate) last_notification: Option<TerminalNotificationObservation>,
    pub(crate) next_notification_seq: u64,
}

pub(crate) struct Registry {
    metadata: MetadataUpdates,
    publication: Publication,
    titles: Arc<HashMap<Uuid, String>>,
    terminals: HashMap<Uuid, Location>,
    terminal_observations: HashMap<Uuid, TerminalObservation>,
    terminal_hosts: HashMap<Uuid, (Option<String>, bool)>,
    terminal_exits: HashMap<Uuid, TerminalExitStatus>,
    clients: HashMap<Uuid, Client>,
    workspace_viewports: HashMap<Uuid, (TuiViewport, Keymap)>,
    generation: u64,
    pane_claims: HashMap<Uuid, Claim>,
    pending_exit_closes: HashMap<Uuid, (Uuid, Location)>,
    closing: Vec<CloseTarget>,
    slots: HashMap<Uuid, Slot>,
    retired: Vec<Task>,
    restores: HashMap<Uuid, restore::Attempt>,
    program_resumes: ProgramResumeTracker,
    snapshots: Option<Arc<crate::sync::cold_snapshots::ColdSnapshotManager>>,
}

struct Client {
    generation: u64,
    keymap: Keymap,
    plugin_panes_enabled: bool,
    resume_token: Option<Uuid>,
    terminal_colors: Option<Box<corvid_protocol::wire::TerminalColors>>,
    palette_shortcut_hint: Option<String>,
    view: Option<ClientView>,
    tabs: HashMap<Uuid, Location>,
    workspaces: HashMap<Uuid, Location>,
    disconnect: Option<oneshot::Sender<()>>,
}

struct ClientView {
    route: ClientRoute,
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

pub(crate) struct OpenPluginPaneSpec {
    pub(crate) plugin_id: String,
    pub(crate) view_kind: String,
    pub(crate) title: Option<String>,
    pub(crate) state_json: Option<String>,
    pub(crate) workspace_id: Uuid,
    pub(crate) source_pane_id: Option<Uuid>,
    pub(crate) target: corvid_protocol::wire::PaneOpenTarget,
    pub(crate) split_axis: corvid_core::layout::Axis,
}

pub(crate) struct RegisterPluginResumeSpec {
    pub(crate) plugin_id: String,
    pub(crate) pane_id: Uuid,
    pub(crate) argv: Vec<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) cwd_required: bool,
    pub(crate) owner_pid: Option<u32>,
}

pub(crate) struct ClearPluginResumeSpec {
    pub(crate) plugin_id: String,
    pub(crate) pane_id: Uuid,
}

impl Workspaces {
    pub(crate) async fn open_plugin_pane(&self, spec: OpenPluginPaneSpec) -> Reply<Location> {
        self.registry
            .request(move |registry| apply_open_plugin_pane(registry, spec))
            .await
    }

    pub(crate) fn open_plugin_pane_blocking(&self, spec: OpenPluginPaneSpec) -> Reply<Location> {
        self.registry
            .request_blocking(move |registry| apply_open_plugin_pane(registry, spec))
            .unwrap_or_else(|| Err(ProtocolFault::new("Offline", "workspace registry stopped")))
    }

    pub(crate) async fn register_plugin_resume(&self, spec: RegisterPluginResumeSpec) -> Reply<()> {
        self.registry
            .request(move |registry| apply_register_plugin_resume(registry, spec))
            .await
    }

    pub(crate) fn register_plugin_resume_blocking(
        &self,
        spec: RegisterPluginResumeSpec,
    ) -> Reply<()> {
        self.registry
            .request_blocking(move |registry| apply_register_plugin_resume(registry, spec))
            .unwrap_or_else(|| Err(ProtocolFault::new("Offline", "workspace registry stopped")))
    }

    pub(crate) async fn clear_plugin_resume(&self, spec: ClearPluginResumeSpec) -> Reply<()> {
        self.registry
            .request(move |registry| apply_clear_plugin_resume(registry, spec))
            .await
    }

    pub(crate) fn clear_plugin_resume_blocking(&self, spec: ClearPluginResumeSpec) -> Reply<()> {
        self.registry
            .request_blocking(move |registry| apply_clear_plugin_resume(registry, spec))
            .unwrap_or_else(|| Err(ProtocolFault::new("Offline", "workspace registry stopped")))
    }

    pub(crate) async fn rename_tab(&self, active: &Active, name: String) -> Reply<()> {
        let tab = active.view().location.tab;
        self.rename_tab_at(active, tab, name).await
    }

    pub(crate) async fn rename_tab_at(
        &self,
        active: &Active,
        tab_id: Uuid,
        name: String,
    ) -> Reply<()> {
        let active = active.view();
        self.registry
            .request(move |registry| {
                registry.require_workspace_control(active.route.client_id, active.location)?;
                if !registry
                    .clients
                    .get(&active.route.client_id)
                    .and_then(|client| client.view.as_ref())
                    .is_some_and(|view| view.route == active.route)
                {
                    return Err(target_gone());
                }
                let mut layout = registry.metadata.layout();
                if tab_id != active.location.tab {
                    let panes = layout.panes(active.location.workspace, tab_id);
                    if panes.is_empty() {
                        return Err(target_gone());
                    }
                    for pane_location in panes {
                        registry.check_pane_available(active.route.client_id, pane_location)?;
                    }
                }
                Arc::make_mut(&mut layout)
                    .rename_tab(
                        corvid_core::layout::Location {
                            tab: tab_id,
                            ..active.location
                        },
                        (!name.is_empty()).then_some(name),
                    )
                    .map_err(|_| ProtocolFault::new("InvalidMessage", "invalid view name"))?;
                registry.publish_layout(layout, Vec::new());
                Ok(())
            })
            .await
    }
    #[cfg(test)]
    pub(crate) fn new(metadata: MetadataUpdates) -> Self {
        Self::new_with_cold_snapshots(metadata, None)
    }

    pub(crate) fn new_with_cold_snapshots(
        metadata: MetadataUpdates,
        snapshots: Option<Arc<crate::sync::cold_snapshots::ColdSnapshotManager>>,
    ) -> Self {
        let initial_resumes = metadata.pane_resume_summaries();
        let saved_snapshots = snapshots
            .as_deref()
            .map(crate::sync::cold_snapshots::ColdSnapshotManager::saved_timestamps)
            .unwrap_or_default();
        let publication = Publication::seed(projection::named_layout_with_metadata(
            &metadata.layout(),
            &HashMap::new(),
            &initial_resumes,
            &saved_snapshots,
        ));
        Self {
            registry: RegistryActor::start(Registry {
                metadata: metadata.clone(),
                publication,
                titles: Arc::default(),
                terminals: HashMap::new(),
                terminal_observations: HashMap::new(),
                terminal_hosts: HashMap::new(),
                terminal_exits: HashMap::new(),
                clients: HashMap::new(),
                workspace_viewports: HashMap::new(),
                generation: 0,
                pane_claims: HashMap::new(),
                pending_exit_closes: HashMap::new(),
                closing: Vec::new(),
                slots: HashMap::new(),
                retired: Vec::new(),
                restores: HashMap::new(),
                program_resumes: ProgramResumeTracker::default(),
                snapshots: snapshots.clone(),
            }),
            metadata,
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            probes: Arc::new(ProbeBudget::default()),
            host: None,
            plugins: crate::plugins::PluginBridge::default(),
            snapshots,
            host_id: None,
            runtime_dir: None,
        }
    }

    pub(crate) fn with_pty_context(
        mut self,
        host_id: String,
        runtime_dir: Option<std::path::PathBuf>,
    ) -> Self {
        self.host_id = Some(host_id);
        self.runtime_dir = runtime_dir;
        self
    }

    pub(crate) fn subscribe_display(
        &self,
    ) -> corvid_async::watch::Receiver<crate::sync::metadata::DisplayLayout> {
        self.metadata.subscribe_display()
    }

    pub(crate) fn plugins(&self) -> &crate::plugins::PluginBridge {
        &self.plugins
    }

    pub(crate) async fn active_mcp_focus_hints(&self) -> McpFocusHints {
        let Ok(hints) = timeout(
            Duration::from_millis(250),
            self.registry.request(|registry| {
                let focused_locations = registry
                    .clients
                    .values()
                    .filter_map(|client| {
                        client
                            .view
                            .as_ref()
                            .map(|view| (view.location.workspace, view.location.pane))
                    })
                    .collect();
                let last_input_unix_ms = registry
                    .terminal_observations
                    .iter()
                    .filter_map(|(pane, obs)| obs.last_input_unix_ms.map(|ts| (*pane, ts)))
                    .collect();
                McpFocusHints {
                    focused_locations,
                    last_input_unix_ms,
                }
            }),
        )
        .await
        else {
            return McpFocusHints::default();
        };
        hints
    }

    pub(crate) async fn invoke_plugin_command(
        &self,
        plugin_id: String,
        action_id: String,
    ) -> std::result::Result<Option<corvid_extension_host::PluginPaneLaunchState>, String> {
        let plugins = self.plugins.clone();
        crate::runtime::executor::blocking(move || {
            plugins.invoke_command(&plugin_id, &action_id, Duration::from_millis(3500))
        })
        .await
        .map_err(|_| "Plugin host is unavailable.".to_owned())?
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
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            probes: Arc::clone(&self.probes),
            host: self.host.clone(),
            plugins: self.plugins.clone(),
            snapshots: self.snapshots.clone(),
            host_id: self.host_id.clone(),
            runtime_dir: self.runtime_dir.clone(),
        }
    }

    pub(crate) async fn transaction<T: Send + 'static>(
        &self,
        apply: impl FnOnce(&mut Registry, &Self) -> T + Send + 'static,
    ) -> T {
        let workspaces = self.clone();
        self.registry
            .request(move |registry| apply(registry, &workspaces))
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

    pub(crate) async fn update_plugin_pane(
        &self,
        active: &Active,
        location: Location,
        title: Option<Option<String>>,
        state_json: Option<Option<String>>,
        status_summary: Option<Option<String>>,
    ) -> Reply<()> {
        let active = active.view();
        self.registry
            .request(move |registry| {
                registry.require_route(active.route)?;
                registry.require_workspace_control(active.route.client_id, active.location)?;
                if location.workspace != active.location.workspace {
                    return Err(writer_required());
                }
                let mut layout = registry.metadata.layout();
                if !layout.is_plugin_pane(location) {
                    return Err(ProtocolFault::new(
                        "InvalidArgument",
                        "target pane is not a plugin pane",
                    ));
                }
                Arc::make_mut(&mut layout)
                    .update_plugin_pane(location, title, state_json, status_summary)
                    .map_err(|_| invalid_layout())?;
                registry.publish_layout(layout, Vec::new());
                Ok(())
            })
            .await
    }

    pub(crate) async fn set_tab_auto_title(
        &self,
        active: &Active,
        location: Location,
        title: Option<String>,
    ) -> Reply<()> {
        let active = active.view();
        self.registry
            .request(move |registry| {
                registry.require_route(active.route)?;
                registry.require_workspace_control(active.route.client_id, active.location)?;
                if location.workspace != active.location.workspace {
                    return Err(writer_required());
                }
                let mut layout = registry.metadata.layout();
                if Arc::make_mut(&mut layout)
                    .set_tab_auto_name(location, title)
                    .map_err(|_| invalid_layout())?
                {
                    registry.publish_layout(layout, Vec::new());
                }
                Ok(())
            })
            .await
    }

    pub(crate) async fn rearrange_tab_panes(
        &self,
        route: ClientRoute,
        workspace: Uuid,
        tab: Uuid,
        operation: TabPaneRearrange,
    ) -> Reply<u64> {
        self.registry
            .request(move |registry| registry.rearrange_tab_panes(route, workspace, tab, operation))
            .await
    }

    pub(crate) async fn attach(
        &self,
        client: Uuid,
        mut target: AttachTarget,
        disconnect: Option<oneshot::Sender<()>>,
    ) -> Result<Active, AttachFailure> {
        let mut checked = None;
        let reserved = loop {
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
        let plugin_panes_enabled = target.plugin_panes_enabled;
        let (location, generation, terminal, previous, resume_token, mut reservation) =
            match reserved {
                ReservedAttach::Plugin {
                    location,
                    generation,
                } => {
                    let route = ClientRoute {
                        client_id: client,
                        connection_generation: generation,
                        view_revision: 1,
                        writer_lease_generation: generation,
                        terminal_id: None,
                    };
                    let active = Active {
                        location,
                        viewport: target.viewport,
                        route,
                        target: ActiveTarget::Plugin,
                        resume_token: None,
                        terminal_colors: target.terminal_colors.clone(),
                    };
                    let view = active.view();
                    let terminal_colors = active.terminal_colors.clone();
                    let palette_shortcut_hint = target.palette_shortcut_hint.clone();
                    self.registry
                        .request(move |registry| {
                            registry.clients.insert(
                                client,
                                Client {
                                    generation,
                                    keymap: target.keymap,
                                    plugin_panes_enabled,
                                    resume_token: None,
                                    terminal_colors,
                                    palette_shortcut_hint,
                                    view: None,
                                    tabs: HashMap::new(),
                                    workspaces: HashMap::new(),
                                    disconnect,
                                },
                            );
                            registry.record_view(&view);
                        })
                        .await;
                    self.sync_idle_viewports(&active).await;
                    return Ok(active);
                }
                ReservedAttach::Terminal(term) => {
                    let ReservedAttachTerminal {
                        location,
                        generation,
                        terminal,
                        previous,
                        resume_token,
                        reservation,
                    } = *term;
                    (
                        location,
                        generation,
                        terminal,
                        previous,
                        resume_token,
                        reservation,
                    )
                }
            };
        let (events, receiver) = mpsc::channel(EVENT_CAPACITY);
        let terminal_colors = target.terminal_colors.clone();
        let palette_shortcut_hint = target.palette_shortcut_hint.clone();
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
            palette_shortcut_hint: target.palette_shortcut_hint,
            events,
        };
        let opened = if let Some(route) = previous {
            terminal.transfer(route, spec).await.map(|(route, events)| {
                (
                    Active {
                        location,
                        viewport: target.viewport,
                        route: ClientRoute::from(route),
                        target: ActiveTarget::Terminal {
                            terminal,
                            events: receiver,
                        },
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
                        if target.terminal_id.is_some_and(|tid| {
                            !registry.live_terminal(tid).is_ok_and(|found| {
                                Some(found.1) == active.route.terminal_id && found.0 == location
                            })
                        }) =>
                    {
                        Ok((active, true))
                    }
                    Ok((mut active, _previous_events)) => {
                        active.resume_token = resume_token;
                        if let Some(previous) = previous {
                            registry.pane_claims.remove(&location.pane);
                            registry.insert_claim(location, client, generation);
                            if let Some(client) = registry.clients.get_mut(&previous.client_id) {
                                client.view = None;
                                disconnect_client(&mut client.disconnect);
                            }
                        }
                        registry.clients.insert(
                            client,
                            Client {
                                generation,
                                keymap: target.keymap,
                                plugin_panes_enabled,
                                resume_token,
                                terminal_colors: active.terminal_colors.clone(),
                                palette_shortcut_hint,
                                view: None,
                                tabs: HashMap::new(),
                                workspaces: HashMap::new(),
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
                        registry.release_pane_claims(client);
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
            self.sync_idle_viewports(&stale).await;
            return Ok(stale);
        }
        if let Some((terminal, route)) = stale.terminal_handle() {
            let _ = terminal.retire_view(route).await;
        }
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
        let mut location = if let Some(tid) = target.terminal_id {
            registry.live_terminal(tid)?.0
        } else {
            resolve(registry, &mut layout, target, !target.take_over)?
        };
        if target.take_over
            && target.tab.is_none()
            && target.pane.is_none()
            && let Some(view) = registry.writer_view(location.workspace)
        {
            location = view.location;
        }
        if layout.is_plugin_pane(location) {
            if !target.plugin_panes_enabled {
                return Err(ProtocolFault::new(
                    "UnsupportedCapability",
                    "plugin panes were not negotiated",
                )
                .into());
            }
            if target.take_over
                || target.resume_token.is_some()
                || target.expected_terminal.is_some()
                || target.launch.as_ref().is_some_and(|l| !l.if_empty)
            {
                return Err(ProtocolFault::new(
                    "InvalidArgument",
                    "cannot launch, take over, or resume a plugin pane",
                )
                .into());
            }
            registry.check_not_closing(location)?;
            let generation = registry.next_generation()?;
            return Ok(ReservedAttach::Plugin {
                location,
                generation,
            });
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
            registry.check_attach(location)?;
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
            registry.insert_claim(location, client, generation);
        }
        Ok(ReservedAttach::Terminal(Box::new(ReservedAttachTerminal {
            location,
            generation,
            terminal,
            previous,
            resume_token,
            reservation: SlotReservation {
                registry: self.registry.clone(),
                pane: location.pane,
                release_pane_claim: previous.is_none().then_some(client),
                cleanup_created_layout: created_layout.then_some(location),
                armed: true,
            },
        })))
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
                registry.require_workspace_control(client, active.location)?;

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
                let is_plugin = layout.is_plugin_pane(source);
                let terminal = if is_plugin {
                    if registry
                        .clients
                        .values()
                        .any(|c| c.view.as_ref().is_some_and(|v| v.location == source))
                    {
                        return Err(ProtocolFault::new(
                            "InputBusy",
                            "select another tab before moving this plugin pane",
                        ));
                    }
                    None
                } else {
                    Some(registry.movable_terminal(source)?)
                };
                let location = Arc::make_mut(&mut layout)
                    .move_pane_tab(source, destination)
                    .map_err(|_| {
                        ProtocolFault::new(
                            "InvalidLayout",
                            "move requires a single-pane tab and a different workspace",
                        )
                    })?;

                let mut terminal_proj = Vec::new();
                if let Some(terminal) = terminal {
                    registry
                        .slots
                        .get_mut(&location.pane)
                        .expect("validated terminal slot")
                        .workspace = destination;
                    registry.terminals.insert(terminal, location);
                    terminal_proj.extend(registry.terminal_projection_for(terminal));
                }
                registry.publish_layout(layout, terminal_proj);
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
        self.restart_terminal_inner(client_id, target, None).await
    }

    #[cfg(test)]
    pub(crate) async fn restart_terminal_with_launch(
        &self,
        client_id: Uuid,
        target: Location,
        launch: crate::terminal::Launch,
    ) -> Reply<(Uuid, Option<InputRoute>)> {
        self.restart_terminal_inner(client_id, target, Some(launch))
            .await
    }

    async fn restart_terminal_inner(
        &self,
        client_id: Uuid,
        target: Location,
        launch_override: Option<crate::terminal::Launch>,
    ) -> Reply<(Uuid, Option<InputRoute>)> {
        let (handle, cwd, old_view, client_resume_token, mut reservation) = self
            .transaction(move |registry, workspaces| {
                let client = registry.clients.get(&client_id).ok_or_else(target_gone)?;
                let layout = registry.metadata.layout();
                if !layout.contains(target) {
                    return Err(target_gone());
                }
                if layout.is_plugin_pane(target) {
                    return Err(ProtocolFault::new(
                        "InvalidArgument",
                        "cannot restart a plugin pane as a terminal",
                    ));
                }
                registry.require_pane_writer(client_id, target)?;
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
                    client_resume_token,
                    SlotReservation::for_pane(workspaces.registry.clone(), target.pane),
                ))
            })
            .await?;

        let result = handle.restart(cwd, launch_override).await;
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
                    route: ClientRoute::from(route),
                    location: target,
                    viewport,
                    input_mode,
                });
                registry.pane_claims.insert(
                    target.pane,
                    Claim {
                        client: client_id,
                        generation: route.writer_lease_generation,
                    },
                );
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
        route: ClientRoute,
        workspace: Uuid,
        tab: Uuid,
        placement: TabPlacement,
    ) -> Reply<u64> {
        self.registry
            .request(move |registry| registry.reorder_tab(route, workspace, tab, placement))
            .await
    }

    pub(crate) async fn record_view(&self, active: &Active) {
        let active_view = active.view();
        self.registry
            .request(move |registry| {
                registry.record_view(&active_view);
            })
            .await;
        self.sync_idle_viewports(active).await;
    }

    pub(crate) async fn sync_idle_viewports(&self, active: &Active) {
        let active_view = active.view();
        let targets: Option<(Keymap, Vec<(Location, TerminalHandle)>)> = self
            .registry
            .request(move |registry| {
                let keymap = registry.clients.get(&active_view.route.client_id)?.keymap;
                let layout = registry.metadata.layout();
                let mut idle = Vec::new();
                for location in layout.locations() {
                    if location.workspace != active_view.location.workspace
                        || location.pane == active_view.location.pane
                        || registry.pane_claims.contains_key(&location.pane)
                    {
                        continue;
                    }
                    let Some(slot) = registry.slots.get(&location.pane) else {
                        continue;
                    };
                    if !slot.reserved && slot.terminal.has_live_terminal() {
                        idle.push((location, slot.terminal.clone()));
                    }
                }
                Some((keymap, idle))
            })
            .await;
        let Some((keymap, idle)) = targets else {
            return;
        };
        for (location, terminal) in idle {
            terminal.sync_idle_viewport(active_view.viewport, location, keymap);
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) async fn preview_viewport(&self, pane_id: Uuid) -> Option<Viewport> {
        let rx = self
            .registry
            .request(move |registry| {
                registry
                    .slots
                    .get(&pane_id)
                    .and_then(|slot| slot.terminal.try_preview_snapshot())
            })
            .await?;
        rx.await.ok()?.ok().map(|(viewport, _)| viewport)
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
        let reserved = loop {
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
        match reserved {
            ReservedSwitch::Plugin {
                location,
                created_layout,
            } => {
                let transition_result: Reply<(u64, bool)> = async {
                    let paste_discarded = match old.terminal_handle() {
                        Some((terminal, route)) => terminal.fence(route).await?,
                        None => false,
                    };
                    let next_revision = old.route.view_revision.checked_add(1).ok_or_else(limit)?;
                    Ok((next_revision, paste_discarded))
                }
                .await;
                let (next_revision, paste_discarded) = match transition_result {
                    Ok(ok) => ok,
                    Err(fault) => {
                        if created_layout {
                            self.transaction(move |registry, workspaces| {
                                let mut current = workspaces.metadata.layout();
                                if Arc::make_mut(&mut current)
                                    .close(CloseTarget::Pane(location))
                                    .is_ok()
                                {
                                    registry.publish_layout(current, Vec::new());
                                }
                            })
                            .await;
                        }
                        return Err(fault);
                    }
                };
                let next_route = ClientRoute {
                    client_id: old.route.client_id,
                    connection_generation: old.route.connection_generation,
                    view_revision: next_revision,
                    writer_lease_generation: old.route.writer_lease_generation,
                    terminal_id: None,
                };
                let active = Active {
                    location,
                    viewport: old.viewport,
                    route: next_route,
                    target: ActiveTarget::Plugin,
                    resume_token: None,
                    terminal_colors: old.terminal_colors.clone(),
                };
                let view = active.view();
                self.registry
                    .request(move |registry| {
                        registry.record_view(&view);
                    })
                    .await;
                Ok(Some(Switched {
                    active,
                    paste_discarded,
                }))
            }
            ReservedSwitch::Terminal(term) => {
                let ReservedSwitchTerminal {
                    location,
                    terminal,
                    spec,
                    events,
                    created_layout,
                    mut reservation,
                } = *term;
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
        }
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
            if layout.is_plugin_pane(location) {
                if !registry.clients[&client].plugin_panes_enabled {
                    return Err(ProtocolFault::new(
                        "UnsupportedCapability",
                        "plugin panes were not negotiated",
                    )
                    .into());
                }
                if launch.is_some() {
                    return Err(ProtocolFault::new(
                        "InvalidArgument",
                        "cannot launch a terminal in a plugin pane",
                    )
                    .into());
                }
                registry.check_not_closing(location)?;
                let existed = workspaces.metadata.layout().contains(location);
                if !existed {
                    registry.publish_layout(layout, Vec::new());
                }
                return Ok(Some(ReservedSwitch::Plugin {
                    location,
                    created_layout: !existed,
                }));
            }
            registry.check_pane_available(client, location)?;
            let lease_generation = old.route.writer_lease_generation;
            let existed = workspaces.metadata.layout().contains(location);
            let reserved = workspaces.reserve_view(
                registry,
                &old,
                location,
                lease_generation,
                launch,
                !existed,
            )?;
            if let ReservedSwitch::Terminal(term) = &reserved
                && term.spec.launch.is_some()
            {
                registry.publish_layout(layout, Vec::new());
            }
            Ok(Some(reserved))
        })
        .await
    }

    pub(crate) async fn flush_cold_snapshots(&self, timeout_budget: Duration) {
        let Some(snapshots) = self.snapshots.clone() else {
            return;
        };
        let (policy, _) = snapshots.effective_policy();
        if !policy.enabled {
            return;
        }
        let Ok(targets) = timeout(
            COMMAND_TIMEOUT.min(timeout_budget),
            self.registry.request(|registry| {
                registry
                    .slots
                    .iter()
                    .filter(|(_, slot)| !slot.reserved && slot.terminal.has_live_terminal())
                    .map(|(pane, slot)| (*pane, slot.terminal.clone()))
                    .collect::<Vec<_>>()
            }),
        )
        .await
        else {
            return;
        };
        let _ = timeout(timeout_budget, async {
            for chunk in targets.chunks(2) {
                futures_util::future::join_all(chunk.iter().map(|(pane, handle)| {
                    export_and_save_cold_snapshot(
                        *pane,
                        handle.clone(),
                        Arc::clone(&snapshots),
                        policy,
                    )
                }))
                .await;
            }
        })
        .await;
    }

    pub(crate) fn spawn_cold_snapshot_loop(self: &Arc<Self>) -> Task {
        let workspaces = Arc::clone(self);
        crate::runtime::executor::spawn(async move {
            use crate::sync::cold_snapshots::{IDLE_DEBOUNCE, MAX_DIRTY_STALENESS};

            struct PaneState {
                saved_version: u64,
                last_seen_version: u64,
                last_activity: Instant,
                first_dirty: Instant,
                last_saved: Instant,
                last_attempt: Instant,
            }

            let mut states: HashMap<Uuid, PaneState> = HashMap::new();
            loop {
                crate::runtime::executor::time::sleep(Duration::from_secs(5)).await;
                let Some(snapshots) = workspaces.snapshots.clone() else {
                    break;
                };
                let (policy, _) = snapshots.effective_policy();
                if !policy.enabled {
                    states.clear();
                    continue;
                }
                let live_panes: Vec<(Uuid, TerminalHandle, u64)> = workspaces
                    .registry
                    .request(|registry| {
                        registry
                            .slots
                            .iter()
                            .filter(|(_, slot)| !slot.reserved && slot.terminal.has_live_terminal())
                            .map(|(pane, slot)| {
                                (
                                    *pane,
                                    slot.terminal.clone(),
                                    slot.terminal.screen_version_current(),
                                )
                            })
                            .collect()
                    })
                    .await;
                let live_ids: std::collections::HashSet<Uuid> =
                    live_panes.iter().map(|(id, _, _)| *id).collect();
                states.retain(|pane, _| live_ids.contains(pane));

                let now = Instant::now();
                let interval = Duration::from_secs(policy.checkpoint_interval_secs);
                let mut due = Vec::new();
                for (pane, handle, version) in live_panes {
                    let state = states.entry(pane).or_insert_with(|| PaneState {
                        saved_version: 0,
                        last_seen_version: 0,
                        last_activity: now,
                        first_dirty: now,
                        last_saved: now,
                        last_attempt: now,
                    });
                    if version != state.last_seen_version {
                        if state.last_seen_version == state.saved_version {
                            state.first_dirty = now;
                        }
                        state.last_seen_version = version;
                        state.last_activity = now;
                    }
                    if version != state.saved_version {
                        let backoff_elapsed =
                            now.saturating_duration_since(state.last_attempt) >= interval;
                        let idle_due = backoff_elapsed
                            && now.saturating_duration_since(state.last_activity) >= IDLE_DEBOUNCE
                            && now.saturating_duration_since(state.last_saved) >= interval;
                        let stale_due = backoff_elapsed
                            && now.saturating_duration_since(state.first_dirty)
                                >= interval.max(MAX_DIRTY_STALENESS);
                        if idle_due || stale_due {
                            due.push((pane, handle, version));
                        }
                    }
                }
                for chunk in due.chunks(2) {
                    let results = futures_util::future::join_all(chunk.iter().map(
                        |(pane, handle, version)| {
                            let pane = *pane;
                            let version = *version;
                            let handle = handle.clone();
                            let snapshots = Arc::clone(&snapshots);
                            async move {
                                let saved =
                                    export_and_save_cold_snapshot(pane, handle, snapshots, policy)
                                        .await;
                                (pane, version, saved)
                            }
                        },
                    ))
                    .await;
                    let completed_at = Instant::now();
                    let mut any_saved = false;
                    for (pane, version, saved) in results {
                        if let Some(state) = states.get_mut(&pane) {
                            state.last_attempt = completed_at;
                            if saved {
                                state.saved_version = version;
                                state.last_saved = completed_at;
                                state.first_dirty = completed_at;
                                any_saved = true;
                            }
                        }
                    }
                    if any_saved {
                        workspaces.republish_layout().await;
                    }
                }
            }
        })
    }

    pub(crate) async fn republish_layout(&self) {
        let _ = self
            .registry
            .request(|registry| {
                let projection = registry.layout_projection();
                registry.publish(vec![projection]);
            })
            .await;
    }

    pub(crate) async fn get_snapshot_policy(
        &self,
    ) -> Result<corvid_protocol::wire::SnapshotPolicyState, ProtocolFault> {
        let snapshots = self.snapshots.clone().ok_or_else(|| {
            ProtocolFault::new("UnsupportedCapability", "cold snapshots are unavailable")
        })?;
        crate::runtime::executor::blocking(move || snapshots.policy_state())
            .await
            .map_err(|error| ProtocolFault::new("Internal", &error.to_string()))
    }

    pub(crate) async fn set_snapshot_policy(
        &self,
        config: corvid_protocol::wire::SnapshotPolicyConfig,
    ) -> Result<corvid_protocol::wire::SnapshotPolicyState, ProtocolFault> {
        let snapshots = self.snapshots.clone().ok_or_else(|| {
            ProtocolFault::new("UnsupportedCapability", "cold snapshots are unavailable")
        })?;
        let next = crate::sync::cold_snapshots::policy_from_wire(&config);
        let result = crate::runtime::executor::blocking(move || -> Result<_, ProtocolFault> {
            if snapshots.locked_off() && next.enabled {
                return Err(ProtocolFault::new(
                    "ColdSnapshotsLocked",
                    snapshots
                        .locked_reason()
                        .unwrap_or("cold snapshot persistence is locked off"),
                ));
            }
            snapshots
                .set_policy(next)
                .map_err(|error| ProtocolFault::new("Internal", &error.to_string()))?;
            Ok(snapshots.policy_state())
        })
        .await
        .map_err(|error| ProtocolFault::new("Internal", &error.to_string()))??;
        self.republish_layout().await;
        Ok(result)
    }

    pub(crate) async fn clear_snapshots(
        &self,
        pane_id: Option<Uuid>,
    ) -> Result<corvid_protocol::wire::SnapshotsCleared, ProtocolFault> {
        let snapshots = self.snapshots.clone().ok_or_else(|| {
            ProtocolFault::new("UnsupportedCapability", "cold snapshots are unavailable")
        })?;
        let cleared = crate::runtime::executor::blocking(move || match pane_id {
            Some(id) => snapshots.clear_pane(id),
            None => snapshots.clear_all(),
        })
        .await
        .map_err(|error| ProtocolFault::new("Internal", &error.to_string()))?
        .map_err(|error| ProtocolFault::new("Internal", &error.to_string()))?;
        if cleared.removed_count > 0 {
            self.republish_layout().await;
        }
        Ok(cleared)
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
        let mut phases = Vec::with_capacity(slots.len());
        for slot in slots.into_values() {
            phases.push(slot.terminal.worker_phase());
            workers.push(slot.task);
        }
        shutdown_workers(workers, WORKSPACE_SHUTDOWN_TIMEOUT)
            .await
            .with_context(|| {
                let states: Vec<_> = phases
                    .iter()
                    .map(|phase| {
                        crate::terminal::worker_phase_name(
                            phase.load(std::sync::atomic::Ordering::Relaxed),
                        )
                    })
                    .collect();
                format!("worker phases: {states:?}")
            })
    }
}

async fn export_and_save_cold_snapshot(
    pane_id: Uuid,
    terminal: TerminalHandle,
    snapshots: Arc<crate::sync::cold_snapshots::ColdSnapshotManager>,
    policy: crate::sync::cold_snapshots::ColdSnapshotPolicy,
) -> bool {
    let max_bytes = crate::sync::cold_snapshots::max_compressed_bytes(policy.include_kitty_images);
    let Ok(Some(exported)) = terminal
        .export_cold_snapshot(policy.include_kitty_images, max_bytes)
        .await
    else {
        return false;
    };
    crate::runtime::executor::blocking(move || snapshots.save_exported(pane_id, &exported).is_ok())
        .await
        .unwrap_or(false)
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
        route: ClientRoute,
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
        self.require_workspace_control(route.client_id, active.location)?;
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

    pub(crate) fn rearrange_tab_panes(
        &mut self,
        route: ClientRoute,
        workspace: Uuid,
        tab: Uuid,
        operation: TabPaneRearrange,
    ) -> Reply<u64> {
        self.require_route(route)?;
        let active = self.clients[&route.client_id]
            .view
            .as_ref()
            .expect("validated route");
        if workspace != active.location.workspace {
            return Err(writer_required());
        }
        self.require_workspace_control(route.client_id, active.location)?;
        self.require_publication()?;

        if self.closing.iter().any(|target| {
            target.workspace() == workspace
                && match target {
                    CloseTarget::Workspace(_) => true,
                    CloseTarget::Tab { tab: closing, .. } => *closing == tab,
                    CloseTarget::Pane(location) => location.tab == tab,
                }
        }) {
            return Err(input_busy());
        }

        let mut layout = self.metadata.layout();
        let changed = match operation {
            TabPaneRearrange::FlipSplitAxis(pane) => Arc::make_mut(&mut layout)
                .flip_split_axis(Location {
                    workspace,
                    tab,
                    pane,
                })
                .map_err(|_| target_gone())?,
            TabPaneRearrange::SwapPanes(pane_a, pane_b) => Arc::make_mut(&mut layout)
                .swap_panes(workspace, tab, pane_a, pane_b)
                .map_err(|_| target_gone())?,
            TabPaneRearrange::MovePane {
                source,
                target,
                placement,
            } => Arc::make_mut(&mut layout)
                .rearrange_pane(workspace, tab, source, target, placement)
                .map_err(|_| target_gone())?,
        };
        if changed {
            self.publish_layout(layout, Vec::new());
        }
        self.publication.sequence()
    }

    pub(crate) fn publish(&mut self, projections: Vec<Projection>) {
        self.commit(projections, None);
    }

    fn layout_projection_for(&self, layout: &Layout) -> Projection {
        let resumes = self.metadata.pane_resume_summaries();
        let saved_snapshots = self
            .snapshots
            .as_deref()
            .map(crate::sync::cold_snapshots::ColdSnapshotManager::saved_timestamps)
            .unwrap_or_default();
        projection::named_layout_with_metadata(layout, &self.titles, &resumes, &saved_snapshots)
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

    fn commit(&mut self, projections: Vec<Projection>, layout: Option<Arc<Layout>>) {
        let layout_changed = layout.is_some();
        if let Some(layout) = layout {
            self.metadata.update(layout);
        }
        if layout_changed {
            self.metadata.publish_display(&self.titles);
        }
        self.publication.commit(projections);
    }

    pub(super) fn require_publication(&self) -> Reply<()> {
        if self.publication.sequence()? == u64::MAX {
            Err(ProtocolFault::new(
                "LimitExceeded",
                "publication sequence exhausted",
            ))
        } else {
            Ok(())
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn insert_test_terminal(&mut self, id: Uuid, location: Location) {
        self.terminals.insert(id, location);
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
            .insert(id, (host_version, host_outdated));
        if let Some(projection) = self.terminal_projection_for(id) {
            self.publish(vec![projection]);
        }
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
        let program_resume = display.program_resumes.get(&location.pane).cloned();
        let mut context = display.execution_contexts.get(&location.pane).cloned();

        if let Some(ctx) = obs.execution_context {
            self.metadata
                .publish_execution_context(location.pane, ctx.clone());
            context = ctx;
            emit_terminal = true;
        }

        if !obs.program_status_transitions.is_empty() {
            let status = obs.program_status_transitions.into_iter().last().flatten();
            let entry = self.terminal_observations.entry(id).or_default();
            entry.program_status_observed_unix_ms = status.as_ref().map(|_| unix_ms());
            self.metadata.publish_program_status(location.pane, status);
            emit_terminal = true;
        }

        if let Some(dir) = obs.reported_directory {
            self.metadata.publish_reported_directory(location.pane, dir);
            emit_terminal = true;
        }

        if let Some(vars) = obs.user_vars {
            self.metadata.publish_user_vars(location.pane, vars);
            emit_terminal = true;
        }

        if let Some(cwd) = obs.cwd {
            self.record_cwd(id, &cwd, CwdSource::ProcessDirectory);
        }

        if let Some(process) = obs.process {
            self.metadata.publish_process(location.pane, process);
            emit_terminal = true;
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
            let mut meta_changed = false;
            if let Some(updated) = next_resume {
                meta_changed |= if explicit_clear && updated.is_none() {
                    self.program_resumes.clear_plugin_owner(id, None);
                    self.metadata.clear_program_resume(location.pane)
                } else {
                    self.metadata.observe_program_resume(location, updated)
                };
            }
            if obs.sweep_program_resumes
                && let Some(expired_plugin_id) =
                    self.program_resumes.sweep_exited_plugin_owner(id, now)
            {
                meta_changed |= self
                    .metadata
                    .clear_plugin_resume(location.pane, Some(&expired_plugin_id));
            }
            let next_summary = self.metadata.effective_resume_summary(location.pane);
            if next_summary != program_resume {
                self.metadata
                    .publish_program_resume(location.pane, next_summary);
                emit_terminal = true;
            }
            if meta_changed {
                emit_layout = true;
            }
        }

        if let Some(last) = obs.notifications.into_iter().last() {
            let entry = self.terminal_observations.entry(id).or_default();
            entry.next_notification_seq = entry.next_notification_seq.saturating_add(1);
            entry.last_notification = Some(TerminalNotificationObservation {
                sequence: entry.next_notification_seq,
                observed_unix_ms: unix_ms(),
                id: last.id,
                title: last.title,
                body: last.body,
                action: last.action,
            });
            emit_terminal = true;
        }

        if let Some(exit_status) = obs.exit_status {
            self.terminal_observations.remove(&id);
            self.metadata.publish_program_status(location.pane, None);
            self.terminal_exits.insert(id, exit_status.clone());
            self.metadata
                .publish_exit_status(location.pane, Some(exit_status));
            emit_terminal = true;
        }

        if emit_layout || emit_terminal {
            let mut projections = Vec::new();
            if emit_layout {
                projections.push(self.layout_projection());
            }
            if emit_terminal && let Some(projection) = self.terminal_projection_for(id) {
                projections.push(projection);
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
        let final_status = transitions.into_iter().last().flatten();
        let entry = self.terminal_observations.entry(id).or_default();
        entry.program_status_observed_unix_ms = final_status.as_ref().map(|_| unix_ms());
        self.metadata
            .publish_program_status(location.pane, final_status);
        if let Some(projection) = self.terminal_projection_for(id) {
            self.publish(vec![projection]);
        }
    }

    pub(crate) fn record_terminal_input(&mut self, id: Uuid) {
        if !self.terminals.contains_key(&id) {
            return;
        }
        let should_publish = self
            .terminal_observations
            .get_mut(&id)
            .is_some_and(|entry| {
                let Some(notif) = entry.last_notification.as_ref() else {
                    return false;
                };
                let is_show = notif.action == TerminalNotificationAction::Show as i32;
                if !is_show {
                    return false;
                }
                let already_recorded = entry
                    .last_input_unix_ms
                    .is_some_and(|ts| ts >= notif.observed_unix_ms);
                if already_recorded {
                    return false;
                }
                entry.last_input_unix_ms = Some(unix_ms().max(notif.observed_unix_ms));
                true
            });
        if should_publish && let Some(projection) = self.terminal_projection_for(id) {
            self.publish(vec![projection]);
        }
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
        self.metadata.publish_user_vars(location.pane, user_vars);
        if let Some(projection) = self.terminal_projection_for(id) {
            self.publish(vec![projection]);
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
            .record_cwd(location, observation)
            .is_ok()
        {
            self.metadata.update(layout);
            self.metadata.publish_display(&self.titles);
        }
    }

    #[cfg(test)]
    pub(crate) fn terminal_closed(&mut self, id: Uuid, association: Option<Uuid>) {
        self.terminal_closed_with_exit(id, association, false, false, None);
    }

    pub(crate) fn terminal_closed_with_exit(
        &mut self,
        id: Uuid,
        _association: Option<Uuid>,
        process_exited: bool,
        clean_exit: bool,
        notified_client: Option<Uuid>,
    ) {
        self.terminal_observations.remove(&id);
        let clear_resume = self.program_resumes.terminal_closed(id, clean_exit);
        self.terminal_hosts.remove(&id);
        self.terminal_exits.remove(&id);
        let removed_terminal = self.terminals.remove(&id);
        if let Some(location) = removed_terminal {
            self.metadata.publish_program_status(location.pane, None);
            self.metadata.publish_exit_status(location.pane, None);
            self.metadata.publish_program_resume(location.pane, None);
            self.metadata
                .publish_reported_directory(location.pane, None);
            self.metadata.publish_execution_context(location.pane, None);
            self.metadata.publish_user_vars(location.pane, Vec::new());
            self.metadata.publish_process(location.pane, None);
            if clear_resume || clean_exit {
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
                .is_some_and(|view| view.route.terminal_id == Some(id))
            {
                if let Some(view) = &client.view {
                    self.pane_claims.remove(&view.location.pane);
                }
                client.view = None;
                cleared.push(*client_id);
            }
        }
        let notified_was_viewing =
            notified_client.is_some_and(|client_id| cleared.contains(&client_id));
        projections.extend(
            cleared
                .into_iter()
                .map(|client| self.client_projection(client)),
        );

        let mut closed_layout = None;
        if process_exited
            && clean_exit
            && let Some(location) = removed_terminal
        {
            let already_closing = self.closing.iter().any(|target| target.contains(location));
            if !already_closing {
                if let Some(client_id) = notified_client.filter(|_| notified_was_viewing) {
                    self.pending_exit_closes
                        .insert(location.pane, (client_id, location));
                } else if !self.pane_claims.contains_key(&location.pane)
                    && self
                        .slots
                        .get(&location.pane)
                        .is_none_or(|slot| !slot.reserved)
                {
                    let mut layout = self.metadata.layout();
                    if let Ok(removed) =
                        Arc::make_mut(&mut layout).close(CloseTarget::Pane(location))
                    {
                        self.retire_closed_panes(&removed, &mut projections);
                        closed_layout = Some(layout);
                    }
                }
            }
        }

        if let Some(layout) = closed_layout {
            projections.retain(|(group, _)| !matches!(group, Group::Layout));
            self.publish_layout(layout, projections);
        } else {
            self.publish(projections);
        }
    }

    fn record_view(&mut self, active: &View) {
        if self.set_view(active) {
            self.publish_client(active.route.client_id);
        }
        self.close_pending_exit_panes(active.route.client_id);
    }

    fn set_view(&mut self, active: &View) -> bool {
        let route = active.route;
        let layout = self.metadata.layout();
        let valid_view = match route.terminal_id {
            Some(tid) => self.terminals.contains_key(&tid),
            None => layout.is_plugin_pane(active.location),
        };
        let view = valid_view.then_some(ClientView {
            route,
            location: active.location,
            viewport: active.viewport.outer,
            input_mode: InputMode::Passthrough,
        });
        if let Some(client) = self.clients.get_mut(&route.client_id)
            && client.generation == route.connection_generation
        {
            if view.is_some()
                && let Some(tid) = route.terminal_id
                && let Some(slot) = self.slots.get_mut(&active.location.pane)
            {
                slot.resume_token = client.resume_token.map(|token| (tid, token));
            }
            if view.is_some() {
                self.workspace_viewports.retain(|workspace, _| {
                    layout.locations().any(|loc| loc.workspace == *workspace)
                });
                self.workspace_viewports
                    .insert(active.location.workspace, (active.viewport, client.keymap));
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
            match route.terminal_id {
                Some(_) => {
                    self.pane_claims.retain(|pane, claim| {
                        claim.client != route.client_id || *pane == active.location.pane
                    });
                }
                None => {
                    self.pane_claims
                        .retain(|_, claim| claim.client != route.client_id);
                }
            }
            return true;
        }
        false
    }

    pub(crate) fn record_input_mode(&mut self, route: InputRoute, mode: InputMode) {
        let client_route = ClientRoute::from(route);
        if let Some(view) = self
            .clients
            .get_mut(&route.client_id)
            .and_then(|client| client.view.as_mut())
            && view.route == client_route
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
        Some(ClientState {
            client_id: id.to_string(),
            connection_generation: client.generation,
            keymap: Some(ClientKeymap {
                tabs: client.keymap.tabs,
                panes: client.keymap.panes,
            }),
            pane_writer_view: view.and_then(|view| {
                let terminal_id = view.route.terminal_id?;
                Some(PaneWriterView {
                    terminal_id: terminal_id.to_string(),
                    selection: Some(projection::selection(view.location)),
                    view_revision: view.route.view_revision,
                    viewport: Some(viewport(view)),
                    input_mode: mode(view),
                    lease_generation: view.route.writer_lease_generation,
                })
            }),
        })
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
    pub(crate) process: Option<Option<corvid_protocol::wire::TerminalProcessInfo>>,
    pub(crate) notifications: Vec<corvid_protocol::wire::TerminalNotification>,
    pub(crate) program_resume_events: Vec<corvid_vt::ProgramResumeEvent>,
    pub(crate) sweep_program_resumes: bool,
    pub(crate) exit_status: Option<TerminalExitStatus>,
}

impl RegistryObservation {
    pub(crate) fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.program_status_transitions.is_empty()
            && self.reported_directory.is_none()
            && self.execution_context.is_none()
            && self.user_vars.is_none()
            && self.cwd.is_none()
            && self.process.is_none()
            && self.notifications.is_empty()
            && self.program_resume_events.is_empty()
            && !self.sweep_program_resumes
            && self.exit_status.is_none()
    }
}

impl Registry {
    fn terminal_projection_for(&self, id: Uuid) -> Option<Projection> {
        let &location = self.terminals.get(&id)?;
        let display = self.metadata.display();
        let (host_version, host_outdated) =
            self.terminal_hosts.get(&id).cloned().unwrap_or_default();
        let obs = self.terminal_observations.get(&id);
        let state = TerminalState {
            terminal_id: id.to_string(),
            location: Some(projection::selection(location)),
            program_status: display.program_statuses.get(&location.pane).cloned(),
            program_resume: display.program_resumes.get(&location.pane).cloned(),
            reported_directory: display.reported_directories.get(&location.pane).cloned(),
            execution_context: display.execution_contexts.get(&location.pane).cloned(),
            user_vars: display
                .user_vars
                .get(&location.pane)
                .cloned()
                .unwrap_or_default(),
            host_version,
            host_outdated,
            exit_status: self.terminal_exits.get(&id).cloned(),
            program_status_observed_unix_ms: obs.and_then(|o| o.program_status_observed_unix_ms),
            last_input_unix_ms: obs.and_then(|o| o.last_input_unix_ms),
            last_notification: obs.and_then(|o| o.last_notification.clone()),
            process: display.processes.get(&location.pane).cloned(),
        };
        Some((
            Group::Terminal(id),
            vec![projection::entry(EntityBody::Terminal(state))],
        ))
    }
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

pub(super) fn no_client() -> ProtocolFault {
    ProtocolFault::new(
        "NoAttachedClient",
        "requested terminal client is unavailable",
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
        route: ClientRoute::from(route),
        target: ActiveTarget::Terminal {
            terminal,
            events: receiver,
        },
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
    let paste_discarded = match old.terminal_handle() {
        Some((old_terminal, old_route)) => old_terminal.fence(old_route).await?,
        None => false,
    };
    let (next_terminal, next_route) = active
        .terminal_handle()
        .expect("opened pane must be a terminal");
    next_terminal.activate(next_route, active.viewport).await?;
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

fn find_pane_in_node(node: &corvid_core::layout::Node, target_pane: Uuid) -> Option<Uuid> {
    match node {
        corvid_core::layout::Node::Pane { id, .. } => (*id == target_pane).then_some(*id),
        corvid_core::layout::Node::Split { children, .. } => children
            .iter()
            .find_map(|child| find_pane_in_node(child, target_pane)),
    }
}

fn find_pane_in_workspace(
    workspace: &corvid_core::layout::Workspace,
    pane_id: Uuid,
) -> Option<Location> {
    workspace.tabs.iter().find_map(|tab| {
        find_pane_in_node(&tab.root, pane_id).map(|pane| Location {
            workspace: workspace.id,
            tab: tab.id,
            pane,
        })
    })
}

fn find_plugin_pane_in_node(
    node: &corvid_core::layout::Node,
    plugin_id: &str,
    view_kind: &str,
) -> Option<Uuid> {
    match node {
        corvid_core::layout::Node::Pane {
            id,
            content: corvid_core::layout::PaneContent::Plugin(spec),
            ..
        } if spec.plugin_id == plugin_id && spec.view_kind == view_kind => Some(*id),
        corvid_core::layout::Node::Pane { .. } => None,
        corvid_core::layout::Node::Split { children, .. } => children
            .iter()
            .find_map(|child| find_plugin_pane_in_node(child, plugin_id, view_kind)),
    }
}

fn find_plugin_pane_in_tab(
    workspace_id: Uuid,
    tab: &corvid_core::layout::Tab,
    plugin_id: &str,
    view_kind: &str,
) -> Option<Location> {
    find_plugin_pane_in_node(&tab.root, plugin_id, view_kind).map(|pane| Location {
        workspace: workspace_id,
        tab: tab.id,
        pane,
    })
}

fn first_pane_in_node(node: &corvid_core::layout::Node) -> Option<Uuid> {
    match node {
        corvid_core::layout::Node::Pane { id, .. } => Some(*id),
        corvid_core::layout::Node::Split { children, .. } => {
            children.iter().find_map(first_pane_in_node)
        }
    }
}

fn first_pane_in_workspace(workspace: &corvid_core::layout::Workspace) -> Option<Location> {
    workspace.tabs.iter().find_map(|tab| {
        first_pane_in_node(&tab.root).map(|pane| Location {
            workspace: workspace.id,
            tab: tab.id,
            pane,
        })
    })
}

fn is_shell_wrapper_argv0(argv0: &str) -> bool {
    let base = argv0
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(argv0)
        .to_ascii_lowercase();
    matches!(
        base.as_str(),
        "sh" | "bash"
            | "zsh"
            | "fish"
            | "dash"
            | "ash"
            | "ksh"
            | "mksh"
            | "csh"
            | "tcsh"
            | "nu"
            | "cmd"
            | "cmd.exe"
            | "powershell"
            | "powershell.exe"
            | "pwsh"
            | "pwsh.exe"
            | "sh.exe"
            | "bash.exe"
            | "zsh.exe"
            | "fish.exe"
            | "nu.exe"
    )
}

fn apply_register_plugin_resume(
    registry: &mut Registry,
    spec: RegisterPluginResumeSpec,
) -> Reply<()> {
    if !corvid_protocol::valid_plugin_id(&spec.plugin_id) {
        return Err(ProtocolFault::new("InvalidArgument", "invalid plugin_id"));
    }
    #[cfg(unix)]
    let current_uid = {
        let uid = nix::unistd::geteuid().as_raw();
        if uid == 0 {
            return Err(ProtocolFault::new(
                "PermissionDenied",
                "plugin resume registration is disabled for root",
            ));
        }
        Some(uid)
    };
    #[cfg(not(unix))]
    let current_uid: Option<u32> = None;

    if spec.argv.is_empty()
        || spec.argv.len() > corvid_vt::MAX_PROGRAM_RESUME_ARGV
        || spec
            .argv
            .iter()
            .any(|arg| arg.len() > 4096 || arg.chars().any(char::is_control))
        || !corvid_vt::valid_program_resume_argv0(&spec.argv[0], cfg!(windows))
        || is_shell_wrapper_argv0(&spec.argv[0])
    {
        return Err(ProtocolFault::new(
            "InvalidArgument",
            "invalid or shell-wrapped resume argv",
        ));
    }

    let (&terminal_id, &location) = registry
        .terminals
        .iter()
        .find(|(_, loc)| loc.pane == spec.pane_id)
        .ok_or_else(target_gone)?;
    let layout = registry.metadata.layout();
    if layout.is_plugin_pane(location) {
        return Err(ProtocolFault::new(
            "InvalidArgument",
            "cannot register resume on a plugin pane",
        ));
    }

    let resolved_cwd = match spec.cwd {
        Some(raw) => {
            if !corvid_vt::is_program_resume_absolute_path(&raw, cfg!(windows)) {
                return Err(ProtocolFault::new(
                    "InvalidArgument",
                    "resume cwd must be an absolute path",
                ));
            }
            Some(raw)
        }
        None => layout
            .last_cwd(location)
            .and_then(|obs| crate::runtime::platform::decode_os_string(&obs.path))
            .map(|os| os.to_string_lossy().into_owned())
            .filter(|path| corvid_vt::is_program_resume_absolute_path(path, cfg!(windows))),
    };
    if spec.cwd_required && resolved_cwd.is_none() {
        return Err(ProtocolFault::new(
            "InvalidArgument",
            "cwd_required requires a valid absolute working directory",
        ));
    }

    if let Some(pid) = spec.owner_pid {
        #[cfg(any(target_os = "linux", target_os = "macos", windows))]
        match crate::process::inspect_program_owner(pid) {
            Ok(owner) => {
                let same_uid = match (owner.uid, current_uid) {
                    (Some(owner_uid), Some(expected_uid)) => owner_uid == expected_uid,
                    _ => true,
                };
                if !owner.same_user || !same_uid {
                    return Err(ProtocolFault::new(
                        "PermissionDenied",
                        "owner_pid belongs to a different user",
                    ));
                }
            }
            Err(crate::process::OwnerLookupError::Gone) => {
                return Err(ProtocolFault::new("TargetGone", "owner_pid is not live"));
            }
            Err(crate::process::OwnerLookupError::Unavailable) => {}
        }
        registry.program_resumes.set_plugin_owner(
            terminal_id,
            spec.plugin_id.clone(),
            pid,
            std::time::Instant::now(),
        );
    } else {
        registry
            .program_resumes
            .clear_plugin_owner(terminal_id, None);
    }

    let reported_unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    let prev_summary = registry
        .metadata
        .display()
        .program_resumes
        .get(&location.pane)
        .cloned();
    let meta_changed = registry.metadata.observe_plugin_resume(
        location,
        crate::sync::metadata::SavedPluginResume {
            plugin_id: spec.plugin_id,
            argv: spec.argv,
            cwd: resolved_cwd,
            cwd_required: spec.cwd_required,
            owner_uid: current_uid,
            reported_unix_secs,
        },
    );
    let next_summary = registry.metadata.effective_resume_summary(location.pane);
    let mut projections = Vec::new();
    if next_summary != prev_summary {
        registry
            .metadata
            .publish_program_resume(location.pane, next_summary);
        if let Some(projection) = registry.terminal_projection_for(terminal_id) {
            projections.push(projection);
        }
    }
    if meta_changed {
        projections.push(registry.layout_projection());
    }
    if !projections.is_empty() {
        registry.publish(projections);
    }
    Ok(())
}

fn apply_clear_plugin_resume(registry: &mut Registry, spec: ClearPluginResumeSpec) -> Reply<()> {
    if !corvid_protocol::valid_plugin_id(&spec.plugin_id) {
        return Err(ProtocolFault::new("InvalidArgument", "invalid plugin_id"));
    }
    let layout = registry.metadata.layout();
    if !layout.locations().any(|loc| loc.pane == spec.pane_id) {
        return Err(target_gone());
    }
    let live_terminal = registry
        .terminals
        .iter()
        .find_map(|(&tid, loc)| (loc.pane == spec.pane_id).then_some(tid));
    if let Some(tid) = live_terminal {
        registry
            .program_resumes
            .clear_plugin_owner(tid, Some(&spec.plugin_id));
    }
    let prev_summary = registry
        .metadata
        .display()
        .program_resumes
        .get(&spec.pane_id)
        .cloned();
    let meta_changed = registry
        .metadata
        .clear_plugin_resume(spec.pane_id, Some(&spec.plugin_id));
    let next_summary = registry.metadata.effective_resume_summary(spec.pane_id);
    let mut projections = Vec::new();
    if next_summary != prev_summary {
        registry
            .metadata
            .publish_program_resume(spec.pane_id, next_summary);
        if let Some(tid) = live_terminal
            && let Some(projection) = registry.terminal_projection_for(tid)
        {
            projections.push(projection);
        }
    }
    if meta_changed {
        projections.push(registry.layout_projection());
    }
    if !projections.is_empty() {
        registry.publish(projections);
    }
    Ok(())
}

fn apply_open_plugin_pane(registry: &mut Registry, spec: OpenPluginPaneSpec) -> Reply<Location> {
    if !corvid_protocol::valid_plugin_id(&spec.plugin_id)
        || !corvid_protocol::valid_view_kind(&spec.view_kind)
        || spec
            .title
            .as_deref()
            .is_some_and(|t| !corvid_protocol::valid_plugin_pane_title(t))
        || spec
            .state_json
            .as_deref()
            .is_some_and(|s| !corvid_protocol::valid_plugin_pane_state_json(s))
    {
        return Err(ProtocolFault::new(
            "InvalidArgument",
            "invalid plugin pane open fields",
        ));
    }

    let mut layout = registry.metadata.layout();
    let workspace = layout
        .workspaces
        .iter()
        .find(|ws| ws.id == spec.workspace_id)
        .ok_or_else(|| ProtocolFault::new("NotFound", "target workspace does not exist"))?;

    let pane_spec = corvid_core::layout::PluginPaneSpec {
        plugin_id: spec.plugin_id.clone(),
        view_kind: spec.view_kind.clone(),
        title: spec.title.clone(),
        state_json: spec.state_json.clone(),
        status_summary: None,
    };

    let map_layout_err = |_| {
        ProtocolFault::new(
            "InvalidArgument",
            "could not update workspace layout for plugin pane",
        )
    };

    match spec.target {
        corvid_protocol::wire::PaneOpenTarget::NewTab => {
            let tab_label = spec.title.clone().unwrap_or_else(|| spec.view_kind.clone());
            let loc = Arc::make_mut(&mut layout)
                .add_plugin_tab(spec.workspace_id, tab_label, None, pane_spec)
                .map_err(map_layout_err)?;
            registry.publish_layout(layout, Vec::new());
            Ok(loc)
        }
        corvid_protocol::wire::PaneOpenTarget::SplitHorizontal
        | corvid_protocol::wire::PaneOpenTarget::SplitVertical
        | corvid_protocol::wire::PaneOpenTarget::Unspecified => {
            let axis = if matches!(
                spec.target,
                corvid_protocol::wire::PaneOpenTarget::SplitVertical
            ) {
                corvid_core::layout::Axis::Vertical
            } else {
                corvid_core::layout::Axis::Horizontal
            };
            let anchor = spec
                .source_pane_id
                .and_then(|pane_id| find_pane_in_workspace(workspace, pane_id))
                .or_else(|| first_pane_in_workspace(workspace))
                .ok_or_else(|| ProtocolFault::new("NotFound", "workspace has no panes to split"))?;
            let loc = Arc::make_mut(&mut layout)
                .split_plugin_pane(anchor, axis, pane_spec)
                .map_err(map_layout_err)?;
            registry.publish_layout(layout, Vec::new());
            Ok(loc)
        }
        corvid_protocol::wire::PaneOpenTarget::ReuseOrSplit => {
            if let Some(source_id) = spec.source_pane_id
                && let Some(source_loc) = find_pane_in_workspace(workspace, source_id)
            {
                if let Some(tab) = workspace.tabs.iter().find(|t| t.id == source_loc.tab)
                    && let Some(existing_loc) = find_plugin_pane_in_tab(
                        spec.workspace_id,
                        tab,
                        &spec.plugin_id,
                        &spec.view_kind,
                    )
                {
                    if spec.title.is_some() || spec.state_json.is_some() {
                        Arc::make_mut(&mut layout)
                            .update_plugin_pane(
                                existing_loc,
                                spec.title.map(Some),
                                spec.state_json.map(Some),
                                None,
                            )
                            .map_err(map_layout_err)?;
                        registry.publish_layout(layout, Vec::new());
                    }
                    return Ok(existing_loc);
                }
                let loc = Arc::make_mut(&mut layout)
                    .split_plugin_pane(source_loc, spec.split_axis, pane_spec)
                    .map_err(map_layout_err)?;
                registry.publish_layout(layout, Vec::new());
                return Ok(loc);
            }

            if let Some(existing_loc) = workspace.tabs.iter().find_map(|tab| {
                find_plugin_pane_in_tab(spec.workspace_id, tab, &spec.plugin_id, &spec.view_kind)
            }) {
                if spec.title.is_some() || spec.state_json.is_some() {
                    Arc::make_mut(&mut layout)
                        .update_plugin_pane(
                            existing_loc,
                            spec.title.map(Some),
                            spec.state_json.map(Some),
                            None,
                        )
                        .map_err(map_layout_err)?;
                    registry.publish_layout(layout, Vec::new());
                }
                return Ok(existing_loc);
            }

            let anchor = first_pane_in_workspace(workspace)
                .ok_or_else(|| ProtocolFault::new("NotFound", "workspace has no panes to split"))?;
            let loc = Arc::make_mut(&mut layout)
                .split_plugin_pane(anchor, spec.split_axis, pane_spec)
                .map_err(map_layout_err)?;
            registry.publish_layout(layout, Vec::new());
            Ok(loc)
        }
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
mod observation_tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use corvid_core::layout::Layout;
    use corvid_protocol::wire::{ProgramPhase, ProgramStatus};
    use uuid::Uuid;

    use super::{
        MetadataUpdates, ProgramResumeTracker, Publication, Registry, RegistryObservation,
        projection,
    };

    #[test]
    fn batched_observation_updates_all_fields_in_one_sequence_bump() {
        let layout = Layout::empty_terminal();
        let location = layout.primary().expect("primary");
        let metadata = MetadataUpdates::in_memory(layout.clone());
        let mut registry = Registry {
            metadata: metadata.clone(),
            publication: Publication::seed(projection::layout(&layout)),
            titles: Arc::default(),
            terminals: HashMap::new(),
            terminal_observations: HashMap::new(),
            terminal_hosts: HashMap::new(),
            terminal_exits: HashMap::new(),
            clients: HashMap::new(),
            workspace_viewports: HashMap::new(),
            generation: 0,
            pane_claims: HashMap::new(),
            pending_exit_closes: HashMap::new(),
            closing: Vec::new(),
            slots: HashMap::new(),
            retired: Vec::new(),
            restores: HashMap::new(),
            program_resumes: ProgramResumeTracker::default(),
            snapshots: None,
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

    use super::{MetadataUpdates, ProgramResumeTracker, Publication, Registry, projection};

    #[test]
    fn registry_terminal_started_projects_host_version_and_outdated_flag() {
        let layout = Layout::empty_terminal();
        let initial = layout.primary().expect("initial pane");
        let metadata = MetadataUpdates::in_memory(layout.clone());
        let mut registry = Registry {
            metadata,
            publication: Publication::seed(projection::layout(&layout)),
            titles: Arc::default(),
            terminals: HashMap::new(),
            terminal_observations: HashMap::new(),
            terminal_hosts: HashMap::new(),
            terminal_exits: HashMap::new(),
            clients: HashMap::new(),
            workspace_viewports: HashMap::new(),
            generation: 0,
            pane_claims: HashMap::new(),
            pending_exit_closes: HashMap::new(),
            closing: Vec::new(),
            slots: HashMap::new(),
            retired: Vec::new(),
            restores: HashMap::new(),
            program_resumes: ProgramResumeTracker::default(),
            snapshots: None,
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
                    keymap: Keymap::default(),
                    viewport: super::TuiViewport {
                        outer: Viewport::new(80, 24).unwrap(),
                        status_bar: false,
                        cell_width_px: 0,
                        cell_height_px: 0,
                    },
                    launch: Some(crate::terminal::Launch {
                        #[cfg(unix)]
                        argv: ["/bin/sleep", "30"].map(std::ffi::OsString::from).to_vec(),
                        ..Default::default()
                    }),
                    take_over: false,
                    resume_token: None,
                    expected_terminal: None,
                    terminal_id: None,
                    issue_resume_token: true,
                    offer_recovery: false,
                    terminal_colors: None,
                    palette_shortcut_hint: None,
                    plugin_panes_enabled: false,
                },
                None,
            )
            .await
            .expect("attach");
        let old_id = active.route.terminal_id.expect("terminal attach");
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
        let restart_launch = crate::terminal::Launch {
            #[cfg(unix)]
            argv: ["/bin/sleep", "30"].map(std::ffi::OsString::from).to_vec(),
            ..Default::default()
        };
        let (new_id, new_route) = workspaces
            .restart_terminal_with_launch(client_id, location, restart_launch)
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
                    .is_some_and(|v| v.route == new_route.into() && v.location == location);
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

    #[cfg(unix)]
    async fn wait_for_preview_viewport(
        workspaces: &super::Workspaces,
        pane_id: Uuid,
        expected: corvid_core::Viewport,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if workspaces.preview_viewport(pane_id).await == Some(expected) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for pane {pane_id} preview viewport {expected:?}"
            );
            crate::runtime::executor::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    fn sleep_attach_target(
        location: corvid_core::layout::Location,
        viewport: corvid_core::Viewport,
    ) -> super::AttachTarget {
        super::AttachTarget {
            workspace: Some(location.workspace),
            tab: Some(location.tab),
            pane: Some(location.pane),
            new_workspace: None,
            workspace_directory: None,
            new_tab: None,
            fallback_directory: None,
            keymap: crate::terminal::Keymap::default(),
            viewport: super::TuiViewport {
                outer: viewport,
                status_bar: false,
                cell_width_px: 0,
                cell_height_px: 0,
            },
            launch: Some(crate::terminal::Launch {
                argv: ["/bin/sleep", "30"].map(std::ffi::OsString::from).to_vec(),
                if_empty: true,
                ..Default::default()
            }),
            take_over: false,
            resume_token: None,
            expected_terminal: None,
            terminal_id: None,
            issue_resume_token: false,
            offer_recovery: false,
            terminal_colors: None,
            palette_shortcut_hint: None,
            plugin_panes_enabled: false,
        }
    }

    #[cfg(unix)]
    #[compio::test]
    async fn attaching_with_new_viewport_pre_resizes_unleased_idle_tabs_only() {
        use super::Workspaces;
        use corvid_core::Viewport;

        let mut layout = Layout::empty_terminal();
        let tab1 = layout.primary().unwrap();
        let tab2 = layout.add_tab(tab1.workspace, "tab-2".into()).unwrap();
        let tab3 = layout.add_tab(tab1.workspace, "tab-3".into()).unwrap();
        let workspaces = Workspaces::new(MetadataUpdates::in_memory(layout));
        let landscape = Viewport::new(120, 30).unwrap();
        let leased_size = Viewport::new(100, 28).unwrap();
        let portrait = Viewport::new(80, 60).unwrap();

        let client1 = Uuid::new_v4();
        let active1 = workspaces
            .attach(client1, sleep_attach_target(tab1, landscape), None)
            .await
            .expect("attach tab1 landscape");
        let client2 = Uuid::new_v4();
        let active2 = workspaces
            .attach(client2, sleep_attach_target(tab2, landscape), None)
            .await
            .expect("attach tab2 landscape");
        let client3 = Uuid::new_v4();
        let active3 = workspaces
            .attach(client3, sleep_attach_target(tab3, leased_size), None)
            .await
            .expect("attach tab3 leased");

        // Detach client1 and client2 so tab1 and tab2 are idle; tab3 stays leased by client3.
        drop(active1);
        workspaces.release(client1).await;
        drop(active2);
        workspaces.release(client2).await;

        let client1_portrait = Uuid::new_v4();
        let active1_portrait = workspaces
            .attach(client1_portrait, sleep_attach_target(tab1, portrait), None)
            .await
            .expect("attach tab1 portrait");

        wait_for_preview_viewport(&workspaces, tab2.pane, portrait).await;
        wait_for_preview_viewport(&workspaces, tab3.pane, leased_size).await;

        drop(active1_portrait);
        workspaces.release(client1_portrait).await;
        drop(active3);
        workspaces.release(client3).await;
        workspaces.shutdown().await.unwrap();
    }

    #[cfg(unix)]
    #[compio::test]
    async fn resizing_active_view_pre_resizes_unleased_idle_tabs() {
        use super::Workspaces;
        use crate::terminal::Action;
        use corvid_core::Viewport;

        let mut layout = Layout::empty_terminal();
        let tab1 = layout.primary().unwrap();
        let tab2 = layout.add_tab(tab1.workspace, "tab-2".into()).unwrap();
        let workspaces = Workspaces::new(MetadataUpdates::in_memory(layout));
        let landscape = Viewport::new(120, 30).unwrap();
        let portrait = Viewport::new(80, 60).unwrap();

        let client1 = Uuid::new_v4();
        let mut active1 = workspaces
            .attach(client1, sleep_attach_target(tab1, landscape), None)
            .await
            .expect("attach tab1");
        let client2 = Uuid::new_v4();
        let active2 = workspaces
            .attach(client2, sleep_attach_target(tab2, landscape), None)
            .await
            .expect("attach tab2");
        drop(active2);
        workspaces.release(client2).await;

        let (term1, route1) = active1.terminal_handle().expect("terminal handle");
        term1
            .action(
                client1,
                None,
                Action::Resize {
                    connection_generation: route1.connection_generation,
                    viewport: portrait,
                    cell_width_px: 0,
                    cell_height_px: 0,
                },
            )
            .await
            .expect("resize active tab");
        active1.viewport.outer = portrait;
        workspaces.record_view(&active1).await;

        wait_for_preview_viewport(&workspaces, tab2.pane, portrait).await;

        drop(active1);
        workspaces.release(client1).await;
        workspaces.shutdown().await.unwrap();
    }
}
