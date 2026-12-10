use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Result, bail, ensure};
use corvid_async::{mpsc, watch};
use corvid_core::Viewport;
use corvid_protocol::ansi_screen::Screen;
use corvid_protocol::wire::create_view::Target;
use corvid_protocol::wire::layout_node_state::Body as NodeBody;
use corvid_protocol::wire::reorder_tab::Placement;
use corvid_protocol::wire::{
    LayoutNodeState, SplitAxis, SplitState, TabState, TabStep, TerminalHistory, TerminalState,
    ViewSelection, WorkspaceState,
};
use corvid_vt::{KittyGraphicsPolicy, TerminalScreen};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use uuid::Uuid;

use super::{Action, AttachTarget, Destination, Grid, Inventory, Shared, Snapshot};

enum PtyEvent {
    Output(String, Vec<u8>),
    Exited(String),
}

struct DirectPane {
    pane_id: String,
    terminal_id: String,
    title: String,
    master: Box<dyn MasterPty + Send>,
    writer_tx: std::sync::mpsc::SyncSender<Vec<u8>>,
    child: Box<dyn Child + Send + Sync>,
    screen: TerminalScreen,
    grid: Grid,
}

impl DirectPane {
    fn write_bytes(&self, bytes: Vec<u8>) {
        if !bytes.is_empty() {
            let _ = self.writer_tx.try_send(bytes);
        }
    }
}

#[derive(Clone)]
enum DirectLayout {
    Leaf {
        pane_id: String,
    },
    Split {
        axis: SplitAxis,
        children: Vec<DirectLayout>,
    },
}

impl DirectLayout {
    fn contains(&self, target: &str) -> bool {
        match self {
            Self::Leaf { pane_id } => pane_id == target,
            Self::Split { children, .. } => children.iter().any(|child| child.contains(target)),
        }
    }

    fn first_pane(&self) -> Option<&str> {
        match self {
            Self::Leaf { pane_id } => Some(pane_id.as_str()),
            Self::Split { children, .. } => children.iter().find_map(Self::first_pane),
        }
    }

    fn split_pane(&mut self, target: &str, axis: SplitAxis, new_pane_id: String) -> bool {
        match self {
            Self::Leaf { pane_id } if pane_id == target => {
                let existing = Self::Leaf {
                    pane_id: pane_id.clone(),
                };
                let added = Self::Leaf {
                    pane_id: new_pane_id,
                };
                *self = Self::Split {
                    axis,
                    children: vec![existing, added],
                };
                true
            }
            Self::Leaf { .. } => false,
            Self::Split {
                axis: current_axis,
                children,
            } => {
                if *current_axis == axis
                    && let Some(pos) = children
                        .iter()
                        .position(|c| matches!(c, Self::Leaf { pane_id } if pane_id == target))
                {
                    children.insert(
                        pos + 1,
                        Self::Leaf {
                            pane_id: new_pane_id,
                        },
                    );
                    return true;
                }
                for child in children {
                    if child.split_pane(target, axis, new_pane_id.clone()) {
                        return true;
                    }
                }
                false
            }
        }
    }

    fn remove_pane(&mut self, target: &str) -> bool {
        let Self::Split { children, .. } = self else {
            return matches!(self, Self::Leaf { pane_id } if pane_id == target);
        };
        let mut index = 0;
        while index < children.len() {
            if children[index].remove_pane(target) {
                if matches!(&children[index], Self::Leaf { pane_id } if pane_id == target) {
                    children.remove(index);
                } else if let Self::Split {
                    children: nested, ..
                } = &mut children[index]
                    && nested.is_empty()
                {
                    children.remove(index);
                }
                break;
            }
            index += 1;
        }
        if children.len() == 1 {
            *self = children.remove(0);
            return false;
        }
        children.is_empty()
    }

    fn to_wire(
        &self,
        panes: &HashMap<String, DirectPane>,
        nodes: &mut Vec<LayoutNodeState>,
    ) -> u32 {
        let index = nodes.len() as u32;
        match self {
            Self::Leaf { pane_id } => {
                let title = panes
                    .get(pane_id)
                    .map_or_else(|| "Shell".to_owned(), |pane| pane.title.clone());
                nodes.push(LayoutNodeState {
                    title,
                    manual_name: None,
                    body: Some(NodeBody::PaneId(pane_id.clone())),
                });
            }
            Self::Split { axis, children } => {
                nodes.push(LayoutNodeState::default());
                let mut child_indices = Vec::with_capacity(children.len());
                for child in children {
                    child_indices.push(child.to_wire(panes, nodes));
                }
                nodes[index as usize] = LayoutNodeState {
                    title: String::new(),
                    manual_name: None,
                    body: Some(NodeBody::Split(SplitState {
                        axis: *axis as i32,
                        children: child_indices,
                    })),
                };
            }
        }
        index
    }
}

struct DirectTab {
    tab_id: String,
    label: String,
    manual_name: Option<String>,
    layout: DirectLayout,
}

struct DirectWorkspace {
    destination: Destination,
    directory: Option<String>,
    workspace_id: String,
    workspace_label: String,
    tabs: Vec<DirectTab>,
    panes: HashMap<String, DirectPane>,
    selected: ViewSelection,
    events_tx: mpsc::Sender<PtyEvent>,
    grid: Grid,
    terminal_colors: Option<corvid_protocol::wire::TerminalColors>,
}

impl DirectWorkspace {
    fn new(
        destination: Destination,
        target: &AttachTarget,
        grid: Grid,
        events_tx: mpsc::Sender<PtyEvent>,
    ) -> Result<Self> {
        let (requested_workspace_id, workspace_label, directory) = match target {
            AttachTarget::Direct {
                workspace_id,
                label,
                directory,
            } => (
                workspace_id.clone(),
                label
                    .clone()
                    .unwrap_or_else(|| destination.label().to_owned()),
                directory.clone(),
            ),
            AttachTarget::NewWorkspace {
                label, directory, ..
            } => (None, label.clone(), directory.clone()),
            _ => (None, destination.label().to_owned(), None),
        };
        let workspace_id = requested_workspace_id.unwrap_or_else(|| Uuid::new_v4().to_string());
        let tab_id = Uuid::new_v4().to_string();
        let pane_id = Uuid::new_v4().to_string();
        let mut workspace = Self {
            destination,
            directory,
            workspace_id: workspace_id.clone(),
            workspace_label,
            tabs: Vec::new(),
            panes: HashMap::new(),
            selected: ViewSelection {
                workspace_id,
                tab_id: tab_id.clone(),
                pane_id: pane_id.clone(),
            },
            events_tx,
            grid,
            terminal_colors: None,
        };
        let pane = workspace.spawn_pane(&pane_id, grid)?;
        workspace.panes.insert(pane_id.clone(), pane);
        workspace.tabs.push(DirectTab {
            tab_id,
            label: "Shell 1".into(),
            manual_name: None,
            layout: DirectLayout::Leaf { pane_id },
        });
        Ok(workspace)
    }

