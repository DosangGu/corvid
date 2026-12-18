use super::super::*;
use gpui::{Focusable as _, MouseButton, ScrollHandle, Subscription};

use crate::ui::text_input::{InputFilter, TextInput, TextInputEvent, TextInputOptions};

const MAX_HOST_LOOKUPS: usize = 3;

#[derive(Default)]
pub(in crate::workspace) struct Picker {
    query: String,
    expanded: HashMap<Destination, bool>,
    selected: Option<RowKey>,
    scroll: ScrollHandle,
    query_input: Option<Entity<TextInput>>,
    _query_sub: Option<Subscription>,
}

impl Picker {
    fn attach_input(&mut self, window: &mut Window, cx: &mut Context<WorkspaceView>) {
        let input = cx.new(|cx| {
            let input = TextInput::new(
                TextInputOptions {
                    placeholder: "Search machines and workspaces…".into(),
                    max_bytes: 256,
                    filter: InputFilter::NoControl,
                    consume_horizontal_arrows: false,
                    ..Default::default()
                },
                window,
                cx,
            );
            input.focus(window, cx);
            input
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            |view, input, event, window, cx| match event {
                TextInputEvent::Changed { .. } => {
                    view.switcher.query = input.read(cx).text().to_owned();
                    view.filter_changed();
                    cx.notify();
                }
                TextInputEvent::Submit => {
                    let rows = view.picker_rows();
                    if let Some(row) = view
                        .switcher
                        .selected_index(&rows)
                        .and_then(|index| rows.get(index))
                    {
                        view.activate_row(row.key.clone(), row.expanded, window, cx);
                    }
                }
                TextInputEvent::Cleared | TextInputEvent::Focus => {}
            },
        );
        self.query_input = Some(input);
        self._query_sub = Some(sub);
    }

    pub(in crate::workspace) fn is_composing(&self, cx: &App) -> bool {
        self.query_input
            .as_ref()
            .is_some_and(|input| input.read(cx).is_composing())
    }

    pub(in crate::workspace) fn focus_input(&self, window: &mut Window, cx: &mut App) -> bool {
        if let Some(input) = &self.query_input {
            let focus = input.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
            true
        } else {
            false
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
enum RowKey {
    Machine(Destination),
    Direct(Destination),
    Daemon(Destination),
    Workspace {
        destination: Destination,
        host_id: String,
        workspace_id: String,
    },
}

impl RowKey {
    fn destination(&self) -> &Destination {
        match self {
            Self::Machine(destination) | Self::Direct(destination) | Self::Daemon(destination) => {
                destination
            }
            Self::Workspace { destination, .. } => destination,
        }
    }

    fn element_id(&self) -> SharedString {
        let machine = machine_label(self.destination());
        match self {
            Self::Machine(_) => format!("machine-{machine}"),
            Self::Direct(_) => format!("direct-{machine}"),
            Self::Daemon(_) => format!("daemon-{machine}"),
            Self::Workspace {
                host_id,
                workspace_id,
                ..
            } => {
                format!("workspace-{machine}-{host_id}-{workspace_id}")
            }
        }
        .into()
    }
}

#[derive(Clone, Copy, Default)]
struct MachineDaemonState {
    loading: bool,
    connected_daemon: bool,
    daemon_live: bool,
    has_inventory: bool,
    workspace_count: usize,
    lookup_error: Option<&'static str>,
}

fn known_daemon_row_status(state: &MachineDaemonState) -> Option<&'static str> {
    if state.connected_daemon || state.workspace_count > 0 {
        return None;
    }
    if state.daemon_live {
        return Some("Running · Open");
    }
    if let Some(error) = state.lookup_error {
        return Some(match error {
            host_watch::DAEMON_NOT_RUNNING => "Stopped · Start",
            host_watch::DAEMON_NOT_INSTALLED => "Not installed · Install",
            other => other,
        });
    }
    state.has_inventory.then_some("Reconnect")
}

fn expanded_daemon_row_status(state: &MachineDaemonState) -> Option<&'static str> {
    if state.connected_daemon || state.workspace_count > 0 {
        return None;
    }
    known_daemon_row_status(state).or(Some("Connect"))
}

fn machine_header_status(state: &MachineDaemonState) -> &'static str {
    if state.loading {
        "Loading…"
    } else if state.connected_daemon {
        ""
    } else if state.daemon_live && state.has_inventory && state.workspace_count == 0 {
        "No workspaces"
    } else if state.daemon_live {
        "Live · detached"
    } else if let Some(error) = state.lookup_error {
        error
    } else if state.has_inventory {
        "Cached"
    } else {
        ""
    }
}

struct Row {
    key: RowKey,
    title: String,
    status: &'static str,
    expanded: bool,
}

impl WorkspaceView {
    pub(in crate::workspace) fn clear_overlays(&mut self, cx: &mut Context<Self>) {
        self.navigation = None;
        self.set_leader(false, cx);
        self.creation = None;
        self.naming = None;
        self.switcher_open = false;
        self.menu_open = false;
        self.pending_rename_tab = None;
        self.pending_select = None;
        self.pane_hover.clear();
    }

