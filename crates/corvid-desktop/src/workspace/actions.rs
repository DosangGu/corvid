use super::*;

impl WorkspaceView {
    pub(super) fn select(
        &mut self,
        target: ViewSelection,
        open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.pending_pane_pointer = None;
        self.pending_preview_tab = None;
        self.pending_select = None;
        if let Some(session) = &self.session
            && session.ui().connected
        {
            let ui = session.ui();
            if ui.changing {
                self.pending_select = Some((target, open));
                return false;
            }
            if ui.selected.as_ref() != Some(&target)
                && let Some(inventory) = &ui.inventory
                && inventory.has_writer(&target)
                && let Some(terminal) = inventory
                    .terminals
                    .iter()
                    .find(|terminal| terminal.location.as_ref() == Some(&target))
                && let (Some(destination), Some(host_id)) = (self.destination.clone(), ui.host_id)
            {
                self.switch_to(
                    destination,
                    AttachTarget::Takeover {
                        view: target,
                        host_id,
                        terminal_id: terminal.terminal_id.clone(),
                    },
                    window,
                    cx,
                );
                return false;
            }
            session.select(target, open);
            self.focus_terminal(window, cx);
            cx.notify();
            return true;
        }
        if let Some(destination) = self.destination.clone() {
            self.switch_to(destination, AttachTarget::Pane(target, open), window, cx);
        }
        false
    }

    pub(super) fn open_pane(
        &mut self,
        target: ViewSelection,
        open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if open
            && let Some(destination) = self.destination.clone()
            && let Some(ui) = self.session.as_ref().map(Session::ui)
            && ui.recovery_supported
            && let Some(host_id) = ui.host_id
        {
            self.switch_to(
                destination,
                AttachTarget::OpenPane {
                    view: target,
                    host_id,
                },
                window,
                cx,
            );
        } else {
            self.select(target, open, window, cx);
        }
    }

    pub(super) fn open_workspace(
        &mut self,
        destination: Destination,
        host_id: String,
        id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.destination.as_ref() == Some(&destination)
            && let Some(ui) = self.session.as_ref().map(Session::ui).filter(Ui::can_write)
        {
            if ui.host_id.as_ref() == Some(&host_id)
                && ui.inventory_ready
                && let Some(inventory) = ui.inventory
                && let Some(workspace) = inventory
                    .workspaces
                    .iter()
                    .find(|workspace| workspace.workspace_id == id)
                && let Some((target, open)) =
                    self.choose_workspace(&destination, &host_id, workspace, &inventory)
            {
                self.open_pane(target, open, window, cx);
            }
            return;
        }
        let target = AttachTarget::Workspace {
            id,
            host_id,
            new_tab: None,
        };
        self.switch_to(destination, target, window, cx);
    }

    fn choose_workspace(
        &self,
        destination: &Destination,
        host_id: &str,
        workspace: &WorkspaceState,
        inventory: &Inventory,
    ) -> Option<(ViewSelection, bool)> {
        let target = destination.saved_target();
        let id = &workspace.workspace_id;
        let remembered = self
            .preferred_tabs
            .get(id)
            .and_then(|tab_id| {
                let view = ViewSelection {
                    workspace_id: id.clone(),
                    tab_id: tab_id.clone(),
                    pane_id: self.preferred_panes.get(tab_id)?.clone(),
                };
                SavedView::new(target.clone(), host_id, &view).ok()
            })
            .or_else(|| self.store.for_workspace(&target, host_id, id));
        if let Some(view) = remembered.and_then(|saved| {
            saved.preferred_pane(workspace, |view| {
                inventory.live(view)
                    && (self.selected.as_ref() == Some(view) || !inventory.has_writer(view))
            })
        }) {
            return Some((view, false));
        }
        self.choose(workspace, workspace.tabs.first()?, inventory)
    }

    pub(super) fn create(&self, target: Target) {
        if let Some(session) = &self.session {
            session.create(target);
        }
    }

    pub(super) fn create_with_launch(&self, target: Target, argv: Vec<String>) {
        if let Some(session) = &self.session {
            session.create_with_launch(target, argv);
        }
    }

