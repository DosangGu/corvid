//! Persistent `Workspace -> Tab -> N-way Split -> Pane` layout tree and bounds.
//!
//! Structural validation enforces tree size limits (`MAX_WORKSPACES`,
//! `MAX_TABS`, `MAX_NODES`, `MAX_DEPTH`, `MAX_LABEL`, `MAX_PATH`) and
//! `PaneContent::Plugin` invariants: plugin panes reject `last_cwd`, enforce
//! bounded identifier/title/`state_json`/`status_summary` fields, and resolve
//! display titles in order: explicit pane override, `spec.title`,
//! `spec.view_kind`, then `Pane N`.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

const MAX_WORKSPACES: usize = 32;
const MAX_TABS: usize = 128;
const MAX_NODES: usize = 1024;
const MAX_DEPTH: usize = 32;
const MAX_LABEL: usize = 1024;
const MAX_PATH: usize = 4096;
/// Maximum UTF-8 byte length for a plugin pane `plugin_id` or `view_kind`.
pub const MAX_PLUGIN_PANE_ID_BYTES: usize = 64;
/// Maximum UTF-8 byte length for a sanitized plugin pane title.
pub const MAX_PLUGIN_PANE_TITLE_BYTES: usize = 128;
/// Maximum UTF-8 byte length for non-secret persisted plugin pane `state_json`.
pub const MAX_PLUGIN_PANE_STATE_BYTES: usize = 4096;
/// Maximum UTF-8 byte length for a plugin pane TUI fallback `status_summary`.
pub const MAX_PLUGIN_PANE_STATUS_SUMMARY_BYTES: usize = 256;

/// Kind of content occupying a leaf pane inside a tab split tree.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PaneContent {
    #[default]
    Terminal,
    Plugin(PluginPaneSpec),
}

impl PaneContent {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Terminal)
    }

    pub fn plugin(&self) -> Option<&PluginPaneSpec> {
        match self {
            Self::Terminal => None,
            Self::Plugin(spec) => Some(spec),
        }
    }
}

/// Persisted binding metadata for an out-of-process `ui.pane` plugin pane.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginPaneSpec {
    pub plugin_id: String,
    pub view_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_json: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_summary: Option<String>,
}

/// Root container for all persisted workspaces owned by one daemon.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Layout {
    pub workspaces: Vec<Workspace>,
}

/// Named workspace owning an optional default directory and ordered tabs.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Workspace {
    pub id: Uuid,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<Vec<u8>>,
    pub tabs: Vec<Tab>,
}

/// Tab holding an optional manual/auto title and its root split-tree node.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Tab {
    pub id: Uuid,
    pub label: String,
    #[serde(default)]
    pub manual_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_name_owner: Option<Uuid>,
    pub root: Node,
}

/// Relative drop position when rearranging or splitting panes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanePlacement {
    Swap,
    Left,
    Right,
    Top,
    Bottom,
}

/// Relative position when inserting or reordering tabs.
#[derive(Clone, Copy, Debug)]
pub enum TabPlacement {
    Left,
    Right,
    Before(Uuid),
    After(Uuid),
}

impl TabPlacement {
    pub fn anchor(self) -> Option<Uuid> {
        match self {
            Self::Before(tab) | Self::After(tab) => Some(tab),
            Self::Left | Self::Right => None,
        }
    }
}

impl Workspace {
    pub fn reorder_tab(
        &mut self,
        tab: Uuid,
        placement: TabPlacement,
    ) -> Result<bool, InvalidLayout> {
        let index = self.tab_index(tab)?;
        let destination = match placement {
            TabPlacement::Left => index.saturating_sub(1),
            TabPlacement::Right => (index + 1).min(self.tabs.len() - 1),
            TabPlacement::Before(anchor) | TabPlacement::After(anchor) => {
                let anchor = self.tab_index(anchor)?;
                if anchor == index {
                    return Ok(false);
                }
                let after = matches!(placement, TabPlacement::After(_));
                anchor + usize::from(after) - usize::from(index < anchor)
            }
        };
        if destination == index {
            return Ok(false);
        }
        let tab = self.tabs.remove(index);
        self.tabs.insert(destination, tab);
        Ok(true)
    }