    pub(in crate::workspace) fn dismiss_overlay(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_overlays(cx);
        self.focus_terminal(window, cx);
        cx.notify();
    }

    pub(in crate::workspace) fn toggle_switcher(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.switcher_open {
            self.dismiss_overlay(window, cx);
        } else {
            self.show_switcher(window, cx);
        }
    }

    pub(in crate::workspace) fn show_switcher(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.prune_direct_sessions(window, cx);
        self.clear_overlays(cx);
        self.switcher_open = true;
        self.switcher = Picker::default();
        self.switcher.attach_input(window, cx);
        self.refresh_hosts(cx);
        #[cfg(windows)]
        self.refresh_wsl(cx);

        let destination = self.destination.clone().unwrap_or(Destination::Local);
        let machine_destination = destination.with_daemon_mode(true);
        self.load_machine(machine_destination.clone(), cx);
        let rows = self.picker_rows();
        let machine = RowKey::Machine(machine_destination);
        if let Some(index) = rows
            .iter()
            .position(|row| row.status == "Current")
            .or_else(|| rows.iter().position(|row| row.key == machine))
        {
            self.select_row(&rows, index);
        }

        cx.notify();
    }

    fn machine_expanded(&self, destination: &Destination) -> bool {
        self.switcher
            .expanded
            .get(destination)
            .copied()
            .unwrap_or_else(|| {
                self.destination
                    .as_ref()
                    .is_some_and(|active| active.with_daemon_mode(true) == *destination)
                    || self
                        .windows
                        .tracked_host(destination)
                        .is_some_and(|known| known.inventory.is_some())
                    || self.has_live_direct_session(&destination.with_daemon_mode(false))
            })
    }

