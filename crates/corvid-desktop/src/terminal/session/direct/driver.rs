use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use anyhow::Result;
use corvid_async::{mpsc, oneshot, watch};
use corvid_protocol::ansi_screen::Screen;
use corvid_protocol::wire::create_view::Target;
use corvid_protocol::wire::reorder_tab::Placement;
use corvid_protocol::wire::{
    SplitAxis, TabState, TerminalHistory, TerminalState, ViewSelection, WorkspaceState,
};
use uuid::Uuid;

use super::super::driver::{DriverCapabilities, DriverExit, DriverSink, SessionDriver};
use super::super::model::{AttachTarget, Destination, Grid, Inventory};
use super::super::state::{Action, Shared, Snapshot, ViewChange};
use super::layout::{DirectLayout, DirectPluginPane, DirectTab, reorder_tabs};
use super::pty::{DirectPane, PtyEvent};

pub(super) struct DirectWorkspace {
    destination: Destination,
    directory: Option<String>,
    workspace_id: String,
    workspace_label: String,
    tabs: Vec<DirectTab>,
    pub(super) panes: HashMap<String, DirectPane>,
    pub(super) plugin_panes: HashMap<String, DirectPluginPane>,
    selected: ViewSelection,
    events_tx: mpsc::Sender<PtyEvent>,
    grid: Grid,
    pub(super) terminal_colors: Option<corvid_protocol::wire::TerminalColors>,
}