    pub(super) fn clear_pane_cold_snapshot(&mut self, pane_id: uuid::Uuid, cx: &mut Context<Self>) {
        if !self.clearing_snapshots.insert(pane_id) {
            return;
        }
        let Some((endpoint, _)) = self.current_daemon_endpoint() else {
            self.clearing_snapshots.remove(&pane_id);
            return;
        };
        cx.notify();

        let (send, receive) = oneshot::channel();
        if let Err(error) = crate::connection::inventory_runtime::start(
            "corvid-desktop-clear-snapshot",
            move || async move {
                let outcome = match crate::connection::inventory_runtime::timeout(
                    Duration::from_secs(10),
                    endpoint.clear_snapshots(Some(pane_id)),
                )
                .await
                {
                    Ok(result) => {
                        result.map_err(|error| crate::error_format::format_desktop_error(&error))
                    }
                    Err(_) => Err(String::from("Timed out clearing saved scrollback.")),
                };
                let _ = send.send(outcome);
            },
        ) {
            self.clearing_snapshots.remove(&pane_id);
            self.set_error(
                format!(
                    "Failed to clear saved scrollback: {}",
                    crate::error_format::format_desktop_error(&error)
                ),
                cx,
            );
            return;
        }

        cx.spawn(async move |view, cx| {
            let outcome = receive.await;
            let _ = view.update(cx, |view, cx| {
                view.clearing_snapshots.remove(&pane_id);
                match outcome {
                    Ok(Ok(_)) => cx.notify(),
                    Ok(Err(message)) => {
                        view.set_error(format!("Failed to clear saved scrollback: {message}"), cx);
                    }
                    Err(_) => {
                        view.set_error(String::from("Snapshot clear request was canceled."), cx);
                    }
                }
            });
        })
        .detach();
    }

    pub(super) fn disconnect_others(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.session.clone().filter(|session| {
            let ui = session.ui();
            ui.can_write() && ui.session_clients_supported && !ui.changing
        }) else {
            return;
        };
        let revision = session.view_revision();
        let reply = window.prompt(
            PromptLevel::Warning,
            "Disconnect other clients?",
            Some("Applies to the current workspace.\nShells and agents keep running."),
            &["Cancel", "Disconnect"],
            cx,
        );
        cx.spawn(async move |view, cx| {
            if reply.await == Ok(1) {
                let _ = view.update(cx, |view, _| {
                    view.last_ui_message = None;
                });
                session.disconnect_others(revision);
            }
        })
        .detach();
    }

    pub(super) fn close_button(
        id: &'static str,
        title: &'static str,
        target: CloseView,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = cx.global::<Appearance>().palette();
        div()
            .id(id)
            .flex_none()
            .px(ui_px(6.))
            .rounded_md()
            .text_size(ui_px(15.))
            .text_color(rgb(theme.muted))
            .cursor_pointer()
            .hover(move |style| style.bg(rgb(theme.border)).text_color(rgb(theme.text)))
            .child("×")
            .on_click(cx.listener(move |view, _, window, cx| {
                cx.stop_propagation();
                view.confirm_close(title, target.clone(), window, cx);
            }))
    }

    pub(super) fn close_now(&self, mut target: CloseView) {
        let Some(session) = self
            .session
            .clone()
            .filter(|session| session.ui().can_close())
        else {
            return;
        };
        target.expected_view_revision = Some(session.view_revision());
        session.close(target);
    }

    pub(super) fn confirm_close(
        &self,
        title: &str,
        mut target: CloseView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self
            .session
            .clone()
            .filter(|session| session.ui().can_close())
        else {
            return;
        };
        let ui = session.ui();
        if target_has_only_inactive_panes(&ui, &target) {
            self.close_now(target);
            return;
        }
        target.expected_view_revision = Some(session.view_revision());
        let end = PromptButton::ok("End terminals");
        let cancel = PromptButton::cancel("Cancel");
        let (buttons, confirm_index) = if target.tab_id.is_some() {
            ([end, cancel], 0)
        } else {
            ([cancel, end], 1)
        };
        let detail = if session.ui().direct_mode {
            "The selected terminals and their jobs will stop."
        } else {
            "The selected terminals and their jobs will stop.\nTo keep them running, use Detach or close the window."
        };
        let reply = window.prompt(PromptLevel::Warning, title, Some(detail), &buttons, cx);
        cx.spawn(async move |_, _| {
            if reply.await == Ok(confirm_index) {
                session.close(target);
            }
        })
        .detach();
    }