    fn picker_rows(&self) -> Vec<Row> {
        let ui = self.session.as_ref().map(Session::ui);
        let query = self.switcher.query.to_lowercase();
        let mut destinations = vec![Destination::Local];
        destinations.extend(self.ssh_destinations());
        #[cfg(windows)]
        destinations.extend(self.wsl_destinations());

        let mut rows = Vec::new();
        for destination in destinations {
            let label = machine_label(&destination);
            let direct_destination = destination.with_daemon_mode(false);
            let direct_live = self.has_live_direct_session(&direct_destination);
            let current = self.destination.as_ref() == Some(&destination);
            let current_direct = self.destination.as_ref() == Some(&direct_destination);
            let current_ui = ui.as_ref().filter(|_| current);
            let current_direct_ui = ui.as_ref().filter(|_| current_direct);
            let known = self.windows.tracked_host(&destination);
            let inventory = known.as_ref().and_then(|known| known.inventory.as_deref());
            let error = self.lookup_errors.get(&destination).copied();
            let loading = self.host_lookups.contains_key(&destination)
                || current_ui.is_some_and(|ui| ui.changing && !ui.connected)
                || current_direct_ui.is_some_and(|ui| ui.changing && !ui.connected);
            let live = known.as_ref().is_some_and(|known| known.live);
            let daemon_state = MachineDaemonState {
                loading,
                connected_daemon: current_ui.is_some_and(|ui| ui.connected),
                daemon_live: live,
                has_inventory: inventory.is_some(),
                workspace_count: inventory.map_or(0, |inventory| inventory.workspaces.len()),
                lookup_error: error,
            };
            let mut workspaces: Vec<_> = inventory
                .into_iter()
                .flat_map(|inventory| &inventory.workspaces)
                .filter(|workspace| matches_query(&query, &label, Some(&workspace.label)))
                .collect();
            let direct_matches =
                direct_live && matches_query(&query, &label, Some("Direct terminal"));
            let daemon_matches_query = matches_query(&query, &label, Some("Corvid daemon"));
            let known_daemon_matches =
                known_daemon_row_status(&daemon_state).is_some() && daemon_matches_query;

            let machine_matches = matches_query(&query, &label, None);
            if !machine_matches && workspaces.is_empty() && !direct_matches && !known_daemon_matches
            {
                continue;
            }
            workspaces.sort_unstable_by(|left, right| {
                left.label
                    .cmp(&right.label)
                    .then(left.workspace_id.cmp(&right.workspace_id))
            });

            let expanded = self.machine_expanded(&destination)
                || (!query.is_empty()
                    && (!workspaces.is_empty() || direct_matches || known_daemon_matches)
                    && !self.switcher.expanded.contains_key(&destination));
            let status = machine_header_status(&daemon_state);
            rows.push(Row {
                key: RowKey::Machine(destination.clone()),
                title: format!("{} {label}", if expanded { "▾" } else { "▸" }),
                status,
                expanded,
            });
            if !expanded {
                continue;
            }

            if direct_matches {
                rows.push(Row {
                    key: RowKey::Direct(direct_destination),
                    title: "Direct terminal".into(),
                    status: if current_direct && current_direct_ui.is_some_and(|ui| ui.connected) {
                        "Current"
                    } else {
                        "Live"
                    },
                    expanded: false,
                });
            }
            if let Some(daemon_status) = expanded_daemon_row_status(&daemon_state)
                && daemon_matches_query
            {
                rows.push(Row {
                    key: RowKey::Daemon(destination.clone()),
                    title: "Corvid daemon".into(),
                    status: daemon_status,
                    expanded: false,
                });
            }
            if let Some(known) = &known {
                for workspace in workspaces {
                    let selected = current
                        && current_ui.is_some_and(|ui| {
                            ui.host_id.as_ref() == Some(&known.host_id) && ui.connected
                        })
                        && self.selected.as_ref().is_some_and(|selected| {
                            selected.workspace_id == workspace.workspace_id
                        });
                    rows.push(Row {
                        key: RowKey::Workspace {
                            destination: destination.clone(),
                            host_id: known.host_id.clone(),
                            workspace_id: workspace.workspace_id.clone(),
                        },
                        title: corvid_core::layout::clean_title(&workspace.label),
                        expanded: false,
                        status: if selected {
                            "Current"
                        } else if known.live {
                            ""
                        } else {
                            "Cached"
                        },
                    });
                }
            }
        }
        rows
    }

    pub(in crate::workspace) fn on_direct_disconnected(&mut self, destination: &Destination) {
        let direct = destination.with_daemon_mode(false);
        if self.switcher.selected == Some(RowKey::Direct(direct.clone())) {
            self.switcher.selected = Some(RowKey::Machine(direct.with_daemon_mode(true)));
        }
    }