impl DirectWorkspace {
    pub(super) fn new(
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
            plugin_panes: HashMap::new(),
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
            auto_name: None,
            auto_name_owner: None,
            layout: DirectLayout::Leaf { pane_id },
        });
        Ok(workspace)
    }

    fn spawn_pane(&self, pane_id: &str, grid: Grid) -> Result<DirectPane> {
        DirectPane::spawn(
            pane_id,
            grid,
            &self.destination,
            self.directory.as_deref(),
            self.terminal_colors.as_ref(),
            &self.events_tx,
        )
    }

    fn active_pane(&self) -> Option<&DirectPane> {
        self.panes.get(&self.selected.pane_id)
    }

    pub(super) fn active_pane_mut(&mut self) -> Option<&mut DirectPane> {
        self.panes.get_mut(&self.selected.pane_id)
    }

    fn resize_active(&mut self, grid: Grid) -> Result<()> {
        self.grid = grid;
        let Some(pane) = self.active_pane_mut() else {
            return Ok(());
        };
        pane.resize(grid)
    }

    pub(super) fn create(&mut self, target: Target, split_before: bool) -> Result<()> {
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
                    auto_name: None,
                    auto_name_owner: None,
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
                self.split_pane(&target_pane, raw_axis, split_before)?;
            }
            Target::SplitPane(split) => {
                self.split_pane(&split.pane_id, split.axis, split_before)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn split_pane(&mut self, target_pane: &str, raw_axis: i32, before: bool) -> Result<()> {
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
            .split_pane_ordered(target_pane, axis, new_pane_id.clone(), before)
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

    pub(super) fn create_plugin_pane(
        &mut self,
        target: Target,
        spec: corvid_protocol::wire::PluginPaneCreate,
    ) -> Result<ViewSelection> {
        anyhow::ensure!(
            corvid_protocol::valid_plugin_pane_create(&spec),
            "invalid plugin pane specification"
        );
        let pane_id = Uuid::new_v4().to_string();
        let entry = DirectPluginPane {
            plugin_id: spec.plugin_id,
            view_kind: spec.view_kind.clone(),
            title: spec.title.unwrap_or_else(|| spec.view_kind.clone()),
            state_json: spec.state_json,
            status_summary: None,
        };
        let selection = match target {
            Target::TabLabel(label) => {
                let tab_id = Uuid::new_v4().to_string();
                let cleaned = corvid_core::layout::clean_title(&label);
                let label = if cleaned.trim().is_empty() {
                    entry.title.clone()
                } else {
                    cleaned.trim().to_owned()
                };
                self.plugin_panes.insert(pane_id.clone(), entry);
                self.tabs.push(DirectTab {
                    tab_id: tab_id.clone(),
                    label,
                    manual_name: None,
                    auto_name: None,
                    auto_name_owner: None,
                    layout: DirectLayout::Leaf {
                        pane_id: pane_id.clone(),
                    },
                });
                ViewSelection {
                    workspace_id: self.workspace_id.clone(),
                    tab_id,
                    pane_id,
                }
            }
            Target::SplitAxis(raw_axis) => {
                let target_pane = self.selected.pane_id.clone();
                self.split_plugin_pane(&target_pane, raw_axis, pane_id, entry)?
            }
            Target::SplitPane(split) => {
                self.split_plugin_pane(&split.pane_id, split.axis, pane_id, entry)?
            }
            Target::OpenPane(_) | Target::WorkspaceLabel(_) | Target::Workspace(_) => {
                anyhow::bail!("unsupported target for plugin pane")
            }
        };
        self.selected = selection.clone();
        Ok(selection)
    }

    fn split_plugin_pane(
        &mut self,
        target_pane: &str,
        raw_axis: i32,
        new_pane_id: String,
        entry: DirectPluginPane,
    ) -> Result<ViewSelection> {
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
            anyhow::bail!("target pane not found in workspace");
        };
        let tab = &mut self.tabs[tab_index];
        anyhow::ensure!(
            tab.layout
                .split_pane(target_pane, axis, new_pane_id.clone()),
            "failed to split target pane"
        );
        let tab_id = tab.tab_id.clone();
        self.plugin_panes.insert(new_pane_id.clone(), entry);
        Ok(ViewSelection {
            workspace_id: self.workspace_id.clone(),
            tab_id,
            pane_id: new_pane_id,
        })
    }

    pub(super) fn update_plugin_pane(
        &mut self,
        update: corvid_protocol::wire::UpdatePluginPane,
    ) -> bool {
        let Some(location) = update.location.as_ref() else {
            return false;
        };
        let Some(entry) = self.plugin_panes.get_mut(&location.pane_id) else {
            return false;
        };
        let mut changed = false;
        if update.clear_title {
            entry.title = entry.view_kind.clone();
            changed = true;
        } else if let Some(title) = update.title
            && corvid_protocol::valid_plugin_pane_title(&title)
        {
            entry.title = title;
            changed = true;
        }
        if update.clear_state_json {
            entry.state_json = None;
            changed = true;
        } else if let Some(state_json) = update.state_json
            && corvid_protocol::valid_plugin_pane_state_json(&state_json)
        {
            entry.state_json = Some(state_json);
            changed = true;
        }
        if update.clear_status_summary {
            entry.status_summary = None;
            changed = true;
        } else if let Some(summary) = update.status_summary
            && corvid_protocol::valid_pane_status_summary(&summary)
        {
            entry.status_summary = Some(summary);
            changed = true;
        }
        changed
    }

    fn close_pane(&mut self, pane_id: &str, reap_exited: bool) -> (bool, Vec<String>) {
        let mut removed = Vec::new();
        if self.plugin_panes.remove(pane_id).is_some() {
            removed.push(pane_id.to_owned());
        }
        if let Some(mut pane) = self.panes.remove(pane_id) {
            if reap_exited {
                pane.reap_exited();
            } else {
                pane.kill();
            }
            removed.push(pane_id.to_owned());
        }
        let mut closed_tab_index = None;
        let mut tab_index = 0;
        while tab_index < self.tabs.len() {
            if self.tabs[tab_index].layout.contains(pane_id) {
                closed_tab_index = Some(tab_index);
                let empty = self.tabs[tab_index].layout.remove_pane(pane_id);
                if empty {
                    self.tabs.remove(tab_index);
                } else if self.tabs[tab_index].auto_name_owner.as_deref() == Some(pane_id) {
                    self.tabs[tab_index].auto_name = None;
                    self.tabs[tab_index].auto_name_owner = None;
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
            let next_idx = closed_tab_index.unwrap_or(0).min(self.tabs.len() - 1);
            let tab = &self.tabs[next_idx];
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
        let plugin_doomed: Vec<String> = self
            .plugin_panes
            .keys()
            .filter(|id| tab.layout.contains(id))
            .cloned()
            .collect();
        for id in &plugin_doomed {
            self.plugin_panes.remove(id);
        }
        let mut doomed: Vec<String> = self
            .panes
            .keys()
            .filter(|id| tab.layout.contains(id))
            .cloned()
            .collect();
        for id in &doomed {
            if let Some(mut pane) = self.panes.remove(id) {
                pane.kill();
            }
        }
        doomed.extend(plugin_doomed);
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
        reorder_tabs(&mut self.tabs, tab_id, placement)
    }

    fn shutdown(&mut self) {
        for (_, mut pane) in self.panes.drain() {
            pane.kill();
        }
    }

    pub(super) fn inventory(&self) -> Arc<Inventory> {
        let mut tabs = Vec::with_capacity(self.tabs.len());
        let mut terminals = Vec::with_capacity(self.panes.len());
        for tab in &self.tabs {
            let mut nodes = Vec::new();
            tab.layout
                .to_wire(&self.panes, &self.plugin_panes, &mut nodes);
            tabs.push(TabState {
                tab_id: tab.tab_id.clone(),
                label: if tab.manual_name.is_none() {
                    tab.auto_name.clone().unwrap_or_else(|| tab.label.clone())
                } else {
                    tab.label.clone()
                },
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
                program_resume: None,
                reported_directory: pane.screen.reported_directory(),
                execution_context: pane.screen.execution_context(),
                user_vars: pane.screen.user_vars(),
                host_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
                host_outdated: false,
                program_status_observed_unix_ms: None,
                last_input_unix_ms: None,
                last_notification: None,
                exit_status: pane.exit_status.clone(),
                process: None,
            });
        }
        Arc::new(Inventory {
            workspaces: vec![WorkspaceState {
                workspace_id: self.workspace_id.clone(),
                label: self.workspace_label.clone(),
                tabs,
            }],
            terminals,
            clients: Vec::new(),
            hub_snapshot: None,
        })
    }

    fn publish_active_screen(&self, shared: &Arc<Shared>) {
        let Some(pane) = self.active_pane() else {
            return;
        };
        let meta = pane.screen.frame_meta();
        cache_pane_images(shared, &self.selected.pane_id, pane, &meta.image_placements);
        let cell_size = (pane.grid.cell_width_px > 0 && pane.grid.cell_height_px > 0)
            .then_some((pane.grid.cell_width_px, pane.grid.cell_height_px));
        if let Ok(snap) = pane.screen.snapshot() {
            shared.publish_active_screen_with_cell_size(
                self.selected.pane_id.clone(),
                Arc::new(snap.into_screen()),
                meta,
                cell_size,
            );
        }
    }

    fn publish_view(&self, shared: &Arc<Shared>, active_screen_ready: bool) {
        self.publish_view_releasing(shared, active_screen_ready, None);
    }

    fn publish_view_releasing(
        &self,
        shared: &Arc<Shared>,
        active_screen_ready: bool,
        release: Option<ViewChange>,
    ) {
        let inventory = self.inventory();
        let selected = self.selected.clone();
        let active = self.active_pane();
        let terminal_id = active.map(|pane| pane.terminal_id.clone());
        let meta = active.map_or_else(corvid_protocol::TerminalFrameMeta::default, |pane| {
            pane.screen.frame_meta()
        });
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
                let placements = pane.screen.image_placements().unwrap_or_default();
                cache_pane_images(shared, id, pane, &placements);
                (id.clone(), placements)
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
        let pane_colors: HashMap<String, corvid_protocol::wire::TerminalColors> = self
            .panes
            .iter()
            .filter_map(|(id, pane)| {
                pane.screen
                    .frame_meta()
                    .terminal_colors
                    .map(|colors| (id.clone(), colors))
            })
            .collect();
        let pane_order: VecDeque<String> = self.panes.keys().cloned().collect();

        shared.publish_view_releasing(release, move |state: &mut Snapshot| {
            let ui = Arc::make_mut(&mut state.ui);
            ui.direct_mode = true;
            ui.connected = true;
            ui.changing = false;
            ui.inventory_ready = true;
            ui.inventory = Some(inventory);
            ui.selected = Some(selected);
            ui.terminal_id = terminal_id;
            DirectDriver::direct_capabilities().apply_to(ui);
            ui.daemon_upgrade_available = None;
            ui.message.clear();

            state.pane_screens = Arc::new(pane_screens);
            state.pane_images = Arc::new(pane_images);
            state.pane_cell_sizes = Arc::new(pane_cell_sizes);
            state.pane_colors = Arc::new(pane_colors);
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

pub(in crate::terminal::session) struct DirectDriver {
    destination: Destination,
    target: AttachTarget,
    actions: Option<mpsc::Receiver<Action>>,
    sizes: Option<watch::Receiver<(u64, u64, Grid)>>,
}

impl DirectDriver {
    pub(in crate::terminal::session) fn new(
        destination: Destination,
        target: AttachTarget,
        actions: mpsc::Receiver<Action>,
        sizes: watch::Receiver<(u64, u64, Grid)>,
    ) -> Self {
        Self {
            destination,
            target,
            actions: Some(actions),
            sizes: Some(sizes),
        }
    }

    fn direct_capabilities() -> DriverCapabilities {
        DriverCapabilities {
            plugin_panes_supported: true,
            ..DriverCapabilities::default()
        }
    }
}

impl SessionDriver for DirectDriver {
    fn capabilities(&self) -> DriverCapabilities {
        Self::direct_capabilities()
    }

    async fn run(
        &mut self,
        sink: &DriverSink,
        mut stopped: oneshot::Receiver<bool>,
    ) -> Result<String> {
        let actions = self
            .actions
            .take()
            .ok_or_else(|| anyhow::anyhow!("direct driver started more than once"))?;
        let sizes = self
            .sizes
            .take()
            .ok_or_else(|| anyhow::anyhow!("direct driver started more than once"))?;
        let client = run(
            self.destination.clone(),
            self.target.clone(),
            actions,
            sizes,
            sink,
        );
        corvid_async::pin!(client);
        corvid_async::select! {
            result = &mut client => result,
            _ = &mut stopped => Ok("Closed direct terminal.".into()),
        }
    }

    fn exit_state(&self, result: Result<String>) -> DriverExit {
        let message = match result {
            Ok(message) => message,
            Err(error) => crate::error_format::format_desktop_error(&error),
        };
        DriverExit {
            closed_view: true,
            ssh_offline: false,
            restore_unavailable: false,
            message,
        }
    }
}

fn cache_pane_images(
    shared: &Arc<Shared>,
    pane_id: &str,
    pane: &DirectPane,
    placements: &[corvid_protocol::wire::TerminalImagePlacement],
) {
    for placement in placements {
        if !shared.has_cached_image(pane_id, placement.image_id, placement.image_generation)
            && let Ok(Some(encoded)) = pane.screen.encode_image_png(placement.image_id)
        {
            shared.cache_png_image(
                pane_id,
                placement.image_id,
                encoded.generation,
                &encoded.png_bytes,
            );
        }
    }
}

fn handle_pty_exit(
    workspace: &mut DirectWorkspace,
    shared: &Arc<Shared>,
    sink: &DriverSink,
    pane_id: &str,
    exit_status: Option<corvid_protocol::wire::TerminalExitStatus>,
    anim_epoch: std::time::Instant,
    next_animation_due: &mut Option<std::time::Instant>,
) -> bool {
    if let Some(status) = exit_status {
        if let Some(pane) = workspace.panes.get_mut(pane_id) {
            pane.exit_status = Some(status);
            pane.close_master();
            pane.screen.expire_program_status();
        }
        shared.update_inventory(workspace.inventory(), Vec::new());
        if pane_id == workspace.selected.pane_id {
            workspace.publish_active_screen(shared);
        }
        return false;
    }
    let prev_selected = workspace.selected.clone();
    let (done, removed) = workspace.close_pane(pane_id, true);
    if done {
        workspace.shutdown();
        return true;
    }
    if workspace.selected != prev_selected {
        if let Err(error) = workspace.resize_active(workspace.grid) {
            eprintln!("corvid: direct pane resize failed: {error:#}");
        }
        sink.evict_panes(&removed);
        workspace.publish_view(shared, true);
        *next_animation_due = refresh_active_animation(workspace, anim_epoch);
    } else if !removed.is_empty() {
        shared.update_inventory(workspace.inventory(), removed);
    }
    false
}

fn refresh_active_animation(
    workspace: &mut DirectWorkspace,
    anim_epoch: std::time::Instant,
) -> Option<std::time::Instant> {
    let now = std::time::Instant::now();
    let now_ms = now.saturating_duration_since(anim_epoch).as_millis() as u64;
    let delay_ms = workspace
        .active_pane_mut()
        .and_then(|pane| pane.screen.tick_kitty_animations(now_ms).ok().flatten())?;
    Some(now + std::time::Duration::from_millis(delay_ms.clamp(16, 1000)))
}

async fn sleep_until(deadline: Option<std::time::Instant>) {
    if let Some(deadline) = deadline {
        let delay = deadline.saturating_duration_since(std::time::Instant::now());
        corvid_async::time::sleep(delay).await;
    } else {
        std::future::pending::<()>().await;
    }
}

fn handle_ready_exits(
    workspace: &mut DirectWorkspace,
    shared: &Arc<Shared>,
    sink: &DriverSink,
    anim_epoch: std::time::Instant,
    next_animation_due: &mut Option<std::time::Instant>,
) -> bool {
    let now = std::time::Instant::now();
    let ready: Vec<(String, Option<corvid_protocol::wire::TerminalExitStatus>)> = workspace
        .panes
        .iter_mut()
        .filter_map(|(pane_id, pane)| {
            pane.take_ready_exit(now)
                .map(|status| (pane_id.clone(), status))
        })
        .collect();
    ready.into_iter().any(|(pane_id, exit_status)| {
        handle_pty_exit(
            workspace,
            shared,
            sink,
            &pane_id,
            exit_status,
            anim_epoch,
            next_animation_due,
        )
    })
}

fn handle_pty_event(
    event: PtyEvent,
    workspace: &mut DirectWorkspace,
    sink: &DriverSink,
    events_rx: &mut mpsc::Receiver<PtyEvent>,
    deferred_event: &mut Option<PtyEvent>,
    anim_epoch: std::time::Instant,
    next_animation_due: &mut Option<std::time::Instant>,
) -> bool {
    let shared = &sink.0;
    match event {
        PtyEvent::Output(pane_id, mut bytes) => {
            for _ in 0..32 {
                match events_rx.try_recv() {
                    Ok(PtyEvent::Output(next_id, next_bytes)) if next_id == pane_id => {
                        bytes.extend_from_slice(&next_bytes);
                    }
                    Ok(other) => {
                        *deferred_event = Some(other);
                        break;
                    }
                    Err(_) => break,
                }
            }
            handle_pty_output(
                workspace,
                shared,
                &pane_id,
                &bytes,
                anim_epoch,
                next_animation_due,
            );
            false
        }
        PtyEvent::Eof(pane_id) => workspace
            .panes
            .get_mut(&pane_id)
            .and_then(DirectPane::note_eof)
            .is_some_and(|exit_status| {
                handle_pty_exit(
                    workspace,
                    shared,
                    sink,
                    &pane_id,
                    exit_status,
                    anim_epoch,
                    next_animation_due,
                )
            }),
        PtyEvent::ChildExited(pane_id, status) => workspace
            .panes
            .get_mut(&pane_id)
            .and_then(|pane| pane.note_child_exit(status))
            .is_some_and(|exit_status| {
                handle_pty_exit(
                    workspace,
                    shared,
                    sink,
                    &pane_id,
                    exit_status,
                    anim_epoch,
                    next_animation_due,
                )
            }),
    }
}

fn handle_pty_output(
    workspace: &mut DirectWorkspace,
    shared: &Arc<Shared>,
    pane_id: &str,
    bytes: &[u8],
    anim_epoch: std::time::Instant,
    next_animation_due: &mut Option<std::time::Instant>,
) {
    let is_active = pane_id == workspace.selected.pane_id;
    let mut metadata_changed = false;
    let mut screen_update = None;
    let mut clipboard = None;
    let mut notifications = Vec::new();
    let mut dnd_requests = Vec::new();
    let mut has_active_images = false;
    if let Some(pane) = workspace.panes.get_mut(pane_id) {
        pane.note_output();
        let prev_title = pane.title.clone();
        let prev_status = pane.screen.program_status();
        let prev_dir = pane.screen.reported_directory();
        let prev_ctx = pane.screen.execution_context();
        let prev_vars = pane.screen.user_vars();

        let replies = match pane.screen.process(bytes) {
            Ok(replies) => replies,
            Err(error) => {
                eprintln!("corvid: direct pane {pane_id} process error: {error:#}");
                Vec::new()
            }
        };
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
        if is_active {
            has_active_images = pane
                .screen
                .image_placements()
                .is_ok_and(|placements| !placements.is_empty());
        } else if !pane.screen.is_render_held(std::time::Instant::now())
            && let Ok(snap) = pane.screen.snapshot()
        {
            let placements = pane.screen.image_placements().unwrap_or_default();
            cache_pane_images(shared, pane_id, pane, &placements);
            let cell_size = (pane.grid.cell_width_px > 0 && pane.grid.cell_height_px > 0)
                .then_some((pane.grid.cell_width_px, pane.grid.cell_height_px));
            screen_update = Some((Arc::new(snap.into_screen()), placements, cell_size));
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
            req.pane_id = pane_id.to_owned();
            shared.publish_dnd_request(req);
        }
        if metadata_changed {
            shared.update_inventory(workspace.inventory(), Vec::new());
        }
        if has_active_images {
            *next_animation_due = refresh_active_animation(workspace, anim_epoch);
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
        if let Some((screen, placements, cell_size)) = screen_update {
            shared.publish_pane_preview_with_images(
                pane_id.to_owned(),
                screen,
                placements,
                cell_size,
            );
        }
    }
}

fn handle_driver_action(
    action: Action,
    workspace: &mut DirectWorkspace,
    shared: &Arc<Shared>,
    sink: &DriverSink,
    anim_epoch: std::time::Instant,
    next_animation_due: &mut Option<std::time::Instant>,
) -> bool {
    let (action, mut reservation) = match action {
        Action::Change {
            action,
            view_epoch,
            reservation,
        } => {
            if view_epoch != shared.snapshot().view_epoch {
                return false;
            }
            (*action, Some(reservation))
        }
        other => (other, None),
    };
    match action {
        Action::Input {
            view_epoch,
            bytes,
            paste,
            ..
        } => action_input(workspace, shared, view_epoch, bytes, paste),
        Action::Create(target, launch) => {
            let split_before = launch.as_ref().is_some_and(|spec| spec.split_before);
            action_create(
                workspace,
                shared,
                target,
                split_before,
                reservation.take(),
                anim_epoch,
                next_animation_due,
            );
        }
        Action::CreatePluginPane {
            target,
            plugin_pane,
            reply,
        } => {
            action_create_plugin_pane(
                workspace,
                shared,
                target,
                plugin_pane,
                reply,
                reservation.take(),
            );
        }
        Action::UpdatePluginPane(update) => {
            if workspace.update_plugin_pane(update) {
                shared.update_inventory_releasing(
                    workspace.inventory(),
                    Vec::new(),
                    reservation.take(),
                );
            } else if let Some(reservation) = reservation.take() {
                shared.update_ui_releasing(Some(reservation), |ui| ui.changing = false);
            }
        }
        Action::RearrangeTabPanes(cmd) => {
            let changed = if cmd.workspace_id == workspace.workspace_id
                && let Some(tab) = workspace.tabs.iter_mut().find(|t| t.tab_id == cmd.tab_id)
            {
                use corvid_protocol::wire::rearrange_tab_panes::Operation;
                match cmd.operation {
                    Some(Operation::FlipSplitAxis(op)) => tab.layout.flip_parent_axis(&op.pane_id),
                    Some(Operation::SwapPanes(op)) => {
                        tab.layout.swap_panes(&op.pane_a_id, &op.pane_b_id)
                    }
                    Some(Operation::MovePane(op)) => {
                        let edge = corvid_protocol::wire::PaneArrangeEdge::try_from(op.edge)
                            .unwrap_or(corvid_protocol::wire::PaneArrangeEdge::Unspecified);
                        tab.layout
                            .rearrange_pane(&op.source_pane_id, &op.target_pane_id, edge)
                    }
                    None => false,
                }
            } else {
                false
            };
            if changed {
                shared.update_inventory_releasing(
                    workspace.inventory(),
                    Vec::new(),
                    reservation.take(),
                );
            } else if let Some(reservation) = reservation.take() {
                shared.update_ui_releasing(Some(reservation), |ui| ui.changing = false);
            }
        }
        Action::SetTabAutoTitle(cmd) => {
            let changed = if let Some(loc) = cmd.location
                && loc.workspace_id == workspace.workspace_id
                && let Some(tab) = workspace.tabs.iter_mut().find(|t| t.tab_id == loc.tab_id)
                && tab.layout.contains(&loc.pane_id)
            {
                if cmd.clear {
                    let had = tab.auto_name.is_some() || tab.auto_name_owner.is_some();
                    tab.auto_name = None;
                    tab.auto_name_owner = None;
                    had
                } else if let Some(title) = cmd.title
                    && corvid_protocol::valid_plugin_pane_title(&title)
                {
                    let next_owner = Some(loc.pane_id);
                    let diff = tab.auto_name.as_deref() != Some(title.as_str())
                        || tab.auto_name_owner != next_owner;
                    tab.auto_name = Some(title);
                    tab.auto_name_owner = next_owner;
                    diff
                } else {
                    false
                }
            } else {
                false
            };
            if changed {
                shared.update_inventory_releasing(
                    workspace.inventory(),
                    Vec::new(),
                    reservation.take(),
                );
            } else if let Some(reservation) = reservation.take() {
                shared.update_ui_releasing(Some(reservation), |ui| ui.changing = false);
            }
        }
        Action::Select(selection, _) => {
            action_select(
                workspace,
                shared,
                selection,
                reservation.take(),
                anim_epoch,
                next_animation_due,
            );
        }
        Action::Rename(rename) => action_rename(workspace, shared, &rename.name),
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
            return action_close(
                workspace,
                shared,
                sink,
                close,
                reservation.take(),
                anim_epoch,
                next_animation_due,
            );
        }
        Action::ReadHistory(read) => action_read_history(workspace, read),
        Action::FocusTerminal(request) => request.result.finish(),
        Action::UpdateTerminalColors(colors) => {
            action_update_colors(workspace, shared, colors);
        }
        Action::ResizePane {
            view_epoch,
            pane_id,
            grid,
        } => action_resize_pane(workspace, shared, view_epoch, pane_id, grid),
        Action::Change { .. }
        | Action::DisconnectOthers(_)
        | Action::CommitNavigation
        | Action::RestartTerminal(_)
        | Action::UpgradeDaemon => {}
    }
    false
}

fn action_input(
    workspace: &mut DirectWorkspace,
    shared: &Arc<Shared>,
    view_epoch: u64,
    bytes: Vec<u8>,
    paste: bool,
) {
    if view_epoch == shared.snapshot().view_epoch
        && let Some(pane) = workspace.active_pane_mut()
    {
        let data = corvid_vt::input::format_paste(bytes, paste && pane.screen.bracketed_paste());
        pane.write_bytes(data);
    }
}

fn action_create(
    workspace: &mut DirectWorkspace,
    shared: &Arc<Shared>,
    target: corvid_protocol::wire::create_view::Target,
    split_before: bool,
    reservation: Option<ViewChange>,
    anim_epoch: std::time::Instant,
    next_animation_due: &mut Option<std::time::Instant>,
) {
    if let Err(error) = workspace.create(target, split_before) {
        shared.update_ui_releasing(reservation, move |ui| {
            ui.message = crate::error_format::format_desktop_error(&error);
        });
    } else {
        workspace.publish_view_releasing(shared, true, reservation);
        *next_animation_due = refresh_active_animation(workspace, anim_epoch);
    }
}

fn action_create_plugin_pane(
    workspace: &mut DirectWorkspace,
    shared: &Arc<Shared>,
    target: corvid_protocol::wire::create_view::Target,
    spec: corvid_protocol::wire::PluginPaneCreate,
    reply: oneshot::Sender<Result<ViewSelection, corvid_protocol::ProtocolFault>>,
    reservation: Option<ViewChange>,
) {
    match workspace.create_plugin_pane(target, spec) {
        Ok(selection) => {
            workspace.publish_view_releasing(shared, false, reservation);
            let _ = reply.send(Ok(selection));
        }
        Err(error) => {
            let msg = crate::error_format::format_desktop_error(&error);
            shared.update_ui_releasing(reservation, move |ui| {
                ui.message = msg;
            });
            let _ = reply.send(Err(corvid_protocol::ProtocolFault::new(
                "InvalidArgument",
                &format!("{error:#}"),
            )));
        }
    }
}

fn action_select(
    workspace: &mut DirectWorkspace,
    shared: &Arc<Shared>,
    selection: ViewSelection,
    reservation: Option<ViewChange>,
    anim_epoch: std::time::Instant,
    next_animation_due: &mut Option<std::time::Instant>,
) {
    let Some(tab) = workspace
        .tabs
        .iter()
        .find(|tab| tab.tab_id == selection.tab_id)
    else {
        shared.clear_pending_select_input();
        return;
    };
    let pane_id = if tab.layout.contains(&selection.pane_id) {
        selection.pane_id
    } else {
        tab.layout
            .first_pane()
            .unwrap_or(&workspace.selected.pane_id)
            .to_owned()
    };
    let next_selected = ViewSelection {
        workspace_id: workspace.workspace_id.clone(),
        tab_id: selection.tab_id,
        pane_id,
    };
    if next_selected != workspace.selected {
        workspace.selected = next_selected;
        if let Err(error) = workspace.resize_active(workspace.grid) {
            eprintln!("corvid: direct pane resize failed: {error:#}");
        }
        workspace.publish_view_releasing(shared, true, reservation);
        *next_animation_due = refresh_active_animation(workspace, anim_epoch);
    } else {
        drop(reservation);
    }
    let queued = shared.take_pending_select_input(&workspace.selected.pane_id);
    if !queued.is_empty()
        && let Some(pane) = workspace.active_pane_mut()
    {
        for (bytes, paste) in queued {
            let data =
                corvid_vt::input::format_paste(bytes, paste && pane.screen.bracketed_paste());
            pane.write_bytes(data);
        }
    }
}

fn action_rename(workspace: &mut DirectWorkspace, shared: &Arc<Shared>, raw_name: &str) {
    if let Some((index, tab)) = workspace
        .tabs
        .iter_mut()
        .enumerate()
        .find(|(_, tab)| tab.tab_id == workspace.selected.tab_id)
    {
        let cleaned = corvid_core::layout::clean_title(raw_name);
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

fn action_close(
    workspace: &mut DirectWorkspace,
    shared: &Arc<Shared>,
    sink: &DriverSink,
    close: corvid_protocol::wire::CloseView,
    reservation: Option<ViewChange>,
    anim_epoch: std::time::Instant,
    next_animation_due: &mut Option<std::time::Instant>,
) -> bool {
    let prev_selected = workspace.selected.clone();
    let (done, removed) = if let Some(pane_id) = close.pane_id.as_deref() {
        workspace.close_pane(pane_id, false)
    } else if let Some(tab_id) = close.tab_id.as_deref() {
        workspace.close_tab(tab_id)
    } else {
        (true, Vec::new())
    };
    if done {
        workspace.shutdown();
        return true;
    }
    if workspace.selected != prev_selected {
        if let Err(error) = workspace.resize_active(workspace.grid) {
            eprintln!("corvid: direct pane resize failed: {error:#}");
        }
        sink.evict_panes(&removed);
        workspace.publish_view_releasing(shared, true, reservation);
        *next_animation_due = refresh_active_animation(workspace, anim_epoch);
    } else if !removed.is_empty() {
        shared.update_inventory_releasing(workspace.inventory(), removed, reservation);
    }
    false
}

fn action_read_history(
    workspace: &mut DirectWorkspace,
    read: crate::terminal::session::HistoryRead,
) {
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
            let mut history = pane.screen.history().map_err(|err| err.to_string())?;
            history.shell_foreground = shell_foreground;
            Ok(history)
        },
    );
    let _ = read.reply.send(result);
}

fn action_update_colors(
    workspace: &mut DirectWorkspace,
    shared: &Arc<Shared>,
    colors: corvid_protocol::wire::TerminalColors,
) {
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

fn action_resize_pane(
    workspace: &mut DirectWorkspace,
    shared: &Arc<Shared>,
    view_epoch: u64,
    pane_id: String,
    grid: Grid,
) {
    if view_epoch == shared.snapshot().view_epoch
        && pane_id != workspace.selected.pane_id
        && let Some(pane) = workspace.panes.get_mut(&pane_id)
        && let Ok(()) = pane.resize(grid)
        && !pane.screen.is_render_held(std::time::Instant::now())
        && let Ok(snap) = pane.screen.snapshot()
    {
        let placements = pane.screen.image_placements().unwrap_or_default();
        cache_pane_images(shared, &pane_id, pane, &placements);
        let cell_size = (pane.grid.cell_width_px > 0 && pane.grid.cell_height_px > 0)
            .then_some((pane.grid.cell_width_px, pane.grid.cell_height_px));
        shared.publish_pane_preview_with_images(
            pane_id,
            Arc::new(snap.into_screen()),
            placements,
            cell_size,
        );
    }
}

fn publish_if_unheld(workspace: &mut DirectWorkspace, shared: &Arc<Shared>) {
    if workspace
        .active_pane_mut()
        .is_some_and(|pane| !pane.screen.is_render_held(std::time::Instant::now()))
    {
        workspace.publish_active_screen(shared);
    }
}

fn next_deadlines(
    workspace: &DirectWorkspace,
    has_deferred: bool,
) -> (
    Option<std::time::Instant>,
    Option<std::time::Instant>,
    Option<std::time::Instant>,
) {
    let hold = workspace
        .active_pane()
        .and_then(|pane| pane.screen.render_hold_deadline());
    let exit_drain = workspace
        .panes
        .values()
        .filter_map(DirectPane::exit_drain_deadline)
        .min();
    let compress = (!has_deferred)
        .then(|| {
            workspace
                .panes
                .values()
                .filter_map(|pane| pane.screen.next_compression_deadline())
                .min()
        })
        .flatten();
    (hold, exit_drain, compress)
}

async fn run(
    destination: Destination,
    target: AttachTarget,
    mut actions: mpsc::Receiver<Action>,
    mut sizes: watch::Receiver<(u64, u64, Grid)>,
    sink: &DriverSink,
) -> Result<String> {
    let shared = &sink.0;
    let (_, _, initial_grid) = *sizes.borrow();
    let (events_tx, mut events_rx) = mpsc::channel(64);
    let mut deferred_event: Option<PtyEvent> = None;
    let mut workspace = DirectWorkspace::new(destination, &target, initial_grid, events_tx)?;
    workspace.publish_view(shared, true);
    let anim_epoch = std::time::Instant::now();
    let mut next_animation_due = refresh_active_animation(&mut workspace, anim_epoch);

    loop {
        let (hold_deadline, exit_drain_deadline, compress_deadline) =
            next_deadlines(&workspace, deferred_event.is_some());
        let next_pty_event = async {
            if let Some(ev) = deferred_event.take() {
                Some(ev)
            } else {
                events_rx.recv().await
            }
        };
        corvid_async::select! {
            _ = sleep_until(exit_drain_deadline) => {
                if handle_ready_exits(&mut workspace, shared, sink, anim_epoch, &mut next_animation_due) {
                    return Ok("Direct terminal closed.".into());
                }
            },
            _ = sleep_until(next_animation_due) => {
                next_animation_due = refresh_active_animation(&mut workspace, anim_epoch);
                publish_if_unheld(&mut workspace, shared);
            },
            _ = sleep_until(hold_deadline) => publish_if_unheld(&mut workspace, shared),
            _ = sleep_until(compress_deadline) => {
                let now = std::time::Instant::now();
                for pane in workspace.panes.values_mut() {
                    pane.screen.compress_idle(now);
                }
            },
            event = next_pty_event => match event {
                Some(event) => {
                    if handle_pty_event(event, &mut workspace, sink, &mut events_rx, &mut deferred_event, anim_epoch, &mut next_animation_due) {
                        return Ok("Direct terminal closed.".into());
                    }
                }
                None => break,
            },
            action = actions.recv() => match action {
                Some(action) => {
                    if handle_driver_action(action, &mut workspace, shared, sink, anim_epoch, &mut next_animation_due) {
                        return Ok("Direct terminal closed.".into());
                    }
                }
                None => break,
            },
            Ok(()) = sizes.changed() => {
                let (_, _, grid) = *sizes.borrow_and_update();
                if let Err(error) = workspace.resize_active(grid) {
                    eprintln!("corvid: direct pane resize failed: {error:#}");
                }
                workspace.publish_active_screen(shared);
            }
        }
    }
    workspace.shutdown();
    Ok("Direct terminal closed.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn close_pane_preserves_same_tab_or_adjacent_tab_focus() {
        let (events_tx, _) = mpsc::channel(4);
        let grid = Grid::new(10, 20);
        let mut workspace = DirectWorkspace {
            destination: Destination::DirectLocal,
            directory: None,
            workspace_id: "w1".into(),
            workspace_label: "Local".into(),
            tabs: vec![
                DirectTab {
                    tab_id: "t1".into(),
                    label: "Shell 1".into(),
                    manual_name: None,
                    auto_name: None,
                    auto_name_owner: None,
                    layout: DirectLayout::Leaf {
                        pane_id: "p1".into(),
                    },
                },
                DirectTab {
                    tab_id: "t2".into(),
                    label: "Shell 2".into(),
                    manual_name: None,
                    auto_name: None,
                    auto_name_owner: None,
                    layout: DirectLayout::Split {
                        axis: SplitAxis::Horizontal,
                        children: vec![
                            DirectLayout::Leaf {
                                pane_id: "p2".into(),
                            },
                            DirectLayout::Leaf {
                                pane_id: "p3".into(),
                            },
                        ],
                    },
                },
                DirectTab {
                    tab_id: "t3".into(),
                    label: "Shell 3".into(),
                    manual_name: None,
                    auto_name: None,
                    auto_name_owner: None,
                    layout: DirectLayout::Leaf {
                        pane_id: "p4".into(),
                    },
                },
            ],
            panes: HashMap::new(),
            plugin_panes: HashMap::new(),
            selected: ViewSelection {
                workspace_id: "w1".into(),
                tab_id: "t2".into(),
                pane_id: "p2".into(),
            },
            events_tx,
            grid,
            terminal_colors: None,
        };

        // Closing p2 in t2 should keep focus on p3 in t2 (not jump to t1/p1).
        let (done, _) = workspace.close_pane("p2", false);
        assert!(!done);
        assert_eq!(workspace.selected.tab_id, "t2");
        assert_eq!(workspace.selected.pane_id, "p3");

        // Closing the last pane p3 in t2 should move focus to adjacent t3/p4 (not t1/p1).
        let (done, _) = workspace.close_pane("p3", false);
        assert!(!done);
        assert_eq!(workspace.selected.tab_id, "t3");
        assert_eq!(workspace.selected.pane_id, "p4");

        // Closing t3/p4 (at the end) should fall back to remaining t1/p1.
        let (done, _) = workspace.close_pane("p4", false);
        assert!(!done);
        assert_eq!(workspace.selected.tab_id, "t1");
        assert_eq!(workspace.selected.pane_id, "p1");

        // Closing the final pane ends the workspace.
        let (done, _) = workspace.close_pane("p1", false);
        assert!(done);
    }

    #[test]
    fn direct_workspace_creates_updates_projects_and_closes_plugin_panes_without_pty() {
        let (events_tx, _) = mpsc::channel(4);
        let grid = Grid::new(10, 20);
        let mut workspace = DirectWorkspace {
            destination: Destination::DirectLocal,
            directory: None,
            workspace_id: "w1".into(),
            workspace_label: "Local".into(),
            tabs: vec![DirectTab {
                tab_id: "t1".into(),
                label: "Shell 1".into(),
                manual_name: None,
                auto_name: None,
                auto_name_owner: None,
                layout: DirectLayout::Leaf {
                    pane_id: "p1".into(),
                },
            }],
            panes: HashMap::new(),
            plugin_panes: HashMap::new(),
            selected: ViewSelection {
                workspace_id: "w1".into(),
                tab_id: "t1".into(),
                pane_id: "p1".into(),
            },
            events_tx,
            grid,
            terminal_colors: None,
        };

        // Split horizontal plugin pane allocates zero PTYs.
        let split_sel = workspace
            .create_plugin_pane(
                corvid_protocol::wire::create_view::Target::SplitAxis(SplitAxis::Horizontal as i32),
                corvid_protocol::wire::PluginPaneCreate {
                    plugin_id: "corvid.code-reader".into(),
                    view_kind: "code_reader".into(),
                    title: Some("Code Reader".into()),
                    state_json: Some(r#"{"path":"src/main.rs"}"#.into()),
                },
            )
            .expect("split plugin pane");
        assert!(workspace.panes.is_empty());
        assert_eq!(workspace.selected, split_sel);

        // New plugin tab also allocates zero PTYs.
        let tab_sel = workspace
            .create_plugin_pane(
                corvid_protocol::wire::create_view::Target::TabLabel(String::new()),
                corvid_protocol::wire::PluginPaneCreate {
                    plugin_id: "corvid.code-reader".into(),
                    view_kind: "file_viewer".into(),
                    title: None,
                    state_json: None,
                },
            )
            .expect("new plugin tab");
        assert!(workspace.panes.is_empty());
        assert_ne!(tab_sel.tab_id, "t1");

        // Update plugin pane metadata and clear status summary.
        assert!(
            workspace.update_plugin_pane(corvid_protocol::wire::UpdatePluginPane {
                expected_view_revision: None,
                location: Some(split_sel.clone()),
                title: Some("Updated Reader".into()),
                state_json: Some(r#"{"line":9}"#.into()),
                clear_title: false,
                clear_state_json: false,
                status_summary: Some("Step 1/2".into()),
                clear_status_summary: false,
            })
        );
        let inv = workspace.inventory();
        assert!(inv.is_plugin_pane(&split_sel));
        let meta = inv
            .plugin_pane_node(&split_sel)
            .unwrap()
            .plugin_pane
            .as_ref()
            .unwrap();
        assert_eq!(meta.status_summary.as_deref(), Some("Step 1/2"));
        assert_eq!(meta.state_json.as_deref(), Some(r#"{"line":9}"#));

        let (done, removed) = workspace.close_pane(&split_sel.pane_id, false);
        assert!(!done);
        assert_eq!(removed, vec![split_sel.pane_id.clone()]);
        assert!(!workspace.inventory().is_plugin_pane(&split_sel));
    }
}
