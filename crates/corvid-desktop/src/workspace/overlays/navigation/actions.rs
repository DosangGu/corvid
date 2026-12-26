use std::cell::Cell;
use std::ops::Range;

use super::palette::{
    direction, leader_command_for_key, leader_command_from_text, pane_direction, pane_rects,
};
use super::{Command, CommandSource, Overlay};
use crate::workspace::*;
use corvid_core::navigation::{Direction, Rect};
use corvid_protocol::wire::reorder_tab::Placement;
use corvid_protocol::wire::{SplitPane, TabStep};
use gpui::{Bounds, InputHandler, Pixels, Point, ScrollHandle, UTF16Selection, WeakEntity};

impl WorkspaceView {
    pub(in crate::workspace) fn navigation_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = &event.keystroke;
        let is_leader = key.modifiers == gpui::Modifiers::control() && key.key == "]";
        if self.navigation.is_none() && !self.leader {
            if is_leader {
                self.activate_leader(event.is_held, window, cx);
            }
            return;
        }
        if !self.leader && matches!(self.navigation, Some(Overlay::Commands { .. })) {
            self.command_palette_key(event, window, cx);
            return;
        }
        cx.stop_propagation();
        let name = shortcuts::key(key);
        if event.is_held && !self.allows_held_navigation_key(name) {
            return;
        }
        if name == "escape" {
            self.dismiss_overlay(window, cx);
            return;
        }
        if self.leader {
            self.handle_leader_key(key, name, is_leader, window, cx);
            return;
        }
        let Some(overlay) = self.navigation.take() else {
            return;
        };
        if key.modifiers.modified()
            && matches!(overlay, Overlay::Tabs { .. } | Overlay::Panes { .. })
        {
            self.navigation = Some(overlay);
            return;
        }
        match overlay {
            Overlay::Commands { .. } => self.navigation = Some(overlay),
            Overlay::Tabs {
                workspace_id,
                tab_id,
                scroll,
                revealed_index,
            } => {
                self.tab_mode_key(
                    name,
                    workspace_id,
                    tab_id,
                    scroll,
                    revealed_index,
                    window,
                    cx,
                );
                cx.notify();
            }
            Overlay::Panes {
                target,
                scroll,
                revealed_index,
            } => self.pane_mode_key(name, target, scroll, revealed_index, window, cx),
        }
    }

    pub(in crate::workspace) fn complete_terminal_ime_composition(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(selected) = &self.selected
            && let Some(plugin_pane) = self.plugin_panes.get(&selected.pane_id)
            && plugin_pane.read(cx).has_marked_text()
        {
            plugin_pane.update(cx, |view, cx| {
                view.complete_ime_composition(window, cx);
            });
            return;
        }
        if let Some(terminal) = &self.terminal
            && terminal.read(cx).has_marked_text()
        {
            #[cfg(target_os = "macos")]
            terminal.update(cx, |view, cx| {
                view.commit_marked();
                cx.notify();
            });
            shortcuts::complete_ime_composition(window, cx);
        }
    }

    fn activate_leader(&mut self, is_held: bool, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if is_held {
            return;
        }
        self.complete_terminal_ime_composition(window, cx);
        self.set_leader(true, cx);
        cx.notify();
    }

    fn command_palette_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(Overlay::Commands { input, .. }) = &self.navigation else {
            return;
        };
        if input.read(cx).is_composing() {
            return;
        }
        let key = &event.keystroke;
        if key.modifiers.control || key.modifiers.alt || key.modifiers.platform {
            return;
        }
        match shortcuts::key(key) {
            "escape" => {
                cx.stop_propagation();
                self.dismiss_overlay(window, cx);
            }
            "up" => {
                cx.stop_propagation();
                self.move_command_palette_selection(-1, cx);
            }
            "down" => {
                cx.stop_propagation();
                self.move_command_palette_selection(1, cx);
            }
            "enter" => {
                cx.stop_propagation();
                if !event.is_held {
                    self.run_selected_command(window, cx);
                }
            }
            _ => {}
        }
    }

    fn move_command_palette_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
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
            let max_index = len.saturating_sub(1);
            *index = if delta < 0 {
                index.saturating_sub(delta.unsigned_abs())
            } else {
                index.saturating_add(delta as usize).min(max_index)
            };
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

    fn allows_held_navigation_key(&self, name: &str) -> bool {
        allows_held_overlay_key(self.navigation.as_ref(), name)
    }

    fn handle_leader_key(
        &mut self,
        key: &gpui::Keystroke,
        name: &str,
        is_leader: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.set_leader(false, cx);
        if is_leader {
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
        } else if let Some(command) = leader_command_for_key(key) {
            self.run_command(
                Command::Workspace(command),
                CommandSource::Direct,
                window,
                cx,
            );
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
        if let Some(command) = leader_command_from_text(text) {
            self.run_command(
                Command::Workspace(command),
                CommandSource::Direct,
                window,
                cx,
            );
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
                scroll,
                revealed_index,
            } => {
                shortcuts::cancel_ime_composition(window, cx);
                self.tab_mode_key(
                    shortcuts::ime_key(text),
                    workspace_id,
                    tab_id,
                    scroll,
                    revealed_index,
                    window,
                    cx,
                );
                cx.notify();
            }
            Overlay::Panes {
                target,
                scroll,
                revealed_index,
            } => {
                shortcuts::cancel_ime_composition(window, cx);
                self.pane_mode_key(
                    shortcuts::ime_key(text),
                    target,
                    scroll,
                    revealed_index,
                    window,
                    cx,
                );
            }
            Overlay::Commands { .. } => {
                self.navigation = Some(overlay);
            }
        }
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
        let scroll = match self.navigation.take() {
            Some(Overlay::Tabs { scroll, .. }) => scroll,
            other => {
                self.navigation = other;
                ScrollHandle::new()
            }
        };
        self.reorder_tab_step_with_scroll(workspace_id, tab_id, step, scroll, cx);
    }

    fn reorder_tab_step_with_scroll(
        &mut self,
        workspace_id: String,
        tab_id: String,
        step: TabStep,
        scroll: ScrollHandle,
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
            scroll,
            revealed_index: Cell::new(None),
        });
        cx.notify();
    }

    fn pane_mode_key(
        &mut self,
        name: &str,
        mut target: ViewSelection,
        scroll: ScrollHandle,
        revealed_index: Cell<Option<usize>>,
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
        self.navigation = Some(Overlay::Panes {
            target,
            scroll,
            revealed_index,
        });
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn tab_mode_key(
        &mut self,
        key: &str,
        workspace_id: String,
        mut tab_id: String,
        scroll: ScrollHandle,
        revealed_index: Cell<Option<usize>>,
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
                self.reorder_tab_step_with_scroll(workspace_id, tab_id, step, scroll, cx);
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
            scroll,
            revealed_index,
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

pub(in crate::workspace) struct NavigationInput {
    view: WeakEntity<WorkspaceView>,
    bounds: Bounds<Pixels>,
}

impl NavigationInput {
    pub(in crate::workspace) fn new(
        view: WeakEntity<WorkspaceView>,
        bounds: Bounds<Pixels>,
    ) -> Self {
        Self { view, bounds }
    }
}

impl InputHandler for NavigationInput {
    fn text_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        _adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<UTF16Selection> {
        None
    }

    fn marked_text_range(&mut self, _window: &mut Window, _cx: &mut App) -> Option<Range<usize>> {
        None
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut App) {}

    fn replace_text_in_range(
        &mut self,
        _range_utf16: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(view) = self.view.upgrade() {
            view.update(cx, |view, cx| view.navigation_text(text, window, cx));
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range_utf16: Option<Range<usize>>,
        new_text: &str,
        _new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(view) = self.view.upgrade() {
            view.update(cx, |view, cx| view.navigation_text(new_text, window, cx));
        }
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<Bounds<Pixels>> {
        Some(self.bounds)
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<usize> {
        None
    }

    fn accepts_text_input(&mut self, _window: &mut Window, cx: &mut App) -> bool {
        self.view.upgrade().is_some_and(|view| {
            let view = view.read(cx);
            view.leader
                || matches!(
                    view.navigation,
                    Some(Overlay::Tabs { .. } | Overlay::Panes { .. })
                )
        })
    }

    // Keep printable leader/tab/pane shortcuts on keyDown so macOS IMK does not
    // buffer Korean/CJK jamo across overlay transitions.
    fn prefers_ime_for_printable_keys(&mut self, _window: &mut Window, _cx: &mut App) -> bool {
        false
    }
}

fn allows_held_overlay_key(overlay: Option<&Overlay>, name: &str) -> bool {
    matches!(name, "left" | "right" | "up" | "down" | "backspace")
        || matches!(
            (overlay, name),
            (Some(Overlay::Tabs { .. }), "h" | "l" | "[" | "]")
                | (Some(Overlay::Panes { .. }), "h" | "j" | "k" | "l")
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_held_overlay_key_matches_overlay_mode_and_direction() {
        let tabs = Overlay::Tabs {
            workspace_id: "ws-1".into(),
            tab_id: "tab-1".into(),
            scroll: ScrollHandle::new(),
            revealed_index: Cell::new(None),
        };
        let panes = Overlay::Panes {
            target: ViewSelection {
                workspace_id: "ws-1".into(),
                tab_id: "tab-1".into(),
                pane_id: "pane-1".into(),
            },
            scroll: ScrollHandle::new(),
            revealed_index: Cell::new(None),
        };

        for arrow in ["left", "right", "up", "down", "backspace"] {
            assert!(allows_held_overlay_key(None, arrow));
            assert!(allows_held_overlay_key(Some(&tabs), arrow));
            assert!(allows_held_overlay_key(Some(&panes), arrow));
        }
        assert!(allows_held_overlay_key(Some(&tabs), "h"));
        assert!(allows_held_overlay_key(Some(&tabs), "l"));
        assert!(allows_held_overlay_key(Some(&tabs), "["));
        assert!(allows_held_overlay_key(Some(&tabs), "]"));
        assert!(!allows_held_overlay_key(Some(&tabs), "j"));
        assert!(!allows_held_overlay_key(Some(&tabs), "k"));

        assert!(allows_held_overlay_key(Some(&panes), "h"));
        assert!(allows_held_overlay_key(Some(&panes), "j"));
        assert!(allows_held_overlay_key(Some(&panes), "k"));
        assert!(allows_held_overlay_key(Some(&panes), "l"));
        assert!(!allows_held_overlay_key(Some(&panes), "["));
        assert!(!allows_held_overlay_key(None, "h"));
        assert!(!allows_held_overlay_key(None, "enter"));
    }
}