    pub(in crate::workspace) fn load_machine(
        &mut self,
        destination: Destination,
        cx: &mut Context<Self>,
    ) {
        if destination.is_direct() {
            return;
        }
        let known = self.windows.tracked_host(&destination);
        let busy = self.destination.as_ref() == Some(&destination)
            && self
                .session
                .as_ref()
                .map(Session::ui)
                .is_some_and(|ui| ui.connected || ui.changing);
        if busy
            || known.as_ref().is_some_and(|known| known.live)
            || self.host_lookups.contains_key(&destination)
        {
            return;
        }
        if self.host_lookups.len() >= MAX_HOST_LOOKUPS {
            self.lookup_errors
                .insert(destination, "Lookup limit reached · retry");
            return;
        }

        let hint = known.map(|known| (known.endpoint, known.host_id));
        let Ok(result) = host_watch::lookup(destination.clone(), hint) else {
            self.lookup_errors
                .insert(destination, "Could not load workspaces");
            return;
        };

        self.lookup_errors.remove(&destination);
        let machine = destination.clone();
        let terminal = self.terminal_window;
        let task = cx.spawn(async move |_, cx| {
            let result = result.await.unwrap_or(Err("Could not load workspaces"));
            let _ = terminal.update(cx, |view, _, cx| {
                view.host_lookups.remove(&machine);
                if !view
                    .windows
                    .tracked_host(&machine)
                    .is_some_and(|known| known.live)
                {
                    match result {
                        Ok(discovered) => {
                            view.windows.register_discovered_host(
                                machine,
                                discovered.host_id,
                                discovered.epoch,
                                discovered.endpoint,
                                Some(discovered.inventory),
                                cx,
                            );
                        }
                        Err(error) => {
                            view.lookup_errors.insert(machine, error);
                        }
                    }
                }
                cx.notify();
            });
        });
        self.host_lookups.insert(destination, task);
    }

    fn expand_machine(&mut self, destination: Destination, expanded: bool, cx: &mut Context<Self>) {
        self.switcher.expanded.insert(destination.clone(), expanded);
        if expanded {
            self.load_machine(destination, cx);
        }
        cx.notify();
    }

    fn activate_row(
        &mut self,
        key: RowKey,
        expanded: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match key {
            RowKey::Machine(destination) => {
                self.switcher.selected = Some(RowKey::Machine(destination.clone()));
                self.expand_machine(destination, !expanded, cx);
            }
            RowKey::Direct(destination) => {
                self.dismiss_overlay(window, cx);
                self.connect_direct(destination, window, cx);
            }
            RowKey::Daemon(destination) => {
                self.dismiss_overlay(window, cx);
                self.connect_daemon(destination, window, cx);
            }
            RowKey::Workspace {
                destination,
                host_id,
                workspace_id,
            } => {
                self.dismiss_overlay(window, cx);
                self.open_workspace(destination, host_id, workspace_id, window, cx);
            }
        }
    }

    fn select_row(&mut self, rows: &[Row], index: usize) {
        self.switcher.selected = rows.get(index).map(|row| row.key.clone());
        self.switcher.scroll.scroll_to_item(index);
    }

    pub(in crate::workspace) fn filter_changed(&mut self) {
        self.switcher.expanded.clear();
        let rows = self.picker_rows();
        self.switcher.scroll.scroll_to_top_of_item(0);
        let index = rows.iter().position(|row| {
            matches!(
                row.key,
                RowKey::Direct(_) | RowKey::Daemon(_) | RowKey::Workspace { .. }
            )
        });
        self.select_row(&rows, index.unwrap_or(0));
    }

