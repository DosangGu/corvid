use std::ops::Range;

use super::palette::{
    direction, leader_entry_for_key, leader_entry_from_text, pane_direction, pane_rects,
};
use super::{Command, LeaderEntry, Overlay};
use crate::workspace::*;
use corvid_core::navigation::{Direction, Rect};
use corvid_extension_host::{PluginLauncherItemState, PluginPermission};
use corvid_protocol::wire::reorder_tab::Placement;
use corvid_protocol::wire::{SplitPane, TabStep};
use gpui::{Bounds, EntityInputHandler, Pixels, Point, UTF16Selection};

impl WorkspaceView {
    pub(in crate::workspace) fn navigation_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = &event.keystroke;
        let leader = key.modifiers == gpui::Modifiers::control() && key.key == "]";
        if self.navigation.is_none() && !self.leader {
            if leader {
                cx.stop_propagation();
                if !event.is_held {
                    if self
                        .terminal
                        .as_ref()
                        .is_some_and(|terminal| terminal.read(cx).has_marked_text())
                    {
                        shortcuts::complete_ime_composition(window, cx);
                    }
                    self.set_leader(true, cx);
                    cx.notify();
                }
            }
            return;
        }
        if !self.leader
            && let Some(Overlay::Commands { input, .. }) = &self.navigation
        {
            if input.read(cx).is_composing() {
                return;
            }
            let no_cmd_mods =
                !key.modifiers.control && !key.modifiers.alt && !key.modifiers.platform;
            match shortcuts::key(key) {
                "escape" if no_cmd_mods => {
                    cx.stop_propagation();
                    self.dismiss_overlay(window, cx);
                }
                "up" if no_cmd_mods => {
                    cx.stop_propagation();
                    let (query_text, recent_count) =
                        if let Some(Overlay::Commands { query, .. }) = &self.navigation {
                            let items = self.commands(query, cx);
                            let recent_count = items
                                .iter()
                                .take_while(|entry| entry.matched.recent)
                                .count();
                            (query.clone(), recent_count)
                        } else {
                            (String::new(), 0)
                        };
                    if let Some(Overlay::Commands { index, scroll, .. }) = &mut self.navigation {
                        *index = index.saturating_sub(1);
                        if *index == 0 {
                            scroll.scroll_to_top_of_item(0);
                        } else {
                            scroll.scroll_to_item(super::palette::command_row_dom_index(
                                *index,
                                &query_text,
                                recent_count,
                            ));
                        }
                    }
                    cx.notify();
                }
                "down" if no_cmd_mods => {
                    cx.stop_propagation();
                    let (query_text, len, recent_count) =
                        if let Some(Overlay::Commands { query, .. }) = &self.navigation {
                            let items = self.commands(query, cx);
                            let recent_count = items
                                .iter()
                                .take_while(|entry| entry.matched.recent)
                                .count();
                            (query.clone(), items.len(), recent_count)
                        } else {
                            (String::new(), 0, 0)
                        };
                    if let Some(Overlay::Commands { index, scroll, .. }) = &mut self.navigation {
                        *index = (*index + 1).min(len.saturating_sub(1));
                        if *index == 0 {
                            scroll.scroll_to_top_of_item(0);
                        } else {
                            scroll.scroll_to_item(super::palette::command_row_dom_index(
                                *index,
                                &query_text,
                                recent_count,
                            ));
                        }
                    }
                    cx.notify();
                }
                "enter" if no_cmd_mods => {
                    cx.stop_propagation();
                    if !event.is_held {
                        self.run_selected_command(window, cx);
                    }
                }
                _ => return,
            }
            return;
        }
        cx.stop_propagation();
        let name = shortcuts::key(key);
        if event.is_held
            && !matches!(name, "left" | "right" | "up" | "down" | "backspace")
            && !matches!(
                (&self.navigation, name),
                (Some(Overlay::Tabs { .. }), "h" | "l" | "[" | "]")
                    | (Some(Overlay::Panes(_)), "h" | "j" | "k" | "l")
            )
        {
            return;
        }
        if name == "escape" {
            self.dismiss_overlay(window, cx);
            return;
        }
        if self.leader {
            self.set_leader(false, cx);
            if leader {
                if let (Some(session), Some(view)) = (&self.session, &self.selected) {
                    for _ in 0..2 {
                        session.send(&view.pane_id, vec![corvid_core::KEY_LEADER], false);
                    }
                }
            } else if let Some(direction) = direction(name) {
                if let Some((view, _)) = self.navigation_target()
                    && let Some(target) = self.neighbor(&view, direction)
                {
                    self.select(target, false, window, cx);
                }
            } else if let Some(entry) = leader_entry_for_key(key, &self.extensions) {
                match entry {
                    LeaderEntry::Core(command) => {
                        self.run_command(Command::Workspace(command), window, cx);
                    }
                    LeaderEntry::Plugin {
                        plugin_id,
                        action_id,
                        ..
                    } => {
                        self.invoke_plugin_action(
                            &plugin_id,
                            &action_id,
                            corvid_extension_host::ActionOrigin::Command,
                            window,
                            cx,
                        );
                    }
                }
            }
            cx.notify();
            return;
        }
        let Some(overlay) = self.navigation.take() else {
            return;
        };
        if key.modifiers.modified()
            && matches!(
                overlay,
                Overlay::Tabs { .. } | Overlay::Panes(_) | Overlay::PluginLauncher { .. }
            )
        {
            self.navigation = Some(overlay);
            return;
        }
        match overlay {
            Overlay::Commands { .. } => {
                self.navigation = Some(overlay);
                return;
            }
            Overlay::PluginLauncher {
                plugin_id,
                title,
                subtitle,
                leader_key,
                items,
                index,
            } => {
                self.plugin_launcher_mode_key(
                    name, plugin_id, title, subtitle, leader_key, items, index, window, cx,
                );
                return;
            }
            Overlay::Tabs {
                workspace_id,
                tab_id,
            } => {
                self.tab_mode_key(name, workspace_id, tab_id, window, cx);
            }
            Overlay::Panes(target) => {
                self.pane_mode_key(name, target, window, cx);
                return;
            }
        }
        cx.notify();
    }

    pub(in crate::workspace) fn leader_text(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.leader || text.is_empty() {
            return;
        }
        self.set_leader(false, cx);
        if let Some(entry) = leader_entry_from_text(text, &self.extensions) {
            match entry {
                LeaderEntry::Core(command) => {
                    self.run_command(Command::Workspace(command), window, cx);
                }
                LeaderEntry::Plugin {
                    plugin_id,
                    action_id,
                    ..
                } => {
                    self.invoke_plugin_action(
                        &plugin_id,
                        &action_id,
                        corvid_extension_host::ActionOrigin::Command,
                        window,
                        cx,
                    );
                }
            }
        }
        cx.notify();
    }

    pub(in crate::workspace) fn navigation_text(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if text.is_empty() {
            return;
        }
        if self.leader {
            shortcuts::cancel_ime_composition(window, cx);
            self.leader_text(text, window, cx);
            return;
        }
        let Some(overlay) = self.navigation.take() else {
            return;
        };
        match overlay {
            Overlay::Tabs {
                workspace_id,
                tab_id,
            } => {
                shortcuts::cancel_ime_composition(window, cx);
                self.tab_mode_key(shortcuts::ime_key(text), workspace_id, tab_id, window, cx);
                cx.notify();
            }
            Overlay::Panes(target) => {
                shortcuts::cancel_ime_composition(window, cx);
                self.pane_mode_key(shortcuts::ime_key(text), target, window, cx);
            }
            Overlay::PluginLauncher {
                plugin_id,
                title,
                subtitle,
                leader_key,
                items,
                index,
            } => {
                shortcuts::cancel_ime_composition(window, cx);
                self.plugin_launcher_mode_key(
                    shortcuts::ime_key(text),
                    plugin_id,
                    title,
                    subtitle,
                    leader_key,
                    items,
                    index,
                    window,
                    cx,
                );
            }
            Overlay::Commands { .. } => {
                self.navigation = Some(overlay);
            }
        }
    }

    pub(in crate::workspace) fn launch_plugin_item(
        &mut self,
        plugin_id: &str,
        item: &PluginLauncherItemState,
        target: Target,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self
            .extensions
            .has_permission(plugin_id, PluginPermission::ActionLaunchPane)
        {
            self.set_error(
                format!("Plugin '{plugin_id}' lacks action.launch_pane permission."),
                cx,
            );
            return;
        }
        let valid_launch =
            !item.argv.is_empty() && corvid_protocol::valid_launcher_argv(&item.argv);
        if !valid_launch {
            self.set_error(
                format!("Plugin '{plugin_id}' provided an invalid launch command."),
                cx,
            );
            return;
        }
        self.clear_error();
        self.dismiss_overlay(window, cx);
        self.create_with_launch(target, item.argv.clone());
    }

    #[expect(clippy::too_many_arguments)]
    fn plugin_launcher_mode_key(
        &mut self,
        name: &str,
        plugin_id: String,
        title: String,
        subtitle: Option<String>,
        leader_key: Option<String>,
        items: Vec<PluginLauncherItemState>,
        mut index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = items.len();
        if count == 0 {
            cx.notify();
            return;
        }
        index = index.min(count - 1);
        let selected = items[index].clone();
        match name {
            "up" | "k" => index = index.saturating_sub(1),
            "down" | "j" => index = (index + 1).min(count - 1),
            "enter" => {
                self.launch_plugin_item(
                    &plugin_id,
                    &selected,
                    Target::TabLabel(String::new()),
                    window,
                    cx,
                );
                return;
            }
            "r" => {
                self.launch_plugin_item(
                    &plugin_id,
                    &selected,
                    Target::SplitAxis(SplitAxis::Horizontal as i32),
                    window,
                    cx,
                );
                return;
            }
            "d" => {
                self.launch_plugin_item(
                    &plugin_id,
                    &selected,
                    Target::SplitAxis(SplitAxis::Vertical as i32),
                    window,
                    cx,
                );
                return;
            }
            _ => {}
        }
        self.navigation = Some(Overlay::PluginLauncher {
            plugin_id,
            title,
            subtitle,
            leader_key,
            items,
            index,
        });
        cx.notify();
    }

    pub(in crate::workspace) fn focus_pane_target(
        &mut self,
        target: ViewSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_overlay(window, cx);
        self.select(target, false, window, cx);
    }

    pub(in crate::workspace) fn split_pane_target(
        &mut self,
        target: ViewSelection,
        axis: SplitAxis,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_overlay(window, cx);
        let axis = axis as i32;
        if self.selected.as_ref() == Some(&target) {
            self.create(Target::SplitAxis(axis));
        } else {
            self.create(Target::SplitPane(SplitPane {
                pane_id: target.pane_id,
                axis,
            }));
        }
    }

    pub(in crate::workspace) fn focus_tab(
        &mut self,
        workspace_id: &str,
        tab_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((selected, inventory)) = self.navigation_target() else {
            self.dismiss_overlay(window, cx);
            return;
        };
        let Some(workspace) = inventory.workspaces.iter().find(|workspace| {
            workspace.workspace_id == workspace_id && workspace_id == selected.workspace_id
        }) else {
            self.dismiss_overlay(window, cx);
            return;
        };
        if let Some((target, open)) = workspace
            .tabs
            .iter()
            .find(|tab| tab.tab_id == tab_id)
            .and_then(|tab| self.choose(workspace, tab, &inventory))
        {
            self.dismiss_overlay(window, cx);
            self.open_pane(target.clone(), open, window, cx);
            if !open
                && target.tab_id != selected.tab_id
                && self.session.as_ref().is_some_and(Session::is_changing)
            {
                self.pending_preview_tab = Some((target.workspace_id, target.tab_id));
            }
        }
    }

    pub(in crate::workspace) fn new_tab_from_overlay(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_overlay(window, cx);
        self.create(Target::TabLabel(String::new()));
    }

    pub(in crate::workspace) fn reorder_tab_step(
        &mut self,
        workspace_id: String,
        tab_id: String,
        step: TabStep,
        cx: &mut Context<Self>,
    ) {
        if let Some(session) = &self.session
            && let Some(view) = session.tab_reorder_view()
        {
            session.reorder_tab(
                &view,
                workspace_id.clone(),
                tab_id.clone(),
                Placement::Step(step as i32),
            );
        }
        self.navigation = Some(Overlay::Tabs {
            workspace_id,
            tab_id,
        });
        cx.notify();
    }

    fn pane_mode_key(
        &mut self,
        name: &str,
        mut target: ViewSelection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match name {
            "enter" => {
                self.focus_pane_target(target, window, cx);
                return;
            }
            "r" | "d" => {
                let axis = if name == "r" {
                    SplitAxis::Horizontal
                } else {
                    SplitAxis::Vertical
                };
                self.split_pane_target(target, axis, window, cx);
                return;
            }
            "x" => {
                if self.close_highlighted(
                    CloseView {
                        workspace_id: target.workspace_id.clone(),
                        tab_id: Some(target.tab_id.clone()),
                        pane_id: Some(target.pane_id.clone()),
                        ..Default::default()
                    },
                    window,
                    cx,
                ) {
                    return;
                }
            }
            key => {
                if let Some(next) =
                    pane_direction(key).and_then(|direction| self.neighbor(&target, direction))
                {
                    target = next;
                }
            }
        }
        self.navigation = Some(Overlay::Panes(target));
        cx.notify();
    }

    fn tab_mode_key(
        &mut self,
        key: &str,
        workspace_id: String,
        mut tab_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((selected, inventory)) = self.navigation_target() else {
            self.dismiss_overlay(window, cx);
            return;
        };
        let Some(workspace) = inventory.workspaces.iter().find(|workspace| {
            workspace.workspace_id == workspace_id && workspace_id == selected.workspace_id
        }) else {
            self.dismiss_overlay(window, cx);
            return;
        };
        let index = workspace.tabs.iter().position(|tab| tab.tab_id == tab_id);
        match key {
            "enter" => {
                self.focus_tab(&workspace_id, &tab_id, window, cx);
                return;
            }
            "n" => {
                self.new_tab_from_overlay(window, cx);
                return;
            }
            "r" if self
                .session
                .as_ref()
                .is_some_and(|session| session.ui().inventory_ready) =>
            {
                self.rename_tab_from_overlay(&workspace_id, &tab_id, window, cx);
                return;
            }
            "x" if index.is_some() => {
                if self.close_highlighted(
                    CloseView {
                        workspace_id: workspace_id.clone(),
                        tab_id: Some(tab_id.clone()),
                        ..Default::default()
                    },
                    window,
                    cx,
                ) {
                    return;
                }
            }
            "[" | "]" if index.is_some() => {
                let step = if key == "[" {
                    TabStep::Left
                } else {
                    TabStep::Right
                };
                self.reorder_tab_step(workspace_id, tab_id, step, cx);
                return;
            }
            "h" | "left" | "up" | "l" | "right" | "down" => {
                if let Some(index) = index.or_else(|| {
                    workspace
                        .tabs
                        .iter()
                        .position(|tab| tab.tab_id == selected.tab_id)
                }) {
                    let next = if matches!(key, "h" | "left" | "up") {
                        index.saturating_sub(1)
                    } else {
                        (index + 1).min(workspace.tabs.len() - 1)
                    };
                    tab_id = workspace.tabs[next].tab_id.clone();
                }
            }
            _ => {}
        }
        self.navigation = Some(Overlay::Tabs {
            workspace_id,
            tab_id,
        });
    }

    pub(in crate::workspace) fn close_highlighted(
        &mut self,
        mut target: CloseView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(session) = self.session.clone().filter(|session| {
            let ui = session.ui();
            ui.can_close()
                && ui.selected.as_ref().is_some_and(|active| {
                    active.workspace_id == target.workspace_id
                        && (target.pane_id.is_none()
                            || target.tab_id.as_ref() == Some(&active.tab_id))
                })
        }) else {
            return false;
        };
        target.expected_view_revision = Some(session.view_revision());
        self.dismiss_overlay(window, cx);
        session.close(target);
        true
    }

    fn neighbor(&self, view: &ViewSelection, direction: Direction) -> Option<ViewSelection> {
        let (_, inventory) = self.navigation_target()?;
        let tab = inventory
            .workspaces
            .iter()
            .find(|ws| ws.workspace_id == view.workspace_id)?
            .tabs
            .iter()
            .find(|tab| tab.tab_id == view.tab_id)?;
        let mut panes = Vec::new();
        pane_rects(tab, 0, Rect::UNIT, &mut panes);
        let index = Rect::neighbor(&panes, &view.pane_id.as_str(), direction)?;
        Some(ViewSelection {
            pane_id: panes[index].0.into(),
            ..view.clone()
        })
    }
}

impl EntityInputHandler for WorkspaceView {
    fn text_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        _actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        None
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        None
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {}

    fn paste(&mut self, _item: gpui::ClipboardItem, _window: &mut Window, _cx: &mut Context<Self>) {
    }

    fn replace_text_in_range(
        &mut self,
        _range_utf16: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.navigation_text(text, window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range_utf16: Option<Range<usize>>,
        new_text: &str,
        _new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.navigation_text(new_text, window, cx);
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(bounds)
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }

    fn accepts_text_input(&self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        self.leader
            || matches!(
                self.navigation,
                Some(Overlay::Tabs { .. } | Overlay::Panes(_) | Overlay::PluginLauncher { .. })
            )
    }
}
