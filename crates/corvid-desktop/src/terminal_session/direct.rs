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
use corvid_protocol::wire::{
    LayoutNodeState, SplitAxis, SplitState, TabState, TerminalHistory, TerminalState,
    ViewSelection, WorkspaceState,
};
use corvid_vt::TerminalScreen;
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
    writer: Box<dyn Write + Send>,
    child: Box<dyn Child + Send + Sync>,
    screen: TerminalScreen,
    grid: Grid,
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
    events_tx: mpsc::UnboundedSender<PtyEvent>,
    grid: Grid,
}

impl DirectWorkspace {
    fn new(
        destination: Destination,
        target: &AttachTarget,
        grid: Grid,
        events_tx: mpsc::UnboundedSender<PtyEvent>,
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
        let pair = pty.openpty(PtySize {
            rows: grid.rows.get(),
            cols: grid.cols.get(),
            pixel_width: 0,
            pixel_height: 0,
        })?;
        let mut reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;
        let id = pane_id.to_owned();
        let tx = self.events_tx.clone();
        std::thread::Builder::new()
            .name("corvid-direct-pty".into())
            .spawn(move || {
                let mut buffer = [0u8; 8192];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) | Err(_) => {
                            let _ = tx.send(PtyEvent::Exited(id));
                            break;
                        }
                        Ok(n) => {
                            if tx
                                .send(PtyEvent::Output(id.clone(), buffer[..n].to_vec()))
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
        screen.set_kitty_graphics_enabled(true)?;
        Ok(DirectPane {
            pane_id: pane_id.to_owned(),
            terminal_id: Uuid::new_v4().to_string(),
            title,
            master: pair.master,
            writer,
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
        pane.master.resize(PtySize {
            rows: grid.rows.get(),
            cols: grid.cols.get(),
            pixel_width: 0,
            pixel_height: 0,
        })?;
        let viewport = Viewport::new(grid.cols.get(), grid.rows.get())?;
        let replies =
            pane.screen
                .resize_with_cell_size(viewport, grid.cell_width_px, grid.cell_height_px)?;
        if !replies.is_empty() {
            let _ = pane.writer.write_all(&replies);
            let _ = pane.writer.flush();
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
                let label = if label.trim().is_empty() {
                    format!("Shell {}", self.tabs.len() + 1)
                } else {
                    label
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
                let axis = match SplitAxis::try_from(raw_axis) {
                    Ok(SplitAxis::Horizontal) => SplitAxis::Horizontal,
                    Ok(SplitAxis::Vertical) => SplitAxis::Vertical,
                    _ => SplitAxis::Horizontal,
                };
                let new_pane_id = Uuid::new_v4().to_string();
                let pane = self.spawn_pane(&new_pane_id, self.grid)?;
                let target_pane = self.selected.pane_id.clone();
                let target_tab = self.selected.tab_id.clone();
                if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.tab_id == target_tab)
                    && tab
                        .layout
                        .split_pane(&target_pane, axis, new_pane_id.clone())
                {
                    self.panes.insert(new_pane_id.clone(), pane);
                    self.selected.pane_id = new_pane_id;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn close_pane(&mut self, pane_id: &str) -> bool {
        if let Some(mut pane) = self.panes.remove(pane_id) {
            let _ = pane.child.kill();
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
            return true;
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
        false
    }

    fn close_tab(&mut self, tab_id: &str) -> bool {
        let Some(pos) = self.tabs.iter().position(|tab| tab.tab_id == tab_id) else {
            return self.tabs.is_empty();
        };
        let tab = self.tabs.remove(pos);
        let doomed: Vec<String> = self
            .panes
            .keys()
            .filter(|id| tab.layout.contains(id))
            .cloned()
            .collect();
        for id in doomed {
            if let Some(mut pane) = self.panes.remove(&id) {
                let _ = pane.child.kill();
            }
        }
        if self.tabs.is_empty() {
            return true;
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
        false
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
        })
    }

    fn publish(&self, shared: &Arc<Shared>, active_screen_ready: bool) {
        let inventory = self.inventory();
        let selected = self.selected.clone();
        let active = self.active_pane();
        let terminal_id = active.map(|pane| pane.terminal_id.clone());
        let meta = active.map_or_else(corvid_protocol::TerminalFrameMeta::default, |pane| {
            pane.screen.frame_meta()
        });
        if let Some(pane) = active {
            for placement in &meta.image_placements {
                if !shared.has_cached_image(
                    &selected.pane_id,
                    placement.image_id,
                    placement.image_generation,
                ) && let Ok(Some(encoded)) = pane.screen.encode_image_png(placement.image_id)
                {
                    shared.cache_png_image(
                        &selected.pane_id,
                        placement.image_id,
                        encoded.generation,
                        &encoded.png_bytes,
                    );
                }
            }
        }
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
        let pane_order: VecDeque<String> = self.panes.keys().cloned().collect();
        let message = match &self.destination {
            Destination::DirectSsh(alias) => format!("Direct SSH · {}", alias.as_str()),
            #[cfg(windows)]
            Destination::DirectWsl(distribution) => {
                format!("Direct WSL · {}", distribution.as_str())
            }
            _ => "Direct local terminal".to_owned(),
        };

        shared.edit(move |state: &mut Snapshot| {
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
            ui.split_target_supported = true;
            ui.restore_supported = false;
            ui.session_clients_supported = false;
            ui.daemon_upgrade_available = None;
            ui.message = message;

            state.pane_screens = Arc::new(pane_screens);
            state.pane_order = pane_order;
            state.active_screen_ready = active_screen_ready;
            state.meta = meta;
            state.view_epoch = state.view_epoch.wrapping_add(1);
            super::Changed::View
        });
    }
}

impl Drop for DirectWorkspace {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn build_command(destination: &Destination, directory: Option<&str>) -> Result<CommandBuilder> {
    let mut command = match destination {
        Destination::DirectLocal => {
            #[cfg(windows)]
            let shell = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_owned());
            #[cfg(not(windows))]
            let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_owned());
            let mut cmd = CommandBuilder::new(shell);
            if let Some(dir) = directory
                && Path::new(dir).is_dir()
            {
                cmd.cwd(dir);
            }
            cmd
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
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let mut workspace = DirectWorkspace::new(destination, &target, initial_grid, events_tx)?;
    workspace.publish(shared, true);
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
        corvid_async::select! {
            _ = anim_sleep => {
                if let Some(pane) = workspace.active_pane_mut() {
                    let now_ms = anim_epoch.elapsed().as_millis() as u64;
                    let _ = pane.screen.tick_kitty_animations(now_ms);
                    if !pane.screen.is_render_held(std::time::Instant::now()) {
                        workspace.publish(shared, true);
                    }
                }
            },
            event = events_rx.recv() => match event {
                Some(PtyEvent::Output(pane_id, bytes)) => {
                    if let Some(pane) = workspace.panes.get_mut(&pane_id) {
                        let replies = pane.screen.process(&bytes)?;
                        if !replies.is_empty() {
                            let _ = pane.writer.write_all(&replies);
                            let _ = pane.writer.flush();
                        }
                        let dnd_requests = pane.screen.take_dnd_requests();
                        if !dnd_requests.is_empty() {
                            let view_epoch = shared.snapshot().view_epoch;
                            for mut req in dnd_requests {
                                req.pane_id = pane_id.clone();
                                shared.dnd_requests.send_replace(Some((view_epoch, req)));
                            }
                        }
                        let title = pane.screen.title().trim();
                        if !title.is_empty() {
                            pane.title = title.to_owned();
                        }
                        if pane
                            .screen
                            .image_placements()
                            .is_ok_and(|placements| !placements.is_empty())
                        {
                            animations_active = true;
                        }
                        if !pane.screen.is_render_held(std::time::Instant::now()) {
                            workspace.publish(shared, true);
                        }
                    }
                }
                Some(PtyEvent::Exited(pane_id)) => {
                    if workspace.close_pane(&pane_id) {
                        workspace.shutdown();
                        return Ok("Direct terminal closed.".into());
                    }
                    workspace.publish(shared, true);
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
                        Action::Input { bytes, .. } => {
                            if let Some(pane) = workspace.active_pane_mut() {
                                let _ = pane.writer.write_all(&bytes);
                                let _ = pane.writer.flush();
                            }
                        }
                        Action::Create(target, _) => {
                            workspace.create(target)?;
                            workspace.publish(shared, true);
                        }
                        Action::Select(selection, _) => {
                            if let Some(tab) = workspace.tabs.iter().find(|tab| tab.tab_id == selection.tab_id) {
                                let pane_id = if tab.layout.contains(&selection.pane_id) {
                                    selection.pane_id
                                } else {
                                    tab.layout.first_pane().unwrap_or(&workspace.selected.pane_id).to_owned()
                                };
                                workspace.selected = ViewSelection {
                                    workspace_id: workspace.workspace_id.clone(),
                                    tab_id: selection.tab_id,
                                    pane_id,
                                };
                                workspace.publish(shared, true);
                            }
                        }
                        Action::Rename(rename) => {
                            if let Some(tab) = workspace
                                .tabs
                                .iter_mut()
                                .find(|tab| tab.tab_id == workspace.selected.tab_id)
                            {
                                tab.label = rename.name.clone();
                                tab.manual_name = Some(rename.name);
                                workspace.publish(shared, true);
                            }
                        }
                        Action::Close(close) => {
                            let done = if let Some(pane_id) = close.pane_id.as_deref() {
                                workspace.close_pane(pane_id)
                            } else if let Some(tab_id) = close.tab_id.as_deref() {
                                workspace.close_tab(tab_id)
                            } else {
                                true
                            };
                            if done {
                                workspace.shutdown();
                                return Ok("Direct terminal closed.".into());
                            }
                            workspace.publish(shared, true);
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
                            for pane in workspace.panes.values_mut() {
                                let _ = pane.screen.set_colors(&colors);
                            }
                            workspace.publish(shared, true);
                        }
                        Action::Change { .. }
                        | Action::ReorderTab { .. }
                        | Action::DisconnectOthers(_)
                        | Action::OpenAgentDeck(_)
                        | Action::CommitNavigation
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
                workspace.publish(shared, true);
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
}