    pub(in crate::workspace) fn switcher_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.switcher.is_composing(cx) {
            return;
        }
        let key = &event.keystroke;
        let no_cmd_mods = !key.modifiers.control && !key.modifiers.alt && !key.modifiers.platform;
        let rows = self.picker_rows();
        let index = self.switcher.selected_index(&rows);
        let row = index.and_then(|index| rows.get(index));
        match shortcuts::key(key) {
            key_name
                if key_name.eq_ignore_ascii_case("n")
                    && key.modifiers.control
                    && key.modifiers.shift
                    && !key.modifiers.alt
                    && !key.modifiers.platform =>
            {
                if let Some(row) = row
                    && !event.is_held
                {
                    self.new_workspace(row.key.destination().clone(), window, cx);
                }
            }
            "escape" if no_cmd_mods => self.dismiss_overlay(window, cx),
            "up" if no_cmd_mods => self.select_row(&rows, index.unwrap_or(0).saturating_sub(1)),
            "down" if no_cmd_mods => {
                let next = index.map_or(0, |index| index + 1);
                self.select_row(&rows, next.min(rows.len().saturating_sub(1)));
            }
            "enter" if no_cmd_mods => {
                if let Some(row) = row {
                    self.activate_row(row.key.clone(), row.expanded, window, cx);
                }
            }
            "left" | "right" if no_cmd_mods => {
                if let Some(row) = row {
                    let destination = row.key.destination();
                    if key.key == "left" && !matches!(row.key, RowKey::Machine(_)) {
                        let machine_key = RowKey::Machine(destination.with_daemon_mode(true));
                        if let Some(index) = rows.iter().position(|row| row.key == machine_key) {
                            self.select_row(&rows, index);
                        }
                    } else if matches!(row.key, RowKey::Machine(_)) {
                        self.expand_machine(destination.clone(), key.key == "right", cx);
                    }
                }
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    pub(in crate::workspace) fn switcher_panel(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let rows = self.picker_rows();
        let selected = self.switcher.selected_index(&rows);
        let can_create = !self.connecting(self.session.as_ref().map(Session::ui).as_ref());
        let note = if self.host_scan.is_some() {
            Some("Reading SSH configuration…")
        } else if self.hosts.is_err() {
            Some("Could not read SSH configuration")
        } else if rows.is_empty() {
            Some("No matching machines or workspaces")
        } else {
            None
        };
        let theme = cx.global::<Appearance>().palette();
        div()
            .id("workspace-picker")
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .flex()
            .flex_col()
            .w(ui_px(480.))
            .max_w(window.viewport_size().width - ui_px(16.).to_pixels(window.rem_size()))
            .max_h(window.viewport_size().height - ui_px(54.).to_pixels(window.rem_size()))
            .p(ui_px(10.))
            .gap(ui_px(5.))
            .rounded_md()
            .bg(rgb(theme.panel))
            .border_1()
            .border_color(rgb(theme.border))
            .when_some(self.switcher.query_input.clone(), |panel, input| {
                panel.child(div().flex_none().child(input))
            })
            .child(
                div()
                    .flex_none()
                    .px(ui_px(10.))
                    .py(ui_px(4.))
                    .text_size(ui_px(12.))
                    .text_color(rgb(theme.muted))
                    .child("↑↓ Move   ←→ Expand or collapse   Enter Select   Esc Return"),
            )
            .when_some(note, |panel, note| {
                panel.child(
                    div()
                        .flex_none()
                        .px(ui_px(10.))
                        .text_size(ui_px(12.))
                        .text_color(rgb(theme.muted))
                        .child(note),
                )
            })
            .child(
                div()
                    .id("picker-rows")
                    .flex()
                    .flex_col()
                    .flex_shrink(1.)
                    .min_h_0()
                    .max_h(ui_px(330.))
                    .overflow_y_scroll()
                    .track_scroll(&self.switcher.scroll)
                    .children(rows.iter().enumerate().map(|(index, row)| {
                        self.picker_row(row, selected == Some(index), can_create, cx)
                    })),
            )
            .child(self.picker_actions(selected.and_then(|index| rows.get(index)), cx))
    }

    fn picker_row(
        &self,
        row: &Row,
        selected: bool,
        can_create: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = cx.global::<Appearance>().palette();
        let machine = matches!(row.key, RowKey::Machine(_));
        let key = row.key.clone();
        let expanded = row.expanded;
        let item = div()
            .id("picker-row-body")
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap(ui_px(8.))
            .pl(ui_px(if machine { 10. } else { 29. }))
            .pr(ui_px(10.))
            .py(ui_px(7.))
            .rounded_md()
            .text_color(rgb(theme.text))
            .text_size(ui_px(13.))
            .cursor_pointer()
            .hover(move |style| style.bg(rgb(theme.active_surface)))
            .child(div().flex_1().min_w_0().truncate().child(row.title.clone()))
            .when(!row.status.is_empty(), |item| {
                item.child(
                    div()
                        .flex_none()
                        .text_size(ui_px(12.))
                        .text_color(rgb(if row.status == "Current" {
                            theme.text
                        } else {
                            theme.muted
                        }))
                        .child(row.status),
                )
            })
            .on_click(cx.listener(move |view, _, window, cx| {
                view.activate_row(key.clone(), expanded, window, cx)
            }));
        div()
            .id(row.key.element_id())
            .flex()
            .flex_none()
            .items_center()
            .rounded_md()
            .bg(rgb(if selected {
                theme.active_surface
            } else if machine {
                theme.background
            } else {
                theme.panel
            }))
            .child(item)
            .when(machine, |row_element| {
                let destination = row.key.destination().clone();
                let direct_destination = destination.with_daemon_mode(false);
                let direct_live = self.has_live_direct_session(&direct_destination);
                let direct_active =
                    self.destination.as_ref() == Some(&direct_destination) && direct_live;
                let theme = cx
                    .global::<crate::config::appearance::Appearance>()
                    .palette();
                let connect = button("connect-direct", "Direct", direct_active, theme);
                let add = button("add-workspace", "+", false, theme);
                row_element
                    .pr(ui_px(4.))
                    .gap(ui_px(4.))
                    .child(if can_create {
                        connect.on_click(cx.listener(move |view, _, window, cx| {
                            view.dismiss_overlay(window, cx);
                            view.connect_direct(direct_destination.clone(), window, cx);
                        }))
                    } else {
                        connect.opacity(0.5)
                    })
                    .child(if can_create {
                        add.on_click(cx.listener(move |view, _, window, cx| {
                            view.new_workspace(destination.clone(), window, cx);
                        }))
                    } else {
                        add.opacity(0.5)
                    })
            })
            .when_some(
                match &row.key {
                    RowKey::Direct(destination) => Some(destination.clone()),
                    _ => None,
                },
                |row_element, direct_destination| {
                    let disconnect = div()
                        .id("disconnect-direct")
                        .flex_none()
                        .px(ui_px(6.))
                        .rounded_md()
                        .text_size(ui_px(15.))
                        .text_color(rgb(theme.muted))
                        .child("×");
                    row_element.pr(ui_px(4.)).child(if can_create {
                        disconnect
                            .cursor_pointer()
                            .hover(move |style| {
                                style.bg(rgb(theme.border)).text_color(rgb(theme.text))
                            })
                            .on_click(cx.listener(move |view, _, window, cx| {
                                cx.stop_propagation();
                                view.confirm_disconnect_direct(
                                    direct_destination.clone(),
                                    window,
                                    cx,
                                );
                            }))
                    } else {
                        disconnect.opacity(0.5)
                    })
                },
            )
    }

    fn picker_actions(&self, row: Option<&Row>, cx: &mut Context<Self>) -> Div {
        let theme = cx.global::<Appearance>().palette();
        let mut actions = div()
            .flex()
            .flex_none()
            .gap(ui_px(6.))
            .pt(ui_px(6.))
            .border_t_1()
            .border_color(rgb(theme.border));
        if let Some(RowKey::Direct(destination)) = row.map(|row| &row.key)
            && self.has_live_direct_session(destination)
        {
            let destination = destination.clone();
            let theme = cx
                .global::<crate::config::appearance::Appearance>()
                .palette();
            actions = actions.child(
                button("picker-disconnect-direct", "Disconnect", false, theme).on_click(
                    cx.listener(move |view, _, window, cx| {
                        view.confirm_disconnect_direct(destination.clone(), window, cx);
                    }),
                ),
            );
        }
        if let Some(RowKey::Workspace {
            destination,
            host_id,
            workspace_id,
        }) = row.map(|row| &row.key)
            && self
                .windows
                .tracked_host(destination)
                .is_some_and(|known| known.live)
        {
            let (destination, host_id, workspace_id) =
                (destination.clone(), host_id.clone(), workspace_id.clone());
            let theme = cx
                .global::<crate::config::appearance::Appearance>()
                .palette();
            actions = actions.child(
                button("picker-new-tab", "Open in new tab", false, theme).on_click(cx.listener(
                    move |view, _, window, cx| {
                        let Some(workspace) = view
                            .windows
                            .tracked_host(&destination)
                            .filter(|known| known.live && known.host_id == host_id)
                            .and_then(|known| known.inventory)
                            .and_then(|inventory| {
                                inventory
                                    .workspaces
                                    .iter()
                                    .find(|workspace| workspace.workspace_id == workspace_id)
                                    .cloned()
                            })
                        else {
                            return;
                        };
                        let target = AttachTarget::Workspace {
                            id: workspace_id.clone(),
                            host_id: host_id.clone(),
                            new_tab: Some(format!("Shell {}", workspace.tabs.len() + 1)),
                        };
                        view.dismiss_overlay(window, cx);
                        view.switch_to(destination.clone(), target, window, cx);
                    },
                )),
            );
        }
        let theme = cx
            .global::<crate::config::appearance::Appearance>()
            .palette();
        actions.child(
            button("picker-settings", "Connections…", false, theme).on_click(cx.listener(
                |view, _, window, cx| {
                    view.open_settings(
                        crate::windows::settings::SettingsPage::Connections,
                        window,
                        cx,
                    )
                },
            )),
        )
    }

    pub(in crate::workspace) fn overlay(
        &self,
        panel: impl IntoElement,
        right: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        div()
            .absolute()
            .inset_0()
            .flex()
            .items_start()
            .pt(ui_px(44.))
            .px(ui_px(8.))
            .when(right, |layer| layer.justify_end())
            .child(self.overlay_backdrop(cx))
            .child(panel)
    }

    pub(in crate::workspace) fn overlay_backdrop(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        div()
            .id("overlay-dismiss")
            .absolute()
            .inset_0()
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|view, _, window, cx| {
                    if view.creation.is_some() {
                        view.cancel_creation(window, cx);
                    } else {
                        view.dismiss_overlay(window, cx);
                    }
                    cx.stop_propagation();
                }),
            )
    }
}

impl Picker {
    fn selected_index(&self, rows: &[Row]) -> Option<usize> {
        let selected = self.selected.as_ref()?;
        rows.iter().position(|row| row.key == *selected)
    }
}

pub(in crate::workspace) fn machine_label(destination: &Destination) -> String {
    match destination {
        Destination::Local | Destination::DirectLocal => "Local".into(),
        Destination::Ssh(alias) | Destination::DirectSsh(alias) => {
            format!("SSH · {}", alias.as_str())
        }
        #[cfg(windows)]
        Destination::Wsl(distribution) | Destination::DirectWsl(distribution) => {
            format!("WSL · {}", distribution.as_str())
        }
    }
}

fn matches_query(query: &str, machine: &str, workspace: Option<&str>) -> bool {
    let machine = machine.to_lowercase();
    let workspace = workspace.map(str::to_lowercase);
    query.split_whitespace().all(|word| {
        machine.contains(word) || workspace.as_ref().is_some_and(|name| name.contains(word))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_workspace_does_not_follow_a_reordered_or_replaced_row() {
        let work = Destination::Ssh(SshAlias::new("work".into()).unwrap());
        let lab = Destination::Ssh(SshAlias::new("lab".into()).unwrap());
        let workspace = |destination, host_id: &str| Row {
            key: RowKey::Workspace {
                destination,
                host_id: host_id.into(),
                workspace_id: "same-id".into(),
            },
            title: "Main".into(),
            status: "",
            expanded: false,
        };
        let selected = workspace(work.clone(), "original");
        let picker = Picker {
            selected: Some(selected.key.clone()),
            ..Picker::default()
        };
        assert_eq!(
            picker.selected_index(&[workspace(lab.clone(), "lab"), selected]),
            Some(1)
        );
        assert_eq!(
            picker.selected_index(&[workspace(lab, "lab"), workspace(work, "replacement")]),
            None
        );
    }

    #[test]
    fn direct_row_tracks_its_machine_and_matches_direct_query() {
        let direct_local = RowKey::Direct(Destination::DirectLocal);
        assert_eq!(direct_local.destination(), &Destination::DirectLocal);
        assert_eq!(
            direct_local.element_id(),
            SharedString::from("direct-Local")
        );
        assert!(matches_query("dir", "Local", Some("Direct terminal")));
        assert!(matches_query("loc", "Local", Some("Direct terminal")));
        assert!(!matches_query("prod", "Local", Some("Direct terminal")));
    }

    #[test]
    fn daemon_row_tracks_its_machine_and_matches_daemon_query() {
        let daemon_local = RowKey::Daemon(Destination::Local);
        assert_eq!(daemon_local.destination(), &Destination::Local);
        assert_eq!(
            daemon_local.element_id(),
            SharedString::from("daemon-Local")
        );
        assert!(matches_query("dae", "Local", Some("Corvid daemon")));
        assert!(matches_query("loc", "Local", Some("Corvid daemon")));
        assert!(!matches_query("prod", "Local", Some("Corvid daemon")));
    }

    #[test]
    fn daemon_row_status_covers_known_unprobed_and_workspace_states() {
        let stopped = MachineDaemonState {
            lookup_error: Some(host_watch::DAEMON_NOT_RUNNING),
            ..MachineDaemonState::default()
        };
        assert_eq!(known_daemon_row_status(&stopped), Some("Stopped · Start"));
        assert_eq!(
            expanded_daemon_row_status(&stopped),
            Some("Stopped · Start")
        );
        assert_eq!(
            machine_header_status(&stopped),
            host_watch::DAEMON_NOT_RUNNING
        );

        let uninstalled = MachineDaemonState {
            lookup_error: Some(host_watch::DAEMON_NOT_INSTALLED),
            ..MachineDaemonState::default()
        };
        assert_eq!(
            known_daemon_row_status(&uninstalled),
            Some("Not installed · Install")
        );
        assert_eq!(
            expanded_daemon_row_status(&uninstalled),
            Some("Not installed · Install")
        );

        let auth_error = MachineDaemonState {
            lookup_error: Some("SSH authentication needs attention"),
            ..MachineDaemonState::default()
        };
        assert_eq!(
            known_daemon_row_status(&auth_error),
            Some("SSH authentication needs attention")
        );
        assert_eq!(
            expanded_daemon_row_status(&auth_error),
            Some("SSH authentication needs attention")
        );

        let empty_running = MachineDaemonState {
            daemon_live: true,
            has_inventory: true,
            ..MachineDaemonState::default()
        };
        assert_eq!(
            known_daemon_row_status(&empty_running),
            Some("Running · Open")
        );
        assert_eq!(
            expanded_daemon_row_status(&empty_running),
            Some("Running · Open")
        );
        assert_eq!(machine_header_status(&empty_running), "No workspaces");

        let cached_empty = MachineDaemonState {
            has_inventory: true,
            ..MachineDaemonState::default()
        };
        assert_eq!(known_daemon_row_status(&cached_empty), Some("Reconnect"));
        assert_eq!(expanded_daemon_row_status(&cached_empty), Some("Reconnect"));
        assert_eq!(machine_header_status(&cached_empty), "Cached");

        let unprobed = MachineDaemonState::default();
        assert_eq!(known_daemon_row_status(&unprobed), None);
        assert_eq!(expanded_daemon_row_status(&unprobed), Some("Connect"));
        assert_eq!(machine_header_status(&unprobed), "");

        let loading = MachineDaemonState {
            loading: true,
            ..unprobed
        };
        assert_eq!(known_daemon_row_status(&loading), None);
        assert_eq!(expanded_daemon_row_status(&loading), Some("Connect"));
        assert_eq!(machine_header_status(&loading), "Loading…");

        let with_workspaces = MachineDaemonState {
            daemon_live: true,
            has_inventory: true,
            workspace_count: 2,
            ..MachineDaemonState::default()
        };
        assert_eq!(known_daemon_row_status(&with_workspaces), None);
        assert_eq!(expanded_daemon_row_status(&with_workspaces), None);
        assert_eq!(machine_header_status(&with_workspaces), "Live · detached");

        let connected = MachineDaemonState {
            connected_daemon: true,
            daemon_live: true,
            has_inventory: true,
            workspace_count: 2,
            ..MachineDaemonState::default()
        };
        assert_eq!(known_daemon_row_status(&connected), None);
        assert_eq!(expanded_daemon_row_status(&connected), None);
        assert_eq!(machine_header_status(&connected), "");
    }
}