    pub(super) fn confirm_restart_panes(
        &self,
        title: &str,
        targets: Vec<ViewSelection>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if targets.is_empty() {
            return;
        }
        let Some(session) = self
            .session
            .clone()
            .filter(|session| session.ui().can_restart())
        else {
            return;
        };
        let restart = PromptButton::ok("Restart pane");
        let cancel = PromptButton::cancel("Cancel");
        let reply = window.prompt(
            PromptLevel::Warning,
            title,
            Some("Running processes in the selected pane(s) will stop and a fresh shell will start on the updated terminal host."),
            &[cancel, restart],
            cx,
        );
        cx.spawn(async move |_, _| {
            if reply.await == Ok(1) {
                for target in targets {
                    session.restart_terminal(target);
                }
            }
        })
        .detach();
    }

    pub(super) fn choose(
        &self,
        workspace: &WorkspaceState,
        tab: &TabState,
        inventory: &Inventory,
    ) -> Option<(ViewSelection, bool)> {
        let mut panes = tab.nodes.iter().filter_map(|node| match &node.body {
            Some(Node::PaneId(pane)) => Some(ViewSelection {
                workspace_id: workspace.workspace_id.clone(),
                tab_id: tab.tab_id.clone(),
                pane_id: pane.clone(),
            }),
            _ => None,
        });
        let first = panes.next()?;
        let preferred = self.preferred_panes.get(&tab.tab_id);
        let mut live: Vec<_> = std::iter::once(first.clone())
            .chain(panes)
            .filter(|pane| inventory.live(pane))
            .collect();
        let available = |pane: &ViewSelection| {
            self.selected.as_ref() == Some(pane) || !inventory.has_writer(pane)
        };
        if let Some(index) = live
            .iter()
            .position(|pane| preferred == Some(&pane.pane_id) && available(pane))
            .or_else(|| live.iter().position(available))
        {
            return Some((live.swap_remove(index), false));
        }
        Some(
            live.into_iter()
                .next()
                .map_or((first, true), |pane| (pane, false)),
        )
    }

    pub(super) fn key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if shortcuts::is_windows_close_shortcut(&event.keystroke) {
            cx.stop_propagation();
            if !event.is_held {
                self.windows.close_window(window, cx);
            }
            return;
        }
        if self.creation.is_some() {
            self.creation_key(event, window, cx);
            return;
        }
        if appearance::terminal_shortcut(event, window, cx) {
            return;
        }
        if self.naming.is_some() {
            self.naming_key(event, window, cx);
            return;
        }
        if shortcuts::is_command_palette_shortcut(&event.keystroke) {
            cx.stop_propagation();
            if !event.is_held {
                if matches!(self.navigation, Some(navigation::Overlay::Commands { .. })) {
                    self.dismiss_overlay(window, cx);
                } else {
                    if self
                        .terminal
                        .as_ref()
                        .is_some_and(|terminal| terminal.read(cx).has_marked_text())
                    {
                        shortcuts::complete_ime_composition(window, cx);
                    }
                    self.show_commands(window, cx);
                }
            }
            return;
        }
        if self.switcher_open {
            self.switcher_key(event, window, cx);
            return;
        }
        if self.menu_open {
            self.menu_key(event, window, cx);
            return;
        }
        self.navigation_key(event, window, cx);
    }

    pub(super) fn cycle_tab(&mut self, reverse: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some((selected, inventory)) = self.navigation_target() else {
            return;
        };
        let Some(workspace) = inventory
            .workspaces
            .iter()
            .find(|ws| ws.workspace_id == selected.workspace_id)
        else {
            return;
        };
        let Some(index) = workspace
            .tabs
            .iter()
            .position(|tab| tab.tab_id == selected.tab_id)
        else {
            return;
        };
        let len = workspace.tabs.len();
        let tab = &workspace.tabs[(index + if reverse { len - 1 } else { 1 }) % len];
        if let Some((target, open)) = self.choose(workspace, tab, &inventory) {
            self.open_pane(target, open, window, cx);
        }
    }
}

