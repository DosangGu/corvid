use std::path::PathBuf;
use std::sync::Arc;

use corvid_core::agent::Provider;
use corvid_core::layout::{Axis, Layout, Location};
use corvid_protocol::ProtocolFault;
use uuid::Uuid;

use super::{AttachTarget, Registry, Reply, View, invalid_layout, target_gone};
use crate::runtime::executor::blocking;
use crate::terminal::{Launch, TabCommand};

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
    Tab(TabCommand),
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
}

pub(super) fn resolve_switch(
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
        Destination::Tab(TabCommand::Create) => resolve_switch(
            registry,
            layout,
            old,
            Destination::CreateTab(String::new(), None),
            checked,
        ),
        Destination::Tab(TabCommand::LaunchAgent(provider, axis)) => {
            let destination = match axis {
                Some(axis) => Destination::Split(axis, Some(provider)),
                None => Destination::CreateTab(String::new(), Some(provider)),
            };
            resolve_switch(registry, layout, old, destination, checked)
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
            resolve_switch(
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
            )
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
                    if tab_label.is_empty() {
                        layout.add_tab(old.location.workspace, label)
                    } else {
                        layout.add_tab_with_manual_name(
                            old.location.workspace,
                            tab_label.clone(),
                            Some(tab_label),
                        )
                    }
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
                    if label.is_empty() {
                        let tab_count = layout
                            .workspaces
                            .iter()
                            .find(|item| item.id == old.location.workspace)
                            .map_or(0, |workspace| workspace.tabs.len());
                        let fallback = provider
                            .map(|provider| provider.label().to_owned())
                            .unwrap_or_else(|| format!("Shell {}", tab_count + 1));
                        layout.add_tab(old.location.workspace, fallback)
                    } else {
                        layout.add_tab_with_manual_name(
                            old.location.workspace,
                            label.clone(),
                            Some(label),
                        )
                    }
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

pub(super) fn resolve(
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
        if label.is_empty() {
            return Arc::make_mut(layout)
                .add_tab(location.workspace, "Shell".to_owned())
                .map_err(|_| invalid_layout());
        }
        return Arc::make_mut(layout)
            .add_tab_with_manual_name(location.workspace, label.clone(), Some(label.clone()))
            .map_err(|_| invalid_layout());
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

pub(super) fn saved_directory(layout: &Layout, location: Location) -> Option<PathBuf> {
    layout
        .last_cwd(location)
        .and_then(|cwd| crate::runtime::platform::decode_os_string(&cwd.path))
        .map(PathBuf::from)
}

pub(super) type Reservation<T> = Result<T, ReservationError>;

pub(super) enum ReservationError {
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
pub(super) enum CwdFallback {
    Provided(PathBuf),
    Inherited(PathBuf),
}

#[derive(PartialEq, Eq)]
pub(super) enum CwdPaths {
    Explicit(PathBuf),
    Defaults {
        preferred: Option<PathBuf>,
        workspace: Option<Vec<u8>>,
        fallback: Option<CwdFallback>,
    },
}

pub(super) struct CheckedCwd {
    paths: CwdPaths,
    result: Reply<Option<PathBuf>>,
}

impl CwdPaths {
    pub(super) fn for_launch(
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

    pub(super) fn resolved(self, checked: Option<&CheckedCwd>) -> Reservation<Option<PathBuf>> {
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

    pub(super) async fn validate(self) -> Reply<CheckedCwd> {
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
                    let path = crate::runtime::platform::decode_os_string(path)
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
                    crate::workspaces::directories::validate(path)?;
                }
                Ok(directory)
            }
        }
    }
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

    use super::{Destination, LaunchTarget, Registry, View, resolve_switch};
    use crate::agents::Agents;
    use crate::sync::metadata::MetadataUpdates;
    use crate::sync::projection;
    use crate::sync::publication::Publication;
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
            program_resumes: crate::agents::program_resume::ProgramResumeTracker::default(),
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

    #[test]
    fn launched_agent_id_tab_with_empty_label_follows_automatic_terminal_title() {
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
            program_resumes: crate::agents::program_resume::ProgramResumeTracker::default(),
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

        let Ok(Some((location, _))) = resolve_switch(
            &registry,
            &mut layout,
            &old,
            Destination::LaunchAgentId {
                target: LaunchTarget::CreateTab(String::new()),
                provider: Provider::Claude,
                program: "claude".into(),
                label: "Claude Code".into(),
            },
            None,
        ) else {
            panic!("expected resolved launch for new agent_provider_id tab");
        };

        let tab = layout.workspaces[0]
            .tabs
            .iter()
            .find(|tab| tab.id == location.tab)
            .expect("created agent tab");
        assert_eq!(tab.manual_name, None);

        let titles = HashMap::from([(location.pane, "✳ Dynamic OSC Title".to_owned())]);
        let displayed = layout.display(&titles);
        assert_eq!(displayed.workspaces[0].tabs[1].label, "✳ Dynamic OSC Title");
    }

    #[test]
    fn launched_agent_id_tab_with_explicit_label_pins_manual_name() {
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
            program_resumes: crate::agents::program_resume::ProgramResumeTracker::default(),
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

        let Ok(Some((location, _))) = resolve_switch(
            &registry,
            &mut layout,
            &old,
            Destination::LaunchAgentId {
                target: LaunchTarget::CreateTab("Pinned".into()),
                provider: Provider::Claude,
                program: "claude".into(),
                label: "Claude Code".into(),
            },
            None,
        ) else {
            panic!("expected resolved launch for pinned tab");
        };

        let tab = layout.workspaces[0]
            .tabs
            .iter()
            .find(|tab| tab.id == location.tab)
            .expect("created agent tab");
        assert_eq!(tab.manual_name.as_deref(), Some("Pinned"));

        let titles = HashMap::from([(location.pane, "Ignored OSC Title".to_owned())]);
        let displayed = layout.display(&titles);
        assert_eq!(displayed.workspaces[0].tabs[1].label, "Pinned");
    }
}