    fn tab_index(&self, tab: Uuid) -> Result<usize, InvalidLayout> {
        self.tabs
            .iter()
            .position(|item| item.id == tab)
            .ok_or(InvalidLayout)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Node {
    Pane {
        id: Uuid,
        last_cwd: Option<CwdObservation>,
        #[serde(default, skip_serializing_if = "PaneContent::is_terminal")]
        content: PaneContent,
    },
    Split {
        axis: Axis,
        children: Vec<Node>,
    },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Axis {
    Horizontal,
    Vertical,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CwdObservation {
    pub path: Vec<u8>,
    pub observed_unix_ms: u64,
    pub source: CwdSource,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CwdSource {
    LaunchDirectory,
    ProcessDirectory,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Location {
    pub workspace: Uuid,
    pub tab: Uuid,
    pub pane: Uuid,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CloseTarget {
    Workspace(Uuid),
    Tab { workspace: Uuid, tab: Uuid },
    Pane(Location),
}

impl CloseTarget {
    pub fn workspace(self) -> Uuid {
        match self {
            Self::Workspace(workspace) | Self::Tab { workspace, .. } => workspace,
            Self::Pane(location) => location.workspace,
        }
    }

    pub fn contains(self, location: Location) -> bool {
        match self {
            Self::Workspace(workspace) => workspace == location.workspace,
            Self::Tab { workspace, tab } => workspace == location.workspace && tab == location.tab,
            Self::Pane(pane) => pane == location,
        }
    }
}

#[derive(Clone, Copy, Debug, Error)]
#[error("layout has invalid IDs, labels, paths, or tree bounds")]
pub struct InvalidLayout;

impl Layout {
    pub fn locations(&self) -> impl Iterator<Item = Location> + '_ {
        self.workspaces.iter().flat_map(|workspace| {
            workspace
                .tabs
                .iter()
                .flat_map(|tab| self.panes(workspace.id, tab.id))
        })
    }

    pub fn rename_tab(
        &mut self,
        location: Location,
        name: Option<String>,
    ) -> Result<(), InvalidLayout> {
        if let Some(name) = &name {
            validate_label(name)?;
        }
        let tab = self
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == location.workspace)
            .and_then(|workspace| workspace.tabs.iter_mut().find(|tab| tab.id == location.tab))
            .ok_or(InvalidLayout)?;
        tab.manual_name = name;
        Ok(())
    }

    pub fn set_tab_auto_name(
        &mut self,
        location: Location,
        name: Option<String>,
    ) -> Result<bool, InvalidLayout> {
        if let Some(name) = &name {
            validate_label(name)?;
        }
        let tab = self
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == location.workspace)
            .and_then(|workspace| workspace.tabs.iter_mut().find(|tab| tab.id == location.tab))
            .ok_or(InvalidLayout)?;
        if !tab.root.contains(location.pane) {
            return Err(InvalidLayout);
        }
        let owner = name.as_ref().map(|_| location.pane);
        if tab.auto_name == name && tab.auto_name_owner == owner {
            return Ok(false);
        }
        tab.auto_name = name;
        tab.auto_name_owner = owner;
        Ok(true)
    }

    pub fn flip_split_axis(&mut self, location: Location) -> Result<bool, InvalidLayout> {
        let tab = self
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == location.workspace)
            .and_then(|workspace| workspace.tabs.iter_mut().find(|tab| tab.id == location.tab))
            .ok_or(InvalidLayout)?;
        if !tab.root.contains(location.pane) {
            return Err(InvalidLayout);
        }
        Ok(tab.root.flip_parent_axis(location.pane))
    }

    pub fn swap_panes(
        &mut self,
        workspace: Uuid,
        tab: Uuid,
        pane_a: Uuid,
        pane_b: Uuid,
    ) -> Result<bool, InvalidLayout> {
        let tab = self
            .workspaces
            .iter_mut()
            .find(|item| item.id == workspace)
            .and_then(|workspace| workspace.tabs.iter_mut().find(|item| item.id == tab))
            .ok_or(InvalidLayout)?;
        if !tab.root.contains(pane_a) || !tab.root.contains(pane_b) {
            return Err(InvalidLayout);
        }
        if pane_a == pane_b {
            return Ok(false);
        }
        let Some(node_a) = tab.root.clone_pane(pane_a) else {
            return Err(InvalidLayout);
        };
        let Some(node_b) = tab.root.clone_pane(pane_b) else {
            return Err(InvalidLayout);
        };
        let mut candidate = tab.root.clone();
        let placeholder = Node::Pane {
            id: Uuid::nil(),
            last_cwd: None,
            content: PaneContent::Terminal,
        };
        *candidate.pane_mut(pane_a, 1).ok_or(InvalidLayout)? = placeholder;
        *candidate.pane_mut(pane_b, 1).ok_or(InvalidLayout)? = node_a;
        *candidate.pane_mut(Uuid::nil(), 1).ok_or(InvalidLayout)? = node_b;
        Limits::default().node(&candidate, 1)?;
        tab.root = candidate;
        Ok(true)
    }

    pub fn rearrange_pane(
        &mut self,
        workspace: Uuid,
        tab: Uuid,
        source_pane: Uuid,
        target_pane: Uuid,
        placement: PanePlacement,
    ) -> Result<bool, InvalidLayout> {
        if source_pane == target_pane {
            return Ok(false);
        }
        if placement == PanePlacement::Swap {
            return self.swap_panes(workspace, tab, source_pane, target_pane);
        }
        let tab = self
            .workspaces
            .iter_mut()
            .find(|item| item.id == workspace)
            .and_then(|workspace| workspace.tabs.iter_mut().find(|item| item.id == tab))
            .ok_or(InvalidLayout)?;
        if !tab.root.contains(source_pane) || !tab.root.contains(target_pane) {
            return Err(InvalidLayout);
        }
        let Some(source_node) = tab.root.clone_pane(source_pane) else {
            return Err(InvalidLayout);
        };
        let mut candidate = tab.root.clone();
        if !candidate.remove_child_pane(source_pane) {
            return Err(InvalidLayout);
        }
        let (axis, before) = match placement {
            PanePlacement::Left => (Axis::Horizontal, true),
            PanePlacement::Right => (Axis::Horizontal, false),
            PanePlacement::Top => (Axis::Vertical, true),
            PanePlacement::Bottom => (Axis::Vertical, false),
            PanePlacement::Swap => unreachable!("handled above"),
        };
        let target = candidate.pane_mut(target_pane, 1).ok_or(InvalidLayout)?;
        let original = target.clone();
        let children = if before {
            vec![source_node, original]
        } else {
            vec![original, source_node]
        };
        *target = Node::Split { axis, children };
        Limits::default().node(&candidate, 1)?;
        tab.root = candidate;
        Ok(true)
    }

    pub fn display(&self, titles: &HashMap<Uuid, String>) -> Self {
        let mut result = self.clone();
        for workspace in &mut result.workspaces {
            for (index, tab) in workspace.tabs.iter_mut().enumerate() {
                tab.label = tab.display_name(index, titles);
            }
        }
        result
    }

    pub fn pane_title(&self, location: Location, titles: &HashMap<Uuid, String>) -> Option<String> {
        let tab = self
            .workspaces
            .iter()
            .find(|workspace| workspace.id == location.workspace)?
            .tabs
            .iter()
            .find(|tab| tab.id == location.tab)?;
        let mut index = 0;
        let mut title = None;
        tab.root.visit_pane_nodes(&mut |id, content| {
            if id == location.pane {
                title = Some(pane_name_with_content(id, index, content, titles));
            }
            index += 1;
        });
        title
    }

    pub fn pane_content(&self, location: Location) -> Option<&PaneContent> {
        let tab = self
            .workspaces
            .iter()
            .find(|workspace| workspace.id == location.workspace)?
            .tabs
            .iter()
            .find(|tab| tab.id == location.tab)?;
        tab.root.content(location.pane)
    }

    pub fn plugin_pane(&self, location: Location) -> Option<&PluginPaneSpec> {
        self.pane_content(location)?.plugin()
    }

    pub fn is_plugin_pane(&self, location: Location) -> bool {
        matches!(self.pane_content(location), Some(PaneContent::Plugin(_)))
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn empty_terminal() -> Self {
        Self {
            workspaces: vec![Workspace {
                id: Uuid::new_v4(),
                label: "Main".to_owned(),
                directory: None,
                tabs: vec![Tab {
                    id: Uuid::new_v4(),
                    label: "Shell".to_owned(),
                    manual_name: None,
                    auto_name: None,
                    auto_name_owner: None,
                    root: Node::Pane {
                        id: Uuid::new_v4(),
                        last_cwd: None,
                        content: PaneContent::Terminal,
                    },
                }],
            }],
        }
    }

    pub fn validate(&self) -> Result<(), InvalidLayout> {
        if self.workspaces.is_empty() || self.workspaces.len() > MAX_WORKSPACES {
            return Err(InvalidLayout);
        }
        let mut limits = Limits::default();
        for workspace in &self.workspaces {
            limits.id(workspace.id)?;
            validate_label(&workspace.label)?;
            if let Some(directory) = &workspace.directory {
                validate_path(directory)?;
            }
            limits.tabs += workspace.tabs.len();
            if workspace.tabs.is_empty() || limits.tabs > MAX_TABS {
                return Err(InvalidLayout);
            }
            for tab in &workspace.tabs {
                limits.id(tab.id)?;
                validate_label(&tab.label)?;
                if let Some(name) = &tab.manual_name {
                    validate_label(name)?;
                }
                if let Some(name) = &tab.auto_name {
                    validate_label(name)?;
                }
                if let Some(owner) = tab.auto_name_owner
                    && owner.is_nil()
                {
                    return Err(InvalidLayout);
                }
                limits.node(&tab.root, 1)?;
            }
        }
        Ok(())
    }

    pub fn primary(&self) -> Option<Location> {
        let workspace = self.workspaces.first()?;
        let tab = workspace.tabs.first()?;
        let pane = tab.root.first_pane()?;
        Some(Location {
            workspace: workspace.id,
            tab: tab.id,
            pane,
        })
    }

    pub fn locate(&self, workspace: Option<Uuid>, tab: Option<Uuid>) -> Option<Location> {
        let workspace = match workspace {
            Some(id) => self
                .workspaces
                .iter()
                .find(|workspace| workspace.id == id)?,
            None => self.workspaces.first()?,
        };
        let tab = match tab {
            Some(id) => workspace.tabs.iter().find(|tab| tab.id == id)?,
            None => workspace.tabs.first()?,
        };
        Some(Location {
            workspace: workspace.id,
            tab: tab.id,
            pane: tab.root.first_pane()?,
        })
    }

    pub fn add_workspace(
        &mut self,
        label: String,
        tab_label: String,
    ) -> Result<Location, InvalidLayout> {
        self.add_workspace_in(label, tab_label, None)
    }

    pub fn add_workspace_in(
        &mut self,
        label: String,
        tab_label: String,
        directory: Option<Vec<u8>>,
    ) -> Result<Location, InvalidLayout> {
        validate_label(&label)?;
        if let Some(directory) = &directory {
            validate_path(directory)?;
        }
        if self.workspaces.len() >= MAX_WORKSPACES {
            return Err(InvalidLayout);
        }
        let workspace = Uuid::new_v4();
        let (tab, pane) = self.make_tab(tab_label, None)?;
        let location = Location {
            workspace,
            tab: tab.id,
            pane,
        };
        self.workspaces.push(Workspace {
            id: workspace,
            label,
            directory,
            tabs: vec![tab],
        });
        Ok(location)
    }

    pub fn workspace_directory(&self, id: Uuid) -> Option<&[u8]> {
        self.workspaces
            .iter()
            .find(|workspace| workspace.id == id)?
            .directory
            .as_deref()
    }

    pub fn contains(&self, location: Location) -> bool {
        self.workspaces
            .iter()
            .find(|workspace| workspace.id == location.workspace)
            .and_then(|workspace| workspace.tabs.iter().find(|tab| tab.id == location.tab))
            .is_some_and(|tab| tab.root.contains(location.pane))
    }

    pub fn close(&mut self, target: CloseTarget) -> Result<Vec<Location>, InvalidLayout> {
        let workspace = self
            .workspaces
            .iter()
            .position(|item| item.id == target.workspace())
            .ok_or(InvalidLayout)?;
        let removed: Vec<_> = self.workspaces[workspace]
            .tabs
            .iter()
            .flat_map(|tab| self.panes(target.workspace(), tab.id))
            .filter(|location| target.contains(*location))
            .collect();
        let first = removed.first().ok_or(InvalidLayout)?;

        if !matches!(target, CloseTarget::Workspace(_)) {
            let tabs = &mut self.workspaces[workspace].tabs;
            let index = tabs
                .iter()
                .position(|tab| tab.id == first.tab)
                .ok_or(InvalidLayout)?;
            if let CloseTarget::Pane(location) = target
                && tabs[index].root.remove_child_pane(location.pane)
            {
                if tabs[index].auto_name_owner == Some(location.pane) {
                    tabs[index].auto_name = None;
                    tabs[index].auto_name_owner = None;
                }
                return Ok(removed);
            }
            tabs.remove(index);
            if !tabs.is_empty() {
                return Ok(removed);
            }
        }

        self.workspaces.remove(workspace);
        if self.workspaces.is_empty() {
            *self = Self::empty_terminal();
        }
        Ok(removed)
    }

    pub fn panes(&self, workspace: Uuid, tab: Uuid) -> Vec<Location> {
        let mut panes = Vec::new();
        if let Some(tab) = self
            .workspaces
            .iter()
            .find(|item| item.id == workspace)
            .and_then(|workspace| workspace.tabs.iter().find(|item| item.id == tab))
        {
            tab.root.visit_panes(&mut |pane| {
                panes.push(Location {
                    workspace,
                    tab: tab.id,
                    pane,
                })
            });
        }
        panes
    }

    pub fn split_pane(
        &mut self,
        location: Location,
        axis: Axis,
    ) -> Result<Location, InvalidLayout> {
        self.split_pane_with_content(location, axis, PaneContent::Terminal, false)
    }

    pub fn split_pane_before(
        &mut self,
        location: Location,
        axis: Axis,
    ) -> Result<Location, InvalidLayout> {
        self.split_pane_with_content(location, axis, PaneContent::Terminal, true)
    }

    pub fn split_plugin_pane(
        &mut self,
        location: Location,
        axis: Axis,
        spec: PluginPaneSpec,
    ) -> Result<Location, InvalidLayout> {
        validate_plugin_pane_spec(&spec)?;
        self.split_pane_with_content(location, axis, PaneContent::Plugin(spec), false)
    }

    fn split_pane_with_content(
        &mut self,
        location: Location,
        axis: Axis,
        content: PaneContent,
        before: bool,
    ) -> Result<Location, InvalidLayout> {
        let nodes: usize = self
            .workspaces
            .iter()
            .flat_map(|workspace| &workspace.tabs)
            .map(|tab| tab.root.node_count())
            .sum();
        if nodes + 2 > MAX_NODES {
            return Err(InvalidLayout);
        }
        let tab = self
            .workspaces
            .iter_mut()
            .find(|workspace| workspace.id == location.workspace)
            .and_then(|workspace| workspace.tabs.iter_mut().find(|tab| tab.id == location.tab))
            .ok_or(InvalidLayout)?;
        let target = tab.root.pane_mut(location.pane, 1).ok_or(InvalidLayout)?;
        let pane = Uuid::new_v4();
        let original = target.clone();
        let added = Node::Pane {
            id: pane,
            last_cwd: None,
            content,
        };
        let children = if before {
            vec![added, original]
        } else {
            vec![original, added]
        };
        *target = Node::Split { axis, children };
        Ok(Location { pane, ..location })
    }

    pub fn add_tab(&mut self, workspace: Uuid, label: String) -> Result<Location, InvalidLayout> {
        self.add_tab_with_manual_name(workspace, label, None)
    }

    pub fn add_tab_with_manual_name(
        &mut self,
        workspace: Uuid,
        label: String,
        manual_name: Option<String>,
    ) -> Result<Location, InvalidLayout> {
        self.add_tab_with_content(workspace, label, manual_name, PaneContent::Terminal)
    }

    pub fn add_plugin_tab(
        &mut self,
        workspace: Uuid,
        label: String,
        manual_name: Option<String>,
        spec: PluginPaneSpec,
    ) -> Result<Location, InvalidLayout> {
        validate_plugin_pane_spec(&spec)?;
        self.add_tab_with_content(workspace, label, manual_name, PaneContent::Plugin(spec))
    }

    fn add_tab_with_content(
        &mut self,
        workspace: Uuid,
        label: String,
        manual_name: Option<String>,
        content: PaneContent,
    ) -> Result<Location, InvalidLayout> {
        let (tab, pane) = self.make_tab_with_content(label, manual_name, content)?;
        let location = Location {
            workspace,
            tab: tab.id,
            pane,
        };
        self.workspaces
            .iter_mut()
            .find(|item| item.id == workspace)
            .ok_or(InvalidLayout)?
            .tabs
            .push(tab);
        Ok(location)
    }

    pub fn update_plugin_pane(
        &mut self,
        location: Location,
        title: Option<Option<String>>,
        state_json: Option<Option<String>>,
        status_summary: Option<Option<String>>,
    ) -> Result<(), InvalidLayout> {
        let workspace = self
            .workspaces
            .iter_mut()
            .find(|item| item.id == location.workspace)
            .ok_or(InvalidLayout)?;
        let tab = workspace
            .tabs
            .iter_mut()
            .find(|item| item.id == location.tab)
            .ok_or(InvalidLayout)?;
        let content = tab.root.content_mut(location.pane).ok_or(InvalidLayout)?;
        let PaneContent::Plugin(spec) = content else {
            return Err(InvalidLayout);
        };
        let mut updated = spec.clone();
        if let Some(new_title) = title {
            updated.title = new_title;
        }
        if let Some(new_state) = state_json {
            updated.state_json = new_state;
        }
        if let Some(new_summary) = status_summary {
            updated.status_summary = new_summary;
        }
        validate_plugin_pane_spec(&updated)?;
        *spec = updated;
        Ok(())
    }

    pub fn move_pane_tab(
        &mut self,
        source: Location,
        destination: Uuid,
    ) -> Result<Location, InvalidLayout> {
        let from = self
            .workspaces
            .iter()
            .position(|workspace| workspace.id == source.workspace && workspace.tabs.len() > 1)
            .ok_or(InvalidLayout)?;
        let to = self
            .workspaces
            .iter()
            .position(|workspace| workspace.id == destination && workspace.id != source.workspace)
            .ok_or(InvalidLayout)?;
        let index = self.workspaces[from]
            .tabs
            .iter()
            .position(|tab| {
                tab.id == source.tab
                    && matches!(tab.root, Node::Pane { id, .. } if id == source.pane)
            })
            .ok_or(InvalidLayout)?;

        let tab = self.workspaces[from].tabs.remove(index);
        self.workspaces[to].tabs.push(tab);
        Ok(Location {
            workspace: destination,
            ..source
        })
    }

    fn make_tab(
        &self,
        label: String,
        manual_name: Option<String>,
    ) -> Result<(Tab, Uuid), InvalidLayout> {
        self.make_tab_with_content(label, manual_name, PaneContent::Terminal)
    }

    fn make_tab_with_content(
        &self,
        label: String,
        manual_name: Option<String>,
        content: PaneContent,
    ) -> Result<(Tab, Uuid), InvalidLayout> {
        validate_label(&label)?;
        if let Some(name) = &manual_name {
            validate_label(name)?;
        }
        let tabs = self.workspaces.iter().flat_map(|workspace| &workspace.tabs);
        if tabs.clone().count() >= MAX_TABS
            || tabs.map(|tab| tab.root.node_count()).sum::<usize>() >= MAX_NODES
        {
            return Err(InvalidLayout);
        }
        let pane = Uuid::new_v4();
        Ok((
            Tab {
                id: Uuid::new_v4(),
                manual_name,
                auto_name: None,
                auto_name_owner: None,
                label,
                root: Node::Pane {
                    id: pane,
                    last_cwd: None,
                    content,
                },
            },
            pane,
        ))
    }

    pub fn last_cwd(&self, location: Location) -> Option<&CwdObservation> {
        let workspace = self
            .workspaces
            .iter()
            .find(|item| item.id == location.workspace)?;
        let tab = workspace.tabs.iter().find(|item| item.id == location.tab)?;
        tab.root.cwd(location.pane)
    }

    pub fn record_cwd(
        &mut self,
        location: Location,
        cwd: CwdObservation,
    ) -> Result<(), InvalidLayout> {
        validate_path(&cwd.path)?;
        let workspace = self
            .workspaces
            .iter_mut()
            .find(|item| item.id == location.workspace)
            .ok_or(InvalidLayout)?;
        let tab = workspace
            .tabs
            .iter_mut()
            .find(|item| item.id == location.tab)
            .ok_or(InvalidLayout)?;
        *tab.root.cwd_mut(location.pane).ok_or(InvalidLayout)? = Some(cwd);
        Ok(())
    }
}

impl Tab {
    pub fn display_name(&self, index: usize, titles: &HashMap<Uuid, String>) -> String {
        if let Some(name) = &self.manual_name {
            return name.clone();
        }
        if let Some(name) = &self.auto_name {
            return name.clone();
        }
        if let Node::Pane { id, content, .. } = &self.root {
            return pane_name_with_content(*id, 0, content, titles);
        }
        format!("Tab {}", index + 1)
    }
}

pub fn pane_name(id: Uuid, index: usize, titles: &HashMap<Uuid, String>) -> String {
    titles
        .get(&id)
        .filter(|title| !title.is_empty())
        .cloned()
        .unwrap_or_else(|| format!("Pane {}", index + 1))
}

pub fn pane_name_with_content(
    id: Uuid,
    index: usize,
    content: &PaneContent,
    titles: &HashMap<Uuid, String>,
) -> String {
    if let Some(title) = titles.get(&id).filter(|title| !title.is_empty()) {
        return title.clone();
    }
    if let PaneContent::Plugin(spec) = content {
        if let Some(title) = spec.title.as_deref().filter(|title| !title.is_empty()) {
            return title.to_owned();
        }
        if !spec.view_kind.is_empty() {
            return spec.view_kind.clone();
        }
    }
    format!("Pane {}", index + 1)
}

pub fn is_bidi_format_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

pub fn is_unsafe_display_char(ch: char) -> bool {
    ch.is_control() || is_bidi_format_char(ch)
}

pub fn sanitize_for_terminal_display(text: &str, max_bytes: Option<usize>) -> String {
    let mut result = String::new();
    for ch in text.chars().filter(|ch| !is_unsafe_display_char(*ch)) {
        if let Some(limit) = max_bytes
            && result.len() + ch.len_utf8() > limit
        {
            break;
        }
        result.push(ch);
    }
    result
}

pub fn clean_title(text: &str) -> String {
    sanitize_for_terminal_display(text, Some(MAX_LABEL))
}

impl Node {
    fn clone_pane(&self, pane: Uuid) -> Option<Self> {
        match self {
            Self::Pane { id, .. } if *id == pane => Some(self.clone()),
            Self::Pane { .. } => None,
            Self::Split { children, .. } => {
                children.iter().find_map(|child| child.clone_pane(pane))
            }
        }
    }

    fn flip_parent_axis(&mut self, pane: Uuid) -> bool {
        let Self::Split { axis, children } = self else {
            return false;
        };
        if children
            .iter()
            .any(|child| matches!(child, Self::Pane { id, .. } if *id == pane))
        {
            *axis = match *axis {
                Axis::Horizontal => Axis::Vertical,
                Axis::Vertical => Axis::Horizontal,
            };
            return true;
        }
        children
            .iter_mut()
            .any(|child| child.flip_parent_axis(pane))
    }

    fn remove_child_pane(&mut self, pane: Uuid) -> bool {
        let Self::Split { children, .. } = self else {
            return false;
        };
        if let Some(index) = children
            .iter()
            .position(|child| matches!(child, Self::Pane { id, .. } if *id == pane))
        {
            children.remove(index);
        } else if !children
            .iter_mut()
            .any(|child| child.remove_child_pane(pane))
        {
            return false;
        }
        if children.len() == 1 {
            *self = children.pop().expect("one surviving child");
        }
        true
    }

    fn visit_panes(&self, visit: &mut impl FnMut(Uuid)) {
        match self {
            Self::Pane { id, .. } => visit(*id),
            Self::Split { children, .. } => {
                for child in children {
                    child.visit_panes(visit);
                }
            }
        }
    }

    fn visit_pane_nodes(&self, visit: &mut impl FnMut(Uuid, &PaneContent)) {
        match self {
            Self::Pane { id, content, .. } => visit(*id, content),
            Self::Split { children, .. } => {
                for child in children {
                    child.visit_pane_nodes(visit);
                }
            }
        }
    }

    fn content(&self, pane: Uuid) -> Option<&PaneContent> {
        match self {
            Self::Pane { id, content, .. } if *id == pane => Some(content),
            Self::Pane { .. } => None,
            Self::Split { children, .. } => children.iter().find_map(|child| child.content(pane)),
        }
    }

    fn content_mut(&mut self, pane: Uuid) -> Option<&mut PaneContent> {
        match self {
            Self::Pane { id, content, .. } if *id == pane => Some(content),
            Self::Pane { .. } => None,
            Self::Split { children, .. } => children
                .iter_mut()
                .find_map(|child| child.content_mut(pane)),
        }
    }
    fn contains(&self, pane: Uuid) -> bool {
        match self {
            Self::Pane { id, .. } => *id == pane,
            Self::Split { children, .. } => children.iter().any(|child| child.contains(pane)),
        }
    }

    fn pane_mut(&mut self, pane: Uuid, depth: usize) -> Option<&mut Self> {
        if depth >= MAX_DEPTH {
            return None;
        }
        match self {
            Self::Pane { id, .. } if *id == pane => Some(self),
            Self::Split { children, .. } => children
                .iter_mut()
                .find_map(|child| child.pane_mut(pane, depth + 1)),
            Self::Pane { .. } => None,
        }
    }
    fn node_count(&self) -> usize {
        match self {
            Self::Pane { .. } => 1,
            Self::Split { children, .. } => {
                1 + children.iter().map(Self::node_count).sum::<usize>()
            }
        }
    }

    fn first_pane(&self) -> Option<Uuid> {
        match self {
            Self::Pane { id, .. } => Some(*id),
            Self::Split { children, .. } => children.iter().find_map(Self::first_pane),
        }
    }

    pub fn pane_ids(&self, output: &mut Vec<String>) {
        match self {
            Self::Pane { id, .. } => output.push(id.to_string()),
            Self::Split { children, .. } => {
                for child in children {
                    child.pane_ids(output);
                }
            }
        }
    }

    fn cwd(&self, pane: Uuid) -> Option<&CwdObservation> {
        match self {
            Self::Pane { id, last_cwd, .. } if *id == pane => last_cwd.as_ref(),
            Self::Pane { .. } => None,
            Self::Split { children, .. } => children.iter().find_map(|child| child.cwd(pane)),
        }
    }

    fn cwd_mut(&mut self, pane: Uuid) -> Option<&mut Option<CwdObservation>> {
        match self {
            Self::Pane { id, last_cwd, .. } if *id == pane => Some(last_cwd),
            Self::Pane { .. } => None,
            Self::Split { children, .. } => {
                children.iter_mut().find_map(|child| child.cwd_mut(pane))
            }
        }
    }
}

#[derive(Default)]
struct Limits {
    ids: HashSet<Uuid>,
    tabs: usize,
    nodes: usize,
}

impl Limits {
    fn id(&mut self, id: Uuid) -> Result<(), InvalidLayout> {
        if id.is_nil() || !self.ids.insert(id) {
            return Err(InvalidLayout);
        }
        Ok(())
    }

    fn node(&mut self, node: &Node, depth: usize) -> Result<(), InvalidLayout> {
        self.nodes += 1;
        if depth > MAX_DEPTH || self.nodes > MAX_NODES {
            return Err(InvalidLayout);
        }
        match node {
            Node::Pane {
                id,
                last_cwd,
                content,
            } => {
                self.id(*id)?;
                if let Some(cwd) = last_cwd {
                    validate_path(&cwd.path)?;
                }
                if let PaneContent::Plugin(spec) = content {
                    if last_cwd.is_some() {
                        return Err(InvalidLayout);
                    }
                    validate_plugin_pane_spec(spec)?;
                }
            }
            Node::Split { children, .. } => {
                if children.len() < 2 {
                    return Err(InvalidLayout);
                }
                for child in children {
                    self.node(child, depth + 1)?;
                }
            }
        }
        Ok(())
    }
}

fn validate_label(label: &str) -> Result<(), InvalidLayout> {
    if label.is_empty() || label.len() > MAX_LABEL || label.chars().any(is_unsafe_display_char) {
        return Err(InvalidLayout);
    }
    Ok(())
}

fn valid_plugin_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_PLUGIN_PANE_ID_BYTES
        && !value.starts_with('.')
        && !value.starts_with('-')
        && !value.ends_with('.')
        && !value.contains("..")
        && value.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-' || b == b'_'
        })
}

pub fn validate_plugin_pane_spec(spec: &PluginPaneSpec) -> Result<(), InvalidLayout> {
    if !valid_plugin_identifier(&spec.plugin_id) || !valid_plugin_identifier(&spec.view_kind) {
        return Err(InvalidLayout);
    }
    if let Some(title) = &spec.title
        && (title.is_empty()
            || title.len() > MAX_PLUGIN_PANE_TITLE_BYTES
            || title.chars().any(is_unsafe_display_char))
    {
        return Err(InvalidLayout);
    }
    if let Some(state_json) = &spec.state_json
        && (state_json.len() > MAX_PLUGIN_PANE_STATE_BYTES || state_json.contains('\0'))
    {
        return Err(InvalidLayout);
    }
    if let Some(status_summary) = &spec.status_summary
        && (status_summary.len() > MAX_PLUGIN_PANE_STATUS_SUMMARY_BYTES
            || status_summary.chars().any(is_unsafe_display_char))
    {
        return Err(InvalidLayout);
    }
    Ok(())
}

fn validate_path(path: &[u8]) -> Result<(), InvalidLayout> {
    // Metadata also stores native Windows launch directories. Keep validation
    // portable; the execution host performs the filesystem check before launch.
    let drive_path = path.strip_prefix(br"\\?\").unwrap_or(path);
    let windows_absolute = drive_path.len() >= 3
        && drive_path[0].is_ascii_alphabetic()
        && drive_path[1] == b':'
        && matches!(drive_path[2], b'/' | b'\\');
    let unc = path
        .strip_prefix(br"\\?\UNC\")
        .or_else(|| path.strip_prefix(br"\\"));
    let windows_share = unc.is_some_and(|path| {
        let mut parts = path.split(|byte| matches!(byte, b'/' | b'\\'));
        parts
            .next()
            .is_some_and(|host| !host.is_empty() && host != b"?" && host != b".")
            && parts.next().is_some_and(|share| !share.is_empty())
    });
    if !(path.first() == Some(&b'/') || windows_absolute || windows_share)
        || path.len() > MAX_PATH
        || path.contains(&0)
    {
        return Err(InvalidLayout);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_directories_accept_absolute_unix_and_windows_paths() {
        for path in [
            b"/project".as_slice(),
            br"C:\project",
            br"\\?\C:\project",
            b"C:/project",
        ] {
            assert!(validate_path(path).is_ok());
        }
        for path in [
            b"relative".as_slice(),
            br"C:project",
            br"\project",
            b"/bad\0path",
        ] {
            assert!(validate_path(path).is_err());
        }
    }

    #[test]
    fn automatic_titles_follow_panes_and_tab_positions() {
        let mut layout = Layout::empty_terminal();
        let first = layout.primary().unwrap();
        let mut titles = HashMap::from([(first.pane, "한글; build 🐦".to_owned())]);
        assert_eq!(
            layout.display(&titles).workspaces[0].tabs[0].label,
            "한글; build 🐦"
        );
        let split = layout.split_pane(first, Axis::Horizontal).unwrap();
        titles.insert(split.pane, "other".into());
        assert_eq!(layout.display(&titles).workspaces[0].tabs[0].label, "Tab 1");
        assert_eq!(
            layout.pane_title(first, &titles).as_deref(),
            Some("한글; build 🐦")
        );
        let second = layout.add_tab(first.workspace, "temporary".into()).unwrap();
        assert_eq!(layout.workspaces[0].tabs[1].manual_name, None);
        layout.split_pane(second, Axis::Vertical).unwrap();
        assert_eq!(layout.display(&titles).workspaces[0].tabs[1].label, "Tab 2");
        layout.close(CloseTarget::Pane(split)).unwrap();
        assert_eq!(
            layout.display(&titles).workspaces[0].tabs[0].label,
            "한글; build 🐦"
        );
        layout
            .close(CloseTarget::Tab {
                workspace: first.workspace,
                tab: first.tab,
            })
            .unwrap();
        assert_eq!(layout.display(&titles).workspaces[0].tabs[0].label, "Tab 1");
    }

    #[test]
    fn manual_tab_name_survives_splits_and_each_pane_tracks_its_title() {
        let mut layout = Layout::empty_terminal();
        let location = layout.primary().unwrap();
        let mut titles = HashMap::from([(location.pane, "first".to_owned())]);
        layout
            .rename_tab(location, Some("tab name".into()))
            .unwrap();
        let split = layout.split_pane(location, Axis::Horizontal).unwrap();
        titles.insert(location.pane, "latest".into());
        titles.insert(split.pane, "second".into());
        assert_eq!(layout.pane_title(split, &titles).as_deref(), Some("second"));
        assert_eq!(
            layout.display(&titles).workspaces[0].tabs[0].label,
            "tab name"
        );
        assert_eq!(
            layout.pane_title(location, &titles).as_deref(),
            Some("latest")
        );
        layout.rename_tab(split, None).unwrap();
        assert_eq!(layout.display(&titles).workspaces[0].tabs[0].label, "Tab 1");
        layout.close(CloseTarget::Pane(split)).unwrap();
        assert_eq!(
            layout.display(&titles).workspaces[0].tabs[0].label,
            "latest"
        );
        titles.clear();
        assert_eq!(
            layout.display(&titles).workspaces[0].tabs[0].label,
            "Pane 1"
        );
    }

    #[test]
    fn terminal_titles_preserve_printable_text_and_bound_utf8() {
        assert_eq!(clean_title(" x;한글🦀 e\u{301} "), " x;한글🦀 e\u{301} ");
        assert_eq!(clean_title("a\n\x1b\u{202e}b"), "ab");
        assert_eq!(clean_title(&"한".repeat(400)).len(), 1023);
        assert!(validate_label("tab\u{202e}evil").is_err());
        assert!(validate_label("tab\u{2066}evil").is_err());
        assert!(validate_label("normal-tab").is_ok());
    }

    #[test]
    fn add_tab_defaults_to_automatic_title_and_manual_name_is_opt_in() {
        let mut layout = Layout::empty_terminal();
        let first = layout.primary().unwrap();
        let auto_tab = layout
            .add_tab(first.workspace, "Claude Code".into())
            .unwrap();
        let pinned_tab = layout
            .add_tab_with_manual_name(first.workspace, "Pinned".into(), Some("Pinned".into()))
            .unwrap();

        assert_eq!(layout.workspaces[0].tabs[1].manual_name, None);
        assert_eq!(
            layout.workspaces[0].tabs[2].manual_name.as_deref(),
            Some("Pinned")
        );

        let titles = HashMap::from([
            (auto_tab.pane, "✳ Fix title sync".to_owned()),
            (pinned_tab.pane, "Ignored OSC title".to_owned()),
        ]);
        let displayed = layout.display(&titles);
        assert_eq!(displayed.workspaces[0].tabs[1].label, "✳ Fix title sync");
        assert_eq!(displayed.workspaces[0].tabs[2].label, "Pinned");
    }

    #[test]
    fn plugin_pane_legacy_json_round_trip_and_default_skip() {
        let legacy_json = serde_json::json!({
            "workspaces": [{
                "id": Uuid::new_v4(),
                "label": "Main",
                "tabs": [{
                    "id": Uuid::new_v4(),
                    "label": "Shell",
                    "root": {
                        "kind": "pane",
                        "id": Uuid::new_v4(),
                        "last_cwd": null
                    }
                }]
            }]
        });
        let layout: Layout = serde_json::from_value(legacy_json).unwrap();
        layout.validate().unwrap();
        let primary = layout.primary().unwrap();
        assert_eq!(layout.pane_content(primary), Some(&PaneContent::Terminal));
        assert!(!layout.is_plugin_pane(primary));
        let serialized = serde_json::to_value(&layout).unwrap();
        assert!(
            serialized["workspaces"][0]["tabs"][0]["root"]
                .get("content")
                .is_none()
        );
    }

    #[test]
    fn plugin_pane_lifecycle_titles_and_validation() {
        let mut layout = Layout::empty_terminal();
        let terminal = layout.primary().unwrap();
        let spec = PluginPaneSpec {
            plugin_id: "corvid.code-reader".into(),
            view_kind: "code_reader".into(),
            title: Some("Code Reader".into()),
            state_json: Some(r#"{"path":"src/lib.rs"}"#.into()),
            status_summary: Some("Reading lib.rs (Step 1/3)".into()),
        };
        let plugin_tab = layout
            .add_plugin_tab(terminal.workspace, "Code".into(), None, spec.clone())
            .unwrap();
        assert!(layout.is_plugin_pane(plugin_tab));
        assert_eq!(layout.plugin_pane(plugin_tab), Some(&spec));
        assert_eq!(
            layout.display(&HashMap::new()).workspaces[0].tabs[1].label,
            "Code Reader"
        );

        let split_spec = PluginPaneSpec {
            plugin_id: "corvid.code-reader".into(),
            view_kind: "file_viewer".into(),
            title: None,
            state_json: None,
            status_summary: None,
        };
        let split_plugin = layout
            .split_plugin_pane(terminal, Axis::Horizontal, split_spec)
            .unwrap();
        assert_eq!(
            layout.pane_title(split_plugin, &HashMap::new()).as_deref(),
            Some("file_viewer")
        );

        let titles = HashMap::from([(split_plugin.pane, "Override Title".to_owned())]);
        assert_eq!(
            layout.pane_title(split_plugin, &titles).as_deref(),
            Some("Override Title")
        );

        layout
            .update_plugin_pane(
                split_plugin,
                Some(Some("Updated".into())),
                Some(Some(r#"{"line":42}"#.into())),
                Some(Some("src/main.rs:42".into())),
            )
            .unwrap();
        let updated = layout.plugin_pane(split_plugin).unwrap().clone();
        assert_eq!(updated.title.as_deref(), Some("Updated"));
        assert_eq!(updated.state_json.as_deref(), Some(r#"{"line":42}"#));
        assert_eq!(updated.status_summary.as_deref(), Some("src/main.rs:42"));

        // Terminal pane update must fail.
        assert!(
            layout
                .update_plugin_pane(terminal, Some(Some("Nope".into())), None, None)
                .is_err()
        );

        // JSON persistence round-trip preserves plugin pane metadata.
        let json = serde_json::to_string(&layout).unwrap();
        let restored: Layout = serde_json::from_str(&json).unwrap();
        restored.validate().unwrap();
        assert_eq!(restored.plugin_pane(split_plugin), Some(&updated));

        // Validation rejects invalid IDs, unsafe titles, oversized state, NUL, and last_cwd.
        let mut bad = PluginPaneSpec {
            plugin_id: "Bad/Id".into(),
            view_kind: "viewer".into(),
            title: None,
            state_json: None,
            status_summary: None,
        };
        assert!(validate_plugin_pane_spec(&bad).is_err());
        bad.plugin_id = "ok.plugin".into();
        bad.title = Some("bad\u{202e}title".into());
        assert!(validate_plugin_pane_spec(&bad).is_err());
        bad.title = Some("a".repeat(MAX_PLUGIN_PANE_TITLE_BYTES + 1));
        assert!(validate_plugin_pane_spec(&bad).is_err());
        bad.title = None;
        bad.state_json = Some("x".repeat(MAX_PLUGIN_PANE_STATE_BYTES + 1));
        assert!(validate_plugin_pane_spec(&bad).is_err());
        bad.state_json = Some("a\0b".into());
        assert!(validate_plugin_pane_spec(&bad).is_err());
        bad.state_json = None;
        bad.status_summary = Some("s".repeat(MAX_PLUGIN_PANE_STATUS_SUMMARY_BYTES + 1));
        assert!(validate_plugin_pane_spec(&bad).is_err());
        bad.status_summary = Some("bad\nsummary".into());
        assert!(validate_plugin_pane_spec(&bad).is_err());

        let mut invalid_layout = Layout::empty_terminal();
        if let Node::Pane {
            last_cwd, content, ..
        } = &mut invalid_layout.workspaces[0].tabs[0].root
        {
            *last_cwd = Some(CwdObservation {
                path: b"/tmp".to_vec(),
                observed_unix_ms: 1,
                source: CwdSource::LaunchDirectory,
            });
            *content = PaneContent::Plugin(spec);
        }
        assert!(invalid_layout.validate().is_err());

        // Closing terminal next to plugin pane leaves plugin pane intact.
        layout.close(CloseTarget::Pane(terminal)).unwrap();
        assert!(layout.is_plugin_pane(split_plugin));
    }

    #[test]
    fn split_pane_before_places_new_pane_first() {
        let mut layout = Layout::empty_terminal();
        let original = Location {
            workspace: layout.workspaces[0].id,
            tab: layout.workspaces[0].tabs[0].id,
            pane: layout.workspaces[0].tabs[0].root.first_pane().unwrap(),
        };
        let added = layout
            .split_pane_before(original, Axis::Horizontal)
            .expect("split before");
        let panes = layout.panes(original.workspace, original.tab);
        assert_eq!(panes, vec![added, original]);
    }

    #[test]
    fn auto_name_priority_and_cleanup_on_owner_pane_close() {
        let mut layout = Layout::empty_terminal();
        let p1 = layout.primary().unwrap();
        let p2 = layout.split_pane(p1, Axis::Horizontal).unwrap();
        let mut titles = HashMap::new();
        titles.insert(p1.pane, "claude".to_owned());

        // Split tab falls back to Tab 1 before auto_name is set.
        assert_eq!(layout.display(&titles).workspaces[0].tabs[0].label, "Tab 1");

        // Auto name overrides fallback and tracks owner.
        assert!(
            layout
                .set_tab_auto_name(p1, Some("Read: PR #1094".into()))
                .unwrap()
        );
        assert!(
            !layout
                .set_tab_auto_name(p1, Some("Read: PR #1094".into()))
                .unwrap()
        );
        assert_eq!(
            layout.display(&titles).workspaces[0].tabs[0].label,
            "Read: PR #1094"
        );

        // Manual name wins over auto_name; clearing manual name restores auto_name.
        layout.rename_tab(p1, Some("My Tab".into())).unwrap();
        assert_eq!(
            layout.display(&titles).workspaces[0].tabs[0].label,
            "My Tab"
        );
        layout.rename_tab(p1, None).unwrap();
        assert_eq!(
            layout.display(&titles).workspaces[0].tabs[0].label,
            "Read: PR #1094"
        );

        // Closing the non-owner pane preserves auto_name; wait — test closing non-owner first.
        let p3 = layout.split_pane(p2, Axis::Vertical).unwrap();
        layout.close(CloseTarget::Pane(p3)).unwrap();
        assert_eq!(
            layout.workspaces[0].tabs[0].auto_name.as_deref(),
            Some("Read: PR #1094")
        );

        // Closing the owner pane clears auto_name and owner.
        layout.close(CloseTarget::Pane(p1)).unwrap();
        assert_eq!(layout.workspaces[0].tabs[0].auto_name, None);
        assert_eq!(layout.workspaces[0].tabs[0].auto_name_owner, None);
        assert_eq!(
            layout.display(&titles).workspaces[0].tabs[0].label,
            "Pane 1"
        );
        let _ = p2;
    }

    #[test]
    fn flip_split_axis_toggles_horizontal_and_vertical() {
        let mut layout = Layout::empty_terminal();
        let p1 = layout.primary().unwrap();
        assert!(!layout.flip_split_axis(p1).unwrap());

        let p2 = layout.split_pane(p1, Axis::Horizontal).unwrap();
        assert!(layout.flip_split_axis(p2).unwrap());
        assert!(matches!(
            layout.workspaces[0].tabs[0].root,
            Node::Split {
                axis: Axis::Vertical,
                ..
            }
        ));
        assert!(layout.flip_split_axis(p1).unwrap());
        assert!(matches!(
            layout.workspaces[0].tabs[0].root,
            Node::Split {
                axis: Axis::Horizontal,
                ..
            }
        ));
    }

    #[test]
    fn swap_panes_preserves_content_and_cwd() {
        let mut layout = Layout::empty_terminal();
        let p1 = layout.primary().unwrap();
        layout
            .record_cwd(
                p1,
                CwdObservation {
                    path: b"/work".to_vec(),
                    observed_unix_ms: 42,
                    source: CwdSource::LaunchDirectory,
                },
            )
            .unwrap();
        let spec = PluginPaneSpec {
            plugin_id: "corvid.code-reader".into(),
            view_kind: "code_reader".into(),
            title: Some("Code Reader".into()),
            state_json: None,
            status_summary: None,
        };
        let p2 = layout
            .split_plugin_pane(p1, Axis::Horizontal, spec.clone())
            .unwrap();

        assert!(
            !layout
                .swap_panes(p1.workspace, p1.tab, p1.pane, p1.pane)
                .unwrap()
        );
        assert!(
            layout
                .swap_panes(p1.workspace, p1.tab, p1.pane, p2.pane)
                .unwrap()
        );
        assert_eq!(layout.panes(p1.workspace, p1.tab), vec![p2, p1]);
        assert_eq!(
            layout.last_cwd(p1).map(|c| c.path.as_slice()),
            Some(b"/work".as_slice())
        );
        assert_eq!(layout.plugin_pane(p2), Some(&spec));
    }

    #[test]
    fn rearrange_pane_moves_to_all_four_edges_in_two_and_three_pane_tabs() {
        let mut layout = Layout::empty_terminal();
        let p1 = layout.primary().unwrap();
        let p2 = layout.split_pane(p1, Axis::Horizontal).unwrap();

        assert!(
            layout
                .rearrange_pane(p1.workspace, p1.tab, p2.pane, p1.pane, PanePlacement::Top)
                .unwrap()
        );
        assert!(matches!(
            layout.workspaces[0].tabs[0].root,
            Node::Split {
                axis: Axis::Vertical,
                ..
            }
        ));
        assert_eq!(layout.panes(p1.workspace, p1.tab), vec![p2, p1]);

        assert!(
            layout
                .rearrange_pane(
                    p1.workspace,
                    p1.tab,
                    p2.pane,
                    p1.pane,
                    PanePlacement::Bottom
                )
                .unwrap()
        );
        assert_eq!(layout.panes(p1.workspace, p1.tab), vec![p1, p2]);

        let p3 = layout.split_pane(p2, Axis::Horizontal).unwrap();
        assert!(
            layout
                .rearrange_pane(p1.workspace, p1.tab, p3.pane, p1.pane, PanePlacement::Left)
                .unwrap()
        );
        layout.validate().unwrap();
        assert_eq!(layout.panes(p1.workspace, p1.tab), vec![p3, p1, p2]);

        assert!(
            layout
                .rearrange_pane(p1.workspace, p1.tab, p3.pane, p2.pane, PanePlacement::Right)
                .unwrap()
        );
        layout.validate().unwrap();
        assert_eq!(layout.panes(p1.workspace, p1.tab), vec![p1, p2, p3]);
    }
}