pub(super) fn target_has_only_inactive_panes(ui: &Ui, target: &CloseView) -> bool {
    if !ui.inventory_ready {
        return false;
    }
    let Some(inventory) = ui.inventory.as_ref() else {
        return false;
    };
    if let Some(pane_id) = target.pane_id.as_deref() {
        let Some(tab_id) = target.tab_id.as_deref() else {
            return false;
        };
        return !inventory.has_running_terminal_in_pane(&ViewSelection {
            workspace_id: target.workspace_id.clone(),
            tab_id: tab_id.to_owned(),
            pane_id: pane_id.to_owned(),
        });
    }
    if let Some(tab_id) = target.tab_id.as_deref() {
        return !inventory.has_running_terminal_in_tab(&target.workspace_id, tab_id);
    }
    !inventory.has_running_terminal_in_workspace(&target.workspace_id)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use corvid_protocol::wire::{TerminalExitStatus, TerminalState};

    use super::*;

    fn terminal_at(id: &str, ws: &str, tab: &str, pane: &str, exited: bool) -> TerminalState {
        TerminalState {
            terminal_id: id.into(),
            location: Some(ViewSelection {
                workspace_id: ws.into(),
                tab_id: tab.into(),
                pane_id: pane.into(),
            }),
            exit_status: exited.then_some(TerminalExitStatus {
                exit_code: 1,
                signal: None,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn target_has_only_inactive_panes_handles_running_exited_and_unready_targets() {
        let mut ui = super::super::chrome::banners::test_ui(true, false, "");
        ui.inventory = Some(Arc::new(Inventory {
            terminals: vec![
                terminal_at("t-run", "w1", "t1", "p1", false),
                terminal_at("t-mix-run", "w1", "t2", "p2", false),
                terminal_at("t-mix-exit", "w1", "t2", "p3", true),
                terminal_at("t-dead-1", "w1", "t3", "p4", true),
                terminal_at("t-dead-2", "w1", "t3", "p5", true),
                terminal_at("t-other-dead", "w2", "t4", "p6", true),
            ],
            ..Default::default()
        }));

        // Running pane vs held-exited pane vs empty pane.
        assert!(!target_has_only_inactive_panes(
            &ui,
            &CloseView {
                workspace_id: "w1".into(),
                tab_id: Some("t1".into()),
                pane_id: Some("p1".into()),
                ..Default::default()
            }
        ));
        assert!(target_has_only_inactive_panes(
            &ui,
            &CloseView {
                workspace_id: "w1".into(),
                tab_id: Some("t2".into()),
                pane_id: Some("p3".into()),
                ..Default::default()
            }
        ));
        assert!(target_has_only_inactive_panes(
            &ui,
            &CloseView {
                workspace_id: "w1".into(),
                tab_id: Some("t3".into()),
                pane_id: Some("p-empty".into()),
                ..Default::default()
            }
        ));

        // Pane id without tab id is malformed and requires normal close path.
        assert!(!target_has_only_inactive_panes(
            &ui,
            &CloseView {
                workspace_id: "w1".into(),
                tab_id: None,
                pane_id: Some("p3".into()),
                ..Default::default()
            }
        ));

        // Mixed split tab has a running terminal; all-exited split tab does not.
        assert!(!target_has_only_inactive_panes(
            &ui,
            &CloseView {
                workspace_id: "w1".into(),
                tab_id: Some("t2".into()),
                ..Default::default()
            }
        ));
        assert!(target_has_only_inactive_panes(
            &ui,
            &CloseView {
                workspace_id: "w1".into(),
                tab_id: Some("t3".into()),
                ..Default::default()
            }
        ));

        // Workspace target checks across all tabs in that workspace.
        assert!(!target_has_only_inactive_panes(
            &ui,
            &CloseView {
                workspace_id: "w1".into(),
                ..Default::default()
            }
        ));
        assert!(target_has_only_inactive_panes(
            &ui,
            &CloseView {
                workspace_id: "w2".into(),
                ..Default::default()
            }
        ));

        // Unready or missing inventory never skips confirmation.
        ui.inventory_ready = false;
        assert!(!target_has_only_inactive_panes(
            &ui,
            &CloseView {
                workspace_id: "w2".into(),
                ..Default::default()
            }
        ));
        ui.inventory_ready = true;
        ui.inventory = None;
        assert!(!target_has_only_inactive_panes(
            &ui,
            &CloseView {
                workspace_id: "w2".into(),
                ..Default::default()
            }
        ));
    }
}