    fn spawn_pane(&self, pane_id: &str, grid: Grid) -> Result<DirectPane> {
        let pty = native_pty_system();
        let pair = pty.openpty(pty_size(grid))?;
        let mut reader = pair.master.try_clone_reader()?;
        let mut writer = pair.master.take_writer()?;
        let (writer_tx, writer_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(64);
        std::thread::Builder::new()
            .name("corvid-direct-pty-write".into())
            .spawn(move || {
                while let Ok(bytes) = writer_rx.recv() {
                    if writer.write_all(&bytes).is_err() || writer.flush().is_err() {
                        break;
                    }
                }
            })?;
        let id = pane_id.to_owned();
        let tx = self.events_tx.clone();
        std::thread::Builder::new()
            .name("corvid-direct-pty".into())
            .spawn(move || {
                let mut buffer = [0u8; 8192];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) | Err(_) => {
                            let _ = tx.send_blocking(PtyEvent::Exited(id));
                            break;
                        }
                        Ok(n) => {
                            if tx
                                .send_blocking(PtyEvent::Output(id.clone(), buffer[..n].to_vec()))
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
            })?;

        let command = build_command(&self.destination, self.directory.as_deref())?;
        let child = pair.slave.spawn_command(command)?;
        drop(pair.slave);

        let title = match &self.destination {
            Destination::DirectSsh(alias) => format!("ssh {}", alias.as_str()),
            #[cfg(windows)]
            Destination::DirectWsl(distribution) => format!("wsl {}", distribution.as_str()),
            _ => "Shell".into(),
        };
        let viewport = Viewport::new(grid.cols.get(), grid.rows.get())?;
        let mut screen = TerminalScreen::new(viewport)?;
        if grid.cell_width_px > 0 && grid.cell_height_px > 0 {
            let _ =
                screen.resize_with_cell_size(viewport, grid.cell_width_px, grid.cell_height_px)?;
        }
        screen.set_kitty_graphics_policy(KittyGraphicsPolicy {
            enabled: true,
            allow_file_transfer: matches!(
                self.destination,
                Destination::Local | Destination::DirectLocal
            ),
        })?;
        screen.configure_clipboard(true, true);
        if grid.cell_width_px > 0 && grid.cell_height_px > 0 {
            let _ = screen.resize_with_cell_size(viewport, grid.cell_width_px, grid.cell_height_px);
        }
        if let Some(colors) = &self.terminal_colors {
            let _ = screen.set_colors(colors);
        }
        Ok(DirectPane {
            pane_id: pane_id.to_owned(),
            terminal_id: Uuid::new_v4().to_string(),
            title,
            master: pair.master,
            writer_tx,
            child,
            screen,
            grid,
        })
    }

    fn active_pane(&self) -> Option<&DirectPane> {
        self.panes.get(&self.selected.pane_id)
    }

    fn active_pane_mut(&mut self) -> Option<&mut DirectPane> {
        self.panes.get_mut(&self.selected.pane_id)
    }

    fn resize_active(&mut self, grid: Grid) -> Result<()> {
        self.grid = grid;
        let Some(pane) = self.active_pane_mut() else {
            return Ok(());
        };
        if pane.grid == grid {
            return Ok(());
        }
        pane.master.resize(pty_size(grid))?;
        let viewport = Viewport::new(grid.cols.get(), grid.rows.get())?;
        let replies =
            pane.screen
                .resize_with_cell_size(viewport, grid.cell_width_px, grid.cell_height_px)?;
        if !replies.is_empty() {
            pane.write_bytes(replies);
        }
        pane.grid = grid;
        Ok(())
    }

    fn create(&mut self, target: Target) -> Result<()> {
        match target {
            Target::TabLabel(label) => {
                let tab_id = Uuid::new_v4().to_string();
                let pane_id = Uuid::new_v4().to_string();
                let pane = self.spawn_pane(&pane_id, self.grid)?;
                self.panes.insert(pane_id.clone(), pane);
                let cleaned = corvid_core::layout::clean_title(&label);
                let label = if cleaned.trim().is_empty() {
                    format!("Shell {}", self.tabs.len() + 1)
                } else {
                    cleaned.trim().to_owned()
                };
                self.tabs.push(DirectTab {
                    tab_id: tab_id.clone(),
                    label,
                    manual_name: None,
                    layout: DirectLayout::Leaf {
                        pane_id: pane_id.clone(),
                    },
                });
                self.selected = ViewSelection {
                    workspace_id: self.workspace_id.clone(),
                    tab_id,
                    pane_id,
                };
            }
            Target::SplitAxis(raw_axis) => {
                let target_pane = self.selected.pane_id.clone();
                self.split_pane(&target_pane, raw_axis)?;
            }
            Target::SplitPane(split) => {
                self.split_pane(&split.pane_id, split.axis)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn split_pane(&mut self, target_pane: &str, raw_axis: i32) -> Result<()> {
        let axis = match SplitAxis::try_from(raw_axis) {
            Ok(SplitAxis::Horizontal) => SplitAxis::Horizontal,
            Ok(SplitAxis::Vertical) => SplitAxis::Vertical,
            _ => SplitAxis::Horizontal,
        };
        let Some(tab_index) = self
            .tabs
            .iter()
            .position(|tab| tab.layout.contains(target_pane))
        else {
            return Ok(());
        };
        let new_pane_id = Uuid::new_v4().to_string();
        let pane = self.spawn_pane(&new_pane_id, self.grid)?;
        let tab = &mut self.tabs[tab_index];
        if tab
            .layout
            .split_pane(target_pane, axis, new_pane_id.clone())
        {
            let tab_id = tab.tab_id.clone();
            self.panes.insert(new_pane_id.clone(), pane);
            self.selected = ViewSelection {
                workspace_id: self.workspace_id.clone(),
                tab_id,
                pane_id: new_pane_id,
            };
        }
        Ok(())
    }

    fn close_pane(&mut self, pane_id: &str) -> (bool, Vec<String>) {
        let mut removed = Vec::new();
        if let Some(mut pane) = self.panes.remove(pane_id) {
            let _ = pane.child.kill();
            removed.push(pane_id.to_owned());
        }
        let mut tab_index = 0;
        while tab_index < self.tabs.len() {
            if self.tabs[tab_index].layout.contains(pane_id) {
                let empty = self.tabs[tab_index].layout.remove_pane(pane_id);
                if empty {
                    self.tabs.remove(tab_index);
                }
                break;
            }
            tab_index += 1;
        }
        if self.tabs.is_empty() {
            return (true, removed);
        }
        if self.selected.pane_id == pane_id
            || !self.tabs.iter().any(|tab| {
                tab.tab_id == self.selected.tab_id && tab.layout.contains(&self.selected.pane_id)
            })
        {
            let tab = &self.tabs[0];
            if let Some(next_pane) = tab.layout.first_pane() {
                self.selected = ViewSelection {
                    workspace_id: self.workspace_id.clone(),
                    tab_id: tab.tab_id.clone(),
                    pane_id: next_pane.to_owned(),
                };
            }
        }
        (false, removed)
    }

    fn close_tab(&mut self, tab_id: &str) -> (bool, Vec<String>) {
        let Some(pos) = self.tabs.iter().position(|tab| tab.tab_id == tab_id) else {
            return (self.tabs.is_empty(), Vec::new());
        };
        let tab = self.tabs.remove(pos);
        let doomed: Vec<String> = self
            .panes
            .keys()
            .filter(|id| tab.layout.contains(id))
            .cloned()
            .collect();
        for id in &doomed {
            if let Some(mut pane) = self.panes.remove(id) {
                let _ = pane.child.kill();
            }
        }
        if self.tabs.is_empty() {
            return (true, doomed);
        }
        if self.selected.tab_id == tab_id {
            let next_idx = pos.min(self.tabs.len() - 1);
            let next_tab = &self.tabs[next_idx];
            if let Some(next_pane) = next_tab.layout.first_pane() {
                self.selected = ViewSelection {
                    workspace_id: self.workspace_id.clone(),
                    tab_id: next_tab.tab_id.clone(),
                    pane_id: next_pane.to_owned(),
                };
            }
        }
        (false, doomed)
    }

    fn reorder_tab(&mut self, tab_id: &str, placement: Option<Placement>) -> bool {
        let Some(from) = self.tabs.iter().position(|tab| tab.tab_id == tab_id) else {
            return false;
        };
        let len = self.tabs.len();
        let target = match placement {
            Some(Placement::Step(raw_step)) => match TabStep::try_from(raw_step) {
                Ok(TabStep::Left) => from.saturating_sub(1),
                Ok(TabStep::Right) => (from + 1).min(len - 1),
                _ => return false,
            },
            Some(Placement::BeforeTabId(anchor_id)) => {
                let Some(anchor) = self.tabs.iter().position(|tab| tab.tab_id == anchor_id) else {
                    return false;
                };
                if from < anchor {
                    anchor.saturating_sub(1)
                } else {
                    anchor
                }
            }
            Some(Placement::AfterTabId(anchor_id)) => {
                let Some(anchor) = self.tabs.iter().position(|tab| tab.tab_id == anchor_id) else {
                    return false;
                };
                if from > anchor {
                    (anchor + 1).min(len - 1)
                } else {
                    anchor
                }
            }
            None => return false,
        };
        if target == from {
            return false;
        }
        let tab = self.tabs.remove(from);
        self.tabs.insert(target, tab);
        true
    }

    fn shutdown(&mut self) {
        for (_, mut pane) in self.panes.drain() {
            let _ = pane.child.kill();
        }
    }

    fn inventory(&self) -> Arc<Inventory> {
        let mut tabs = Vec::with_capacity(self.tabs.len());
        let mut terminals = Vec::with_capacity(self.panes.len());
        for tab in &self.tabs {
            let mut nodes = Vec::new();
            tab.layout.to_wire(&self.panes, &mut nodes);
            tabs.push(TabState {
                tab_id: tab.tab_id.clone(),
                label: tab.label.clone(),
                manual_name: tab.manual_name.clone(),
                nodes,
            });
        }
        for pane in self.panes.values() {
            let tab_id = self
                .tabs
                .iter()
                .find(|tab| tab.layout.contains(&pane.pane_id))
                .map_or_else(|| self.selected.tab_id.clone(), |tab| tab.tab_id.clone());
            terminals.push(TerminalState {
                terminal_id: pane.terminal_id.clone(),
                location: Some(ViewSelection {
                    workspace_id: self.workspace_id.clone(),
                    tab_id,
                    pane_id: pane.pane_id.clone(),
                }),
                program_status: pane.screen.program_status(),
                reported_directory: pane.screen.reported_directory(),
                execution_context: pane.screen.execution_context(),
                user_vars: pane.screen.user_vars(),
                host_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
                host_outdated: false,
            });
        }
        Arc::new(Inventory {
            workspaces: vec![WorkspaceState {
                workspace_id: self.workspace_id.clone(),
                label: self.workspace_label.clone(),
                tabs,
            }],
            terminals,
            agents: Vec::new(),
            clients: Vec::new(),
            attention: Vec::new(),
            hub_snapshot: None,
        })
    }

    fn cache_active_images(&self, shared: &Arc<Shared>, meta: &corvid_protocol::TerminalFrameMeta) {
        let Some(pane) = self.active_pane() else {
            return;
        };
        for placement in &meta.image_placements {
            if !shared.has_cached_image(
                &self.selected.pane_id,
                placement.image_id,
                placement.image_generation,
            ) && let Ok(Some(encoded)) = pane.screen.encode_image_png(placement.image_id)
            {
                shared.cache_png_image(
                    &self.selected.pane_id,
                    placement.image_id,
                    encoded.generation,
                    &encoded.png_bytes,
                );
            }
        }
    }

    fn publish_active_screen(&self, shared: &Arc<Shared>) {
        let Some(pane) = self.active_pane() else {
            return;
        };
        let meta = pane.screen.frame_meta();
        self.cache_active_images(shared, &meta);
        if let Ok(snap) = pane.screen.snapshot() {
            shared.publish_active_screen(
                self.selected.pane_id.clone(),
                Arc::new(snap.into_screen()),
                meta,
            );
        }
    }

    fn publish_view(&self, shared: &Arc<Shared>, active_screen_ready: bool) {
        let inventory = self.inventory();
        let selected = self.selected.clone();
        let active = self.active_pane();
        let terminal_id = active.map(|pane| pane.terminal_id.clone());
        let meta = active.map_or_else(corvid_protocol::TerminalFrameMeta::default, |pane| {
            pane.screen.frame_meta()
        });
        self.cache_active_images(shared, &meta);
        let pane_screens: HashMap<String, Arc<Screen>> = self
            .panes
            .iter()
            .filter_map(|(id, pane)| {
                pane.screen
                    .snapshot()
                    .ok()
                    .map(|snap| (id.clone(), Arc::new(snap.into_screen())))
            })
            .collect();
        let pane_images: HashMap<String, Vec<corvid_protocol::wire::TerminalImagePlacement>> = self
            .panes
            .iter()
            .map(|(id, pane)| {
                (
                    id.clone(),
                    pane.screen.image_placements().unwrap_or_default(),
                )
            })
            .collect();
        let pane_cell_sizes: HashMap<String, (u32, u32)> = self
            .panes
            .iter()
            .filter(|(_, pane)| pane.grid.cell_width_px > 0 && pane.grid.cell_height_px > 0)
            .map(|(id, pane)| {
                (
                    id.clone(),
                    (pane.grid.cell_width_px, pane.grid.cell_height_px),
                )
            })
            .collect();
        let pane_order: VecDeque<String> = self.panes.keys().cloned().collect();

        shared.publish_view(move |state: &mut Snapshot| {
            let ui = Arc::make_mut(&mut state.ui);
            ui.direct_mode = true;
            ui.connected = true;
            ui.changing = false;
            ui.inventory_ready = true;
            ui.inventory = Some(inventory);
            ui.selected = Some(selected);
            ui.terminal_id = terminal_id;
            ui.close_supported = true;
            ui.naming_supported = true;
            ui.reorder_supported = true;
            ui.split_target_supported = true;
            ui.command_history_supported = true;
            ui.restore_supported = false;
            ui.session_clients_supported = false;
            ui.daemon_upgrade_available = None;
            ui.message.clear();

            state.pane_screens = Arc::new(pane_screens);
            state.pane_images = Arc::new(pane_images);
            state.pane_cell_sizes = Arc::new(pane_cell_sizes);
            state.pane_order = pane_order;
            state.active_screen_ready = active_screen_ready;
            state.meta = meta;
        });
    }
}

impl Drop for DirectWorkspace {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn pty_size(grid: Grid) -> PtySize {
    let viewport = Viewport {
        cols: grid.cols,
        rows: grid.rows,
    };
    corvid_vt::shell::pty_size(viewport, grid.cell_width_px, grid.cell_height_px)
}

fn build_command(destination: &Destination, directory: Option<&str>) -> Result<CommandBuilder> {
    let mut command = match destination {
        Destination::DirectLocal => {
            return Ok(corvid_vt::shell::default_shell_command(
                directory.map(Path::new),
            ));
        }
        Destination::DirectSsh(alias) => {
            ensure!(
                !alias.as_str().starts_with('-'),
                "SSH host alias cannot begin with '-'"
            );
            let mut cmd = CommandBuilder::new("ssh");
            cmd.arg(alias.as_str());
            cmd
        }
        #[cfg(windows)]
        Destination::DirectWsl(distribution) => {
            ensure!(
                !distribution.as_str().starts_with('-'),
                "WSL distribution name cannot begin with '-'"
            );
            let mut cmd = CommandBuilder::new("wsl.exe");
            cmd.arg("--distribution");
            cmd.arg(distribution.as_str());
            let target_dir = directory
                .map(str::trim)
                .filter(|dir| !dir.is_empty())
                .unwrap_or("~");
            cmd.arg("--cd");
            cmd.arg(target_dir);
            cmd
        }
        _ => bail!("direct backend requires a direct destination"),
    };
    command.env("TERM", "xterm-256color");
    command.env("COLORTERM", "truecolor");
    command.env("TERM_PROGRAM", "ghostty");
    command.env("TERM_PROGRAM_VERSION", corvid_vt::GHOSTTY_COMPAT_VERSION);
    Ok(command)
}

pub(super) async fn run(
    destination: Destination,
    target: AttachTarget,
    mut actions: mpsc::Receiver<Action>,
    mut sizes: watch::Receiver<(u64, u64, Grid)>,
    shared: &Arc<Shared>,
) -> Result<String> {
    let (_, _, initial_grid) = *sizes.borrow();
    let (events_tx, mut events_rx) = mpsc::channel(64);
    let mut deferred_event: Option<PtyEvent> = None;
    let mut workspace = DirectWorkspace::new(destination, &target, initial_grid, events_tx)?;
    workspace.publish_view(shared, true);
    let anim_epoch = std::time::Instant::now();
    let mut animations_active = false;

    loop {
        let anim_delay = if animations_active {
            let delay = workspace.active_pane_mut().and_then(|pane| {
                let now_ms = anim_epoch.elapsed().as_millis() as u64;
                pane.screen
                    .tick_kitty_animations(now_ms)
                    .ok()
                    .flatten()
                    .map(|ms| std::time::Duration::from_millis(ms.clamp(16, 1000)))
            });
            if delay.is_none() {
                animations_active = false;
            }
            delay
        } else {
            None
        };
        let anim_sleep = async {
            if let Some(delay) = anim_delay {
                corvid_async::time::sleep(delay).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let hold_deadline = workspace
            .active_pane()
            .and_then(|pane| pane.screen.render_hold_deadline());
        let hold_sleep = async {
            if let Some(deadline) = hold_deadline {
                let delay = deadline.saturating_duration_since(std::time::Instant::now());
                corvid_async::time::sleep(delay).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let next_pty_event = async {
            if let Some(ev) = deferred_event.take() {
                Some(ev)
            } else {
                events_rx.recv().await
            }
        };
        corvid_async::select! {
            _ = anim_sleep => {
                if let Some(pane) = workspace.active_pane_mut() {
                    let now_ms = anim_epoch.elapsed().as_millis() as u64;
                    let _ = pane.screen.tick_kitty_animations(now_ms);
                    if !pane.screen.is_render_held(std::time::Instant::now()) {
                        workspace.publish_active_screen(shared);
                    }
                }
            },
            _ = hold_sleep => {
                if workspace
                    .active_pane_mut()
                    .is_some_and(|pane| !pane.screen.is_render_held(std::time::Instant::now()))
                {
                    workspace.publish_active_screen(shared);
                }
            },
            event = next_pty_event => match event {
                Some(PtyEvent::Output(pane_id, mut bytes)) => {
                    for _ in 0..32 {
                        match events_rx.try_recv() {
                            Ok(PtyEvent::Output(next_id, next_bytes)) if next_id == pane_id => {
                                bytes.extend_from_slice(&next_bytes);
                            }
                            Ok(other) => {
                                deferred_event = Some(other);
                                break;
                            }
                            Err(_) => break,
                        }
                    }
                    let is_active = pane_id == workspace.selected.pane_id;
                    let mut metadata_changed = false;
                    let mut screen_update = None;
                    let mut clipboard = None;
                    let mut notifications = Vec::new();
                    let mut dnd_requests = Vec::new();
                    if let Some(pane) = workspace.panes.get_mut(&pane_id) {
                        let prev_title = pane.title.clone();
                        let prev_status = pane.screen.program_status();
                        let prev_dir = pane.screen.reported_directory();
                        let prev_ctx = pane.screen.execution_context();
                        let prev_vars = pane.screen.user_vars();

                        let replies = pane.screen.process(&bytes)?;
                        if !replies.is_empty() {
                            pane.write_bytes(replies);
                        }
                        clipboard = pane.screen.take_clipboard();
                        notifications = pane.screen.take_notifications();
                        dnd_requests = pane.screen.take_dnd_requests();
                        let title = corvid_core::layout::clean_title(pane.screen.title());
                        let title = title.trim();
                        if !title.is_empty() {
                            pane.title = title.to_owned();
                        }
                        metadata_changed = pane.title != prev_title
                            || pane.screen.program_status() != prev_status
                            || pane.screen.reported_directory() != prev_dir
                            || pane.screen.execution_context() != prev_ctx
                            || pane.screen.user_vars() != prev_vars;
                        if is_active
                            && pane
                                .screen
                                .image_placements()
                                .is_ok_and(|placements| !placements.is_empty())
                        {
                            animations_active = true;
                        }
                        if !is_active
                            && !pane.screen.is_render_held(std::time::Instant::now())
                            && let Ok(snap) = pane.screen.snapshot()
                        {
                            screen_update = Some(Arc::new(snap.into_screen()));
                        }
                    }
                    if is_active {
                        if let Some(text) = clipboard {
                            shared.publish_clipboard(text);
                        }
                        for notification in notifications {
                            shared.publish_notification(notification);
                        }
                        for mut req in dnd_requests {
                            req.pane_id = pane_id.clone();
                            shared.publish_dnd_request(req);
                        }
                        if metadata_changed {
                            shared.update_inventory(workspace.inventory(), Vec::new());
                        }
                        if workspace
                            .active_pane_mut()
                            .is_some_and(|pane| !pane.screen.is_render_held(std::time::Instant::now()))
                        {
                            workspace.publish_active_screen(shared);
                        }
                    } else {
                        if metadata_changed {
                            shared.update_inventory(workspace.inventory(), Vec::new());
                        }
                        if let Some(screen) = screen_update {
                            shared.publish_pane_preview(pane_id, screen);
                        }
                    }
                }
                Some(PtyEvent::Exited(pane_id)) => {
                    let prev_selected = workspace.selected.clone();
                    let (done, removed) = workspace.close_pane(&pane_id);
                    if done {
                        workspace.shutdown();
                        return Ok("Direct terminal closed.".into());
                    }
                    if workspace.selected != prev_selected {
                        workspace.publish_view(shared, true);
                    } else if !removed.is_empty() {
                        shared.update_inventory(workspace.inventory(), removed);
                    }
                }
                None => {
                    workspace.shutdown();
                    return Ok("Direct terminal closed.".into());
                }
            },
            action = actions.recv() => match action {
                Some(action) => {
                    let action = match action {
                        Action::Change { action, .. } => *action,
                        other => other,
                    };
                    match action {
                        Action::Input {
                            view_epoch,
                            bytes,
                            paste,
                            ..
                        } => {
                            if view_epoch == shared.snapshot().view_epoch
                                && let Some(pane) = workspace.active_pane_mut()
                            {
                                let data = corvid_vt::input::format_paste(
                                    bytes,
                                    paste && pane.screen.bracketed_paste(),
                                );
                                pane.write_bytes(data);
                            }
                        }
                        Action::Create(target, _, _) => {
                            workspace.create(target)?;
                            workspace.publish_view(shared, true);
                        }
                        Action::Select(selection, _) => {
                            if let Some(tab) = workspace.tabs.iter().find(|tab| tab.tab_id == selection.tab_id) {
                                let pane_id = if tab.layout.contains(&selection.pane_id) {
                                    selection.pane_id
                                } else {
                                    tab.layout.first_pane().unwrap_or(&workspace.selected.pane_id).to_owned()
                                };
                                let next_selected = ViewSelection {
                                    workspace_id: workspace.workspace_id.clone(),
                                    tab_id: selection.tab_id,
                                    pane_id,
                                };
                                if next_selected != workspace.selected {
                                    workspace.selected = next_selected;
                                    workspace.resize_active(workspace.grid)?;
                                    workspace.publish_view(shared, true);
                                }
                            }
                        }
                        Action::Rename(rename) => {
                            if !rename.pane
                                && let Some((index, tab)) = workspace
                                    .tabs
                                    .iter_mut()
                                    .enumerate()
                                    .find(|(_, tab)| tab.tab_id == workspace.selected.tab_id)
                            {
                                let cleaned = corvid_core::layout::clean_title(&rename.name);
                                let trimmed = cleaned.trim();
                                if trimmed.is_empty() {
                                    tab.manual_name = None;
                                    tab.label = format!("Shell {}", index + 1);
                                } else {
                                    tab.label = trimmed.to_owned();
                                    tab.manual_name = Some(trimmed.to_owned());
                                }
                                shared.update_inventory(workspace.inventory(), Vec::new());
                            }
                        }
                        Action::ReorderTab {
                            view_epoch,
                            command,
                        } => {
                            if view_epoch == shared.snapshot().view_epoch
                                && command.workspace_id == workspace.workspace_id
                                && workspace.reorder_tab(&command.tab_id, command.placement)
                            {
                                shared.update_inventory(workspace.inventory(), Vec::new());
                            }
                        }
                        Action::Close(close) => {
                            let prev_selected = workspace.selected.clone();
                            let (done, removed) = if let Some(pane_id) = close.pane_id.as_deref() {
                                workspace.close_pane(pane_id)
                            } else if let Some(tab_id) = close.tab_id.as_deref() {
                                workspace.close_tab(tab_id)
                            } else {
                                (true, Vec::new())
                            };
                            if done {
                                workspace.shutdown();
                                return Ok("Direct terminal closed.".into());
                            }
                            if workspace.selected != prev_selected {
                                workspace.publish_view(shared, true);
                            } else if !removed.is_empty() {
                                shared.update_inventory(workspace.inventory(), removed);
                            }
                        }
                        Action::ReadHistory(read) => {
                            let pane_id = workspace.selected.pane_id.clone();
                            let result = workspace.panes.get_mut(&pane_id).map_or_else(
                                || Ok(TerminalHistory::default()),
                                |pane| {
                                    let shell_foreground = pane.screen.allows_shell_history();
                                    if read.shell_only && !shell_foreground {
                                        return Ok(TerminalHistory {
                                            shell_foreground: false,
                                            ..Default::default()
                                        });
                                    }
                                    let mut history =
                                        pane.screen.history().map_err(|err| err.to_string())?;
                                    history.shell_foreground = shell_foreground;
                                    Ok(history)
                                },
                            );
                            let _ = read.reply.send(result);
                        }
                        Action::FocusAgent(request) => {
                            let _ = request
                                .result
                                .send(Err("Agent focus is unavailable in Direct mode.".into()));
                        }
                        Action::UpdateTerminalColors(colors) => {
                            workspace.terminal_colors = Some(colors.clone());
                            for pane in workspace.panes.values_mut() {
                                if let Ok(replies) = pane.screen.set_colors(&colors)
                                    && !replies.is_empty()
                                {
                                    pane.write_bytes(replies);
                                }
                            }
                            workspace.publish_active_screen(shared);
                        }
                        Action::Change { .. }
                        | Action::DisconnectOthers(_)
                        | Action::OpenPluginSurface { .. }
                        | Action::CommitNavigation
                        | Action::RestartTerminal(_)
                        | Action::UpgradeDaemon => {}
                    }
                }
                None => {
                    workspace.shutdown();
                    return Ok("Direct terminal closed.".into());
                }
            },
            Ok(()) = sizes.changed() => {
                let (_, _, grid) = *sizes.borrow_and_update();
                workspace.resize_active(grid)?;
                workspace.publish_active_screen(shared);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_client::SshAlias;

    #[test]
    fn destination_direct_mode_helpers_round_trip() {
        assert!(!Destination::Local.is_direct());
        assert!(Destination::DirectLocal.is_direct());
        assert_eq!(Destination::DirectLocal.remote_host_label(), None);
        assert_eq!(
            Destination::Local.with_daemon_mode(false),
            Destination::DirectLocal
        );
        assert_eq!(
            Destination::DirectLocal.with_daemon_mode(true),
            Destination::Local
        );

        let alias = SshAlias::new("build".into()).unwrap();
        let ssh = Destination::Ssh(alias.clone());
        let direct_ssh = Destination::DirectSsh(alias);
        assert!(!ssh.is_direct());
        assert!(direct_ssh.is_direct());
        assert!(direct_ssh.remote().is_none());
        assert_eq!(direct_ssh.remote_host_label().as_deref(), Some("build"));
        assert_eq!(ssh.with_daemon_mode(false), direct_ssh);
        assert_eq!(direct_ssh.with_daemon_mode(true), ssh);

        #[cfg(windows)]
        {
            let distro = corvid_client::WslDistribution::new("Ubuntu".into()).unwrap();
            let wsl = Destination::Wsl(distro.clone());
            let direct_wsl = Destination::DirectWsl(distro);
            assert!(!wsl.is_direct());
            assert!(direct_wsl.is_direct());
            assert!(direct_wsl.remote().is_none());
            assert_eq!(direct_wsl.remote_host_label().as_deref(), Some("Ubuntu"));
            assert_eq!(wsl.with_daemon_mode(false), direct_wsl);
            assert_eq!(direct_wsl.with_daemon_mode(true), wsl);
        }
    }

    #[cfg(windows)]
    #[test]
    fn direct_wsl_build_command_sets_distribution_and_cd() {
        let distro = corvid_client::WslDistribution::new("Ubuntu".into()).unwrap();
        let dest = Destination::DirectWsl(distro);

        let default_cmd = build_command(&dest, None).unwrap();
        let default_argv: Vec<String> = default_cmd
            .get_argv()
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            default_argv,
            vec!["wsl.exe", "--distribution", "Ubuntu", "--cd", "~"]
        );

        let dir_cmd = build_command(&dest, Some("/tmp")).unwrap();
        let dir_argv: Vec<String> = dir_cmd
            .get_argv()
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            dir_argv,
            vec!["wsl.exe", "--distribution", "Ubuntu", "--cd", "/tmp"]
        );
    }

    #[compio::test]
    async fn direct_local_session_runs_shell_tabs_and_splits_without_daemon() {
        let (session, _job, _prompts, _activations) = super::super::Session::start(
            Destination::DirectLocal,
            std::env::temp_dir(),
            corvid_client::view_state::ViewStore::new(std::env::temp_dir()),
            AttachTarget::Direct {
                workspace_id: None,
                label: Some("Direct Test".into()),
                directory: None,
            },
            true,
            super::super::ParkedConnections::default(),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !session.ui().connected && std::time::Instant::now() < deadline {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(session.ui().connected);
        assert!(session.ui().direct_mode);
        assert!(session.ui().message.is_empty());

        let initial_tabs = session.ui().inventory.as_ref().unwrap().workspaces[0]
            .tabs
            .len();
        assert_eq!(initial_tabs, 1);

        session.create(Target::TabLabel("Second".into()));
        let tab_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session
            .ui()
            .inventory
            .as_ref()
            .is_none_or(|inv| inv.workspaces[0].tabs.len() < 2)
            && std::time::Instant::now() < tab_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            session.ui().inventory.as_ref().unwrap().workspaces[0]
                .tabs
                .len(),
            2
        );

        session.create(Target::SplitAxis(SplitAxis::Horizontal as i32));
        let split_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session
            .ui()
            .inventory
            .as_ref()
            .is_none_or(|inv| inv.terminals.len() < 3)
            && std::time::Instant::now() < split_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(session.ui().inventory.as_ref().unwrap().terminals.len(), 3);

        let active_pane = session.ui().selected.as_ref().unwrap().pane_id.clone();
        let prompt_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < prompt_deadline {
            if let Some(screen) = session.screen_snapshot(&active_pane)
                && !screen.contents().trim().is_empty()
            {
                break;
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        #[cfg(windows)]
        let marker_cmd = b"echo DIRECT-OK-123\r\n".to_vec();
        #[cfg(not(windows))]
        let marker_cmd = b"printf 'DIRECT-OK-123\\n'\n".to_vec();
        assert!(session.send(&active_pane, marker_cmd.clone(), false));
        let start = std::time::Instant::now();
        let text_deadline = start + std::time::Duration::from_secs(10);
        let mut resent = false;
        let mut saw_marker = false;
        while std::time::Instant::now() < text_deadline {
            if let Some(screen) = session.screen_snapshot(&active_pane)
                && screen.contents().contains("DIRECT-OK-123")
            {
                saw_marker = true;
                break;
            }
            if !resent && start.elapsed() >= std::time::Duration::from_secs(2) {
                resent = true;
                let _ = session.send(&active_pane, marker_cmd.clone(), false);
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(saw_marker, "expected direct PTY output on screen");
    }

    #[test]
    fn direct_screen_handles_queries_reflow_and_scrollback_history() {
        let viewport = Viewport::new(10, 3).unwrap();
        let mut screen = TerminalScreen::new(viewport).unwrap();

        assert_eq!(screen.process(b"\x1b[c").unwrap(), b"\x1b[?6c");
        assert_eq!(screen.process(b"\x1b[5n").unwrap(), b"\x1b[0n");
        screen.process(b"\x1b[3;5H\x1b[").unwrap();
        assert_eq!(screen.process(b"6n").unwrap(), b"\x1b[3;5R");

        screen
            .process(b"\x1b[2J\x1b[Habcdefghijkl\r\nsecond")
            .unwrap();
        screen.resize(Viewport::new(20, 4).unwrap()).unwrap();
        let history = screen.history().unwrap();
        assert!(history.lines.iter().any(|line| line == "abcdefghijkl"));
    }

    #[compio::test]
    async fn direct_session_preserves_requested_workspace_id_and_stops_cleanly() {
        let requested_id = "direct-workspace-123".to_owned();
        let (session, mut job, _prompts, _activations) = super::super::Session::start(
            Destination::DirectLocal,
            std::env::temp_dir(),
            corvid_client::view_state::ViewStore::new(std::env::temp_dir()),
            AttachTarget::Direct {
                workspace_id: Some(requested_id.clone()),
                label: Some("Direct Preserved".into()),
                directory: None,
            },
            true,
            super::super::ParkedConnections::default(),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !session.ui().connected && std::time::Instant::now() < deadline {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let ui = session.ui();
        assert!(ui.connected);
        assert_eq!(
            ui.selected
                .as_ref()
                .map(|selected| selected.workspace_id.as_str()),
            Some(requested_id.as_str())
        );
        assert_eq!(
            ui.inventory
                .as_ref()
                .and_then(|inv| inv.workspaces.first())
                .map(|ws| ws.workspace_id.as_str()),
            Some(requested_id.as_str())
        );

        job.stop(false);
        let stop_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !job.finished() && std::time::Instant::now() < stop_deadline {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(job.finished());
        job.join();

        let ui = session.ui();
        assert!(!ui.connected);
        assert!(ui.closed_view);
    }

    #[cfg(not(windows))]
    #[compio::test]
    async fn direct_output_preserves_view_epoch_and_mouse_drag_route() {
        use super::super::{MouseAction, MouseButtonCode, MouseEventReport, WheelTarget};
        use corvid_protocol::wire::MouseTrackingMode;

        let (session, _job, _prompts, _activations) = super::super::Session::start(
            Destination::DirectLocal,
            std::env::temp_dir(),
            corvid_client::view_state::ViewStore::new(std::env::temp_dir()),
            AttachTarget::Direct {
                workspace_id: None,
                label: Some("Direct Mouse".into()),
                directory: None,
            },
            true,
            super::super::ParkedConnections::default(),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !session.ui().connected && std::time::Instant::now() < deadline {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(session.ui().connected);
        let active_pane = session.ui().selected.as_ref().unwrap().pane_id.clone();

        let prompt_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < prompt_deadline {
            if let Some(screen) = session.screen_snapshot(&active_pane)
                && !screen.contents().trim().is_empty()
            {
                break;
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        assert!(session.send(
            &active_pane,
            b"printf '\\033[?1002h\\033[?1006h'\n".to_vec(),
            false,
        ));
        let tracking_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut route = None;
        while std::time::Instant::now() < tracking_deadline {
            if let Some((epoch, MouseTrackingMode::Button)) = session.mouse_tracking(&active_pane)
                && let Some(target @ (target_epoch, WheelTarget::Mouse(_))) =
                    session.wheel_target(&active_pane)
                && target_epoch == epoch
            {
                route = Some(target);
                break;
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let route = route.expect("expected button mouse tracking route");

        assert!(session.send(
            &active_pane,
            b"printf 'DRAG-KEEP-EPOCH\\n'\n".to_vec(),
            false,
        ));
        let output_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut saw_marker = false;
        while std::time::Instant::now() < output_deadline {
            if let Some(screen) = session.screen_snapshot(&active_pane)
                && screen.contents().contains("DRAG-KEEP-EPOCH")
            {
                saw_marker = true;
                break;
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(saw_marker, "expected PTY output after enabling mouse mode");

        assert_eq!(
            session.wheel_target(&active_pane).map(|(epoch, _)| epoch),
            Some(route.0),
            "PTY output must not bump view_epoch"
        );
        assert!(session.send_mouse(
            &active_pane,
            route,
            MouseEventReport {
                button: MouseButtonCode::Left,
                action: MouseAction::Drag,
                cell: (1, 1),
                pixel: None,
                modifiers: 0,
            },
        ));

        session.create(Target::TabLabel("Second".into()));
        let tab_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session
            .ui()
            .selected
            .as_ref()
            .is_none_or(|selected| selected.pane_id == active_pane)
            && std::time::Instant::now() < tab_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let new_pane = session.ui().selected.as_ref().unwrap().pane_id.clone();
        assert_ne!(new_pane, active_pane);
        let new_epoch = session
            .wheel_target(&new_pane)
            .expect("expected wheel target on new tab")
            .0;
        assert!(
            new_epoch > route.0,
            "switching to a newly created tab must increment view_epoch"
        );
    }

    #[cfg(not(windows))]
    #[compio::test]
    async fn direct_session_forwards_clipboard_and_notifications() {
        let (session, _job, _prompts, _activations) = super::super::Session::start(
            Destination::DirectLocal,
            std::env::temp_dir(),
            corvid_client::view_state::ViewStore::new(std::env::temp_dir()),
            AttachTarget::Direct {
                workspace_id: None,
                label: Some("Direct Sideband".into()),
                directory: None,
            },
            true,
            super::super::ParkedConnections::default(),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !session.ui().connected && std::time::Instant::now() < deadline {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let active_pane = session.ui().selected.as_ref().unwrap().pane_id.clone();

        let prompt_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < prompt_deadline {
            if let Some(screen) = session.screen_snapshot(&active_pane)
                && !screen.contents().trim().is_empty()
            {
                break;
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        assert!(session.send(
            &active_pane,
            b"printf '\\033]52;c;aGVsbG8=\\007\\033]9;direct notify\\007'\n".to_vec(),
            false,
        ));
        let wait_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut clipboard = None;
        let mut notification = None;
        while std::time::Instant::now() < wait_deadline {
            if clipboard.is_none() {
                clipboard = session.take_clipboard(&active_pane);
            }
            if notification.is_none() {
                notification = session.take_notification(&active_pane);
            }
            if clipboard.is_some() && notification.is_some() {
                break;
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(clipboard.as_deref(), Some("hello"));
        assert_eq!(
            notification.map(|n| n.title),
            Some("direct notify".to_owned())
        );
    }

    #[compio::test]
    async fn direct_session_reorders_tabs_without_bumping_view_epoch() {
        let (session, _job, _prompts, _activations) = super::super::Session::start(
            Destination::DirectLocal,
            std::env::temp_dir(),
            corvid_client::view_state::ViewStore::new(std::env::temp_dir()),
            AttachTarget::Direct {
                workspace_id: None,
                label: Some("Direct Reorder".into()),
                directory: None,
            },
            true,
            super::super::ParkedConnections::default(),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !session.ui().connected && std::time::Instant::now() < deadline {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        session.create(Target::TabLabel("Second".into()));
        let tab_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session
            .ui()
            .inventory
            .as_ref()
            .is_none_or(|inv| inv.workspaces[0].tabs.len() < 2)
            && std::time::Instant::now() < tab_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        let inv = session.ui().inventory.as_ref().unwrap().clone();
        let workspace_id = inv.workspaces[0].workspace_id.clone();
        let first_tab_id = inv.workspaces[0].tabs[0].tab_id.clone();
        let second_tab_id = inv.workspaces[0].tabs[1].tab_id.clone();
        let reorder_view = session
            .tab_reorder_view()
            .expect("direct mode should support tab reordering");
        let epoch_before = reorder_view.view_epoch;

        session.reorder_tab(
            &reorder_view,
            workspace_id,
            second_tab_id.clone(),
            Placement::Step(TabStep::Left as i32),
        );
        let reorder_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut reordered = false;
        while std::time::Instant::now() < reorder_deadline {
            if let Some(inv) = session.ui().inventory.as_ref()
                && inv.workspaces[0].tabs[0].tab_id == second_tab_id
                && inv.workspaces[0].tabs[1].tab_id == first_tab_id
            {
                reordered = true;
                break;
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(reordered, "expected second tab to move before first tab");
        assert_eq!(
            session.tab_reorder_view().unwrap().view_epoch,
            epoch_before,
            "reordering tabs must not bump view_epoch"
        );
    }

    #[cfg(not(windows))]
    #[compio::test]
    async fn direct_session_wraps_bracketed_paste_and_checks_epoch() {
        let (session, _job, _prompts, _activations) = super::super::Session::start(
            Destination::DirectLocal,
            std::env::temp_dir(),
            corvid_client::view_state::ViewStore::new(std::env::temp_dir()),
            AttachTarget::Direct {
                workspace_id: None,
                label: Some("Direct Paste".into()),
                directory: None,
            },
            true,
            super::super::ParkedConnections::default(),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !session.ui().connected && std::time::Instant::now() < deadline {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let active_pane = session.ui().selected.as_ref().unwrap().pane_id.clone();

        let prompt_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < prompt_deadline {
            if let Some(screen) = session.screen_snapshot(&active_pane)
                && !screen.contents().trim().is_empty()
            {
                break;
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        assert!(session.send(
            &active_pane,
            b"printf '\\033[?2004h'; sh -c 'stty -echo raw; printf \"PASTE-%s\\n\" READY; dd bs=1 count=17 2>/dev/null | od -An -tx1; stty sane'\n".to_vec(),
            false,
        ));
        let ready_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut ready = false;
        while std::time::Instant::now() < ready_deadline {
            if let Some(screen) = session.screen_snapshot(&active_pane)
                && screen.contents().contains("PASTE-READY")
            {
                ready = true;
                break;
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(ready, "expected paste reader to become ready");

        assert!(session.send(&active_pane, b"hello".to_vec(), true));
        let paste_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut saw_bracketed = false;
        while std::time::Instant::now() < paste_deadline {
            if let Some(screen) = session.screen_snapshot(&active_pane) {
                let compact: String = screen.contents().split_whitespace().collect();
                if compact.contains("1b5b3230307e68656c6c6f1b5b3230317e") {
                    saw_bracketed = true;
                    break;
                }
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            saw_bracketed,
            "expected pasted bytes to be wrapped with bracketed paste markers"
        );
    }

    #[cfg(not(windows))]
    #[compio::test]
    async fn direct_session_flushes_stalled_synchronized_output_after_hold_timeout() {
        let (session, _job, _prompts, _activations) = super::super::Session::start(
            Destination::DirectLocal,
            std::env::temp_dir(),
            corvid_client::view_state::ViewStore::new(std::env::temp_dir()),
            AttachTarget::Direct {
                workspace_id: None,
                label: Some("Direct Sync".into()),
                directory: None,
            },
            true,
            super::super::ParkedConnections::default(),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !session.ui().connected && std::time::Instant::now() < deadline {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let active_pane = session.ui().selected.as_ref().unwrap().pane_id.clone();

        let prompt_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < prompt_deadline {
            if let Some(screen) = session.screen_snapshot(&active_pane)
                && !screen.contents().trim().is_empty()
            {
                break;
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        assert!(session.send(
            &active_pane,
            b"printf '\\033[?2026hSTALLED-SYNC\\n'\n".to_vec(),
            false,
        ));
        let flush_deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        let mut flushed = false;
        while std::time::Instant::now() < flush_deadline {
            if let Some(screen) = session.screen_snapshot(&active_pane)
                && screen.contents().contains("STALLED-SYNC")
            {
                flushed = true;
                break;
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            flushed,
            "expected stalled synchronized output to flush after hold timeout"
        );
    }

    #[compio::test]
    async fn direct_session_resizes_switched_tab_to_latest_grid() {
        let (session, _job, _prompts, _activations) = super::super::Session::start(
            Destination::DirectLocal,
            std::env::temp_dir(),
            corvid_client::view_state::ViewStore::new(std::env::temp_dir()),
            AttachTarget::Direct {
                workspace_id: None,
                label: Some("Direct Resize".into()),
                directory: None,
            },
            true,
            super::super::ParkedConnections::default(),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !session.ui().connected && std::time::Instant::now() < deadline {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let first_sel = session.ui().selected.clone().unwrap();

        session.create(Target::TabLabel("Second".into()));
        let tab_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session
            .ui()
            .selected
            .as_ref()
            .is_none_or(|sel| sel.tab_id == first_sel.tab_id)
            && std::time::Instant::now() < tab_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let second_sel = session.ui().selected.clone().unwrap();

        let target_grid = Grid::with_cell_size(30, 100, 9, 18);
        session.resize(&second_sel.pane_id, target_grid);
        let resize_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session
            .screen_snapshot(&second_sel.pane_id)
            .is_none_or(|screen| {
                let (rows, cols) = screen.size();
                (rows.get(), cols.get()) != (30, 100)
            })
            && std::time::Instant::now() < resize_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        session.select(first_sel.clone(), false);
        let switch_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut first_resized = false;
        while std::time::Instant::now() < switch_deadline {
            if session.ui().selected.as_ref() == Some(&first_sel)
                && let Some(screen) = session.screen_snapshot(&first_sel.pane_id)
            {
                let (rows, cols) = screen.size();
                if (rows.get(), cols.get()) == (30, 100) {
                    first_resized = true;
                    break;
                }
            }
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            first_resized,
            "expected switching back to tab 1 to resize it to (30, 100)"
        );
    }

    #[test]
    fn direct_workspace_inherits_terminal_colors_in_new_tabs() {
        let (tx, _rx) = mpsc::channel(64);
        let grid = Grid::new(24, 80);
        let mut workspace = DirectWorkspace::new(
            Destination::DirectLocal,
            &AttachTarget::Direct {
                workspace_id: None,
                label: Some("Direct Colors".into()),
                directory: None,
            },
            grid,
            tx,
        )
        .unwrap();

        let colors = corvid_protocol::wire::TerminalColors {
            foreground_rgb: Some(0x0011_2233),
            background_rgb: Some(0x0044_5566),
            ..Default::default()
        };
        workspace.terminal_colors = Some(colors.clone());
        for pane in workspace.panes.values_mut() {
            pane.screen.set_colors(&colors).unwrap();
        }

        workspace.create(Target::TabLabel("Second".into())).unwrap();
        let reply = workspace
            .active_pane_mut()
            .unwrap()
            .screen
            .process(b"\x1b]10;?\x07")
            .unwrap();
        assert_eq!(reply, b"\x1b]10;rgb:1111/2222/3333\x07");
    }

    #[compio::test]
    async fn direct_session_splits_explicit_target_pane() {
        let (session, _job, _prompts, _activations) = super::super::Session::start(
            Destination::DirectLocal,
            std::env::temp_dir(),
            corvid_client::view_state::ViewStore::new(std::env::temp_dir()),
            AttachTarget::Direct {
                workspace_id: None,
                label: Some("Direct Split Target".into()),
                directory: None,
            },
            true,
            super::super::ParkedConnections::default(),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !session.ui().connected && std::time::Instant::now() < deadline {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let pane_a = session.ui().selected.as_ref().unwrap().pane_id.clone();

        session.create(Target::SplitAxis(SplitAxis::Horizontal as i32));
        let split_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session
            .ui()
            .inventory
            .as_ref()
            .is_none_or(|inv| inv.terminals.len() < 2)
            && std::time::Instant::now() < split_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let pane_b = session.ui().selected.as_ref().unwrap().pane_id.clone();
        assert_ne!(pane_a, pane_b);

        session.create(Target::SplitPane(corvid_protocol::wire::SplitPane {
            pane_id: pane_a.clone(),
            axis: SplitAxis::Vertical as i32,
        }));
        let split2_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session
            .ui()
            .inventory
            .as_ref()
            .is_none_or(|inv| inv.terminals.len() < 3)
            && std::time::Instant::now() < split2_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let inv = session.ui().inventory.as_ref().unwrap().clone();
        assert_eq!(inv.workspaces[0].tabs.len(), 1);
        assert_eq!(inv.terminals.len(), 3);
        let pane_c = session.ui().selected.as_ref().unwrap().pane_id.clone();
        assert_ne!(pane_c, pane_a);
        assert_ne!(pane_c, pane_b);
    }

    #[compio::test]
    async fn direct_session_renames_and_resets_tab_name_without_bumping_epoch() {
        let (session, _job, _prompts, _activations) = super::super::Session::start(
            Destination::DirectLocal,
            std::env::temp_dir(),
            corvid_client::view_state::ViewStore::new(std::env::temp_dir()),
            AttachTarget::Direct {
                workspace_id: None,
                label: Some("Direct Rename".into()),
                directory: None,
            },
            true,
            super::super::ParkedConnections::default(),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !session.ui().connected && std::time::Instant::now() < deadline {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let epoch_before = session.tab_reorder_view().unwrap().view_epoch;

        session.rename_tab("Custom".into(), session.view_revision());
        let rename_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session
            .ui()
            .inventory
            .as_ref()
            .is_none_or(|inv| inv.workspaces[0].tabs[0].manual_name.as_deref() != Some("Custom"))
            && std::time::Instant::now() < rename_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            session.ui().inventory.as_ref().unwrap().workspaces[0].tabs[0].label,
            "Custom"
        );

        session.rename_tab("   ".into(), session.view_revision());
        let reset_deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while session
            .ui()
            .inventory
            .as_ref()
            .is_none_or(|inv| inv.workspaces[0].tabs[0].manual_name.is_some())
            && std::time::Instant::now() < reset_deadline
        {
            corvid_async::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let ui = session.ui();
        let tab = &ui.inventory.as_ref().unwrap().workspaces[0].tabs[0];
        assert_eq!(tab.manual_name, None);
        assert_eq!(tab.label, "Shell 1");
        assert_eq!(session.tab_reorder_view().unwrap().view_epoch, epoch_before);
    }
}
