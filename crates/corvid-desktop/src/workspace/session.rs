use super::*;

impl WorkspaceView {
    pub(crate) fn refresh_hosts(&mut self, cx: &mut Context<Self>) {
        if self.host_scan.is_some() {
            return;
        }
        let scan = cx.background_executor().spawn(async { ssh_hosts::load() });
        self.host_scan = Some(cx.spawn(async move |view, cx| {
            let hosts = scan.await;
            let _ = view.update(cx, |view, cx| {
                view.hosts = hosts;
                view.host_scan = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    #[cfg(windows)]
    pub(crate) fn refresh_wsl(&mut self, cx: &mut Context<Self>) {
        if self.wsl_scan.is_some() {
            return;
        }
        let scan = cx
            .background_executor()
            .spawn(async { compio::runtime::Runtime::new()?.block_on(WslDistribution::list()) });
        self.wsl_scan = Some(cx.spawn(async move |view, cx| {
            let distributions = scan.await;
            let _ = view.update(cx, |view, cx| {
                view.distributions = distributions;
                view.wsl_scan = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    pub(super) fn connecting(&self, ui: Option<&Ui>) -> bool {
        is_connecting(
            self.host_switch.is_some(),
            ui.map(|ui| (ui.connected, ui.changing)),
        )
    }

    pub(crate) fn connect_host(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let alias = match SshAlias::new(name) {
            Ok(alias) => alias,
            Err(error) => {
                self.set_error(crate::error_format::format_desktop_error(&error), cx);
                return;
            }
        };
        self.connect_daemon(Destination::Ssh(alias), window, cx);
    }

    pub(super) fn reconnect_ssh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = &self.session else { return };
        let ui = session.ui();
        if ui.connected && ui.inventory_offline {
            session.reconnect_ssh_controls();
            if let Some(destination) = &self.destination {
                self.windows.reconnect_tracked_host(destination, cx);
            }
        } else if ui.ssh_offline
            && let Some(destination) = self.destination.clone()
        {
            self.switch_to(
                destination,
                ui.reconnect_target.unwrap_or(AttachTarget::Default),
                window,
                cx,
            );
        }
    }

    pub(super) fn switch_to(
        &mut self,
        destination: Destination,
        target: AttachTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if window.window_handle() != self.terminal_window.into() {
            let terminal = self.terminal_window;
            cx.defer(move |cx| {
                let _ = terminal.update(cx, |view, window, cx| {
                    window.activate_window();
                    view.switch_to(destination, target, window, cx);
                });
            });
            return;
        }
        let ui = self.session.as_ref().map(Session::ui);
        if self.connecting(ui.as_ref()) {
            return;
        }
        self.clear_error();
        self.menu_open = false;
        self.switcher_open = false;
        self.pending_select = None;
        if matches!(target, AttachTarget::Default)
            && ui.is_some_and(|ui| ui.can_write())
            && self.destination.as_ref() == Some(&destination)
        {
            self.focus_terminal(window, cx);
            cx.notify();
        } else if destination.is_direct() {
            let direct = destination.with_daemon_mode(false);
            self.prune_direct_sessions(window, cx);
            if self.destination.as_ref() == Some(&direct)
                && self.live_direct_session(&direct).is_some()
            {
                self.focus_terminal(window, cx);
                cx.notify();
            } else if self.live_direct_session(&direct).is_some() {
                window.focus(&self.setup_focus, cx);
                self.focus_direct_session(&direct, window, cx);
            } else {
                window.focus(&self.setup_focus, cx);
                self.start_direct_session(direct, target, true, window, cx);
            }
        } else if self.lifetime.available() {
            window.focus(&self.setup_focus, cx);
            self.connect(destination, target, true, window, cx);
        } else {
            window.focus(&self.setup_focus, cx);
            self.lifetime
                .retire(self.destination.as_ref() != Some(&destination));
            self.host_switch = Some(cx.spawn_in(window, async move |view, cx| {
                loop {
                    let finished = view
                        .update_in(cx, |view, window, cx| {
                            if !view.lifetime.available() {
                                return false;
                            }
                            view.host_switch = None;
                            view.connect(destination.clone(), target.clone(), true, window, cx);
                            true
                        })
                        .unwrap_or(true);
                    if finished {
                        break;
                    }
                    cx.background_executor()
                        .timer(Duration::from_millis(25))
                        .await;
                }
            }));
            cx.notify();
        }
    }

    pub(crate) fn restore_sessions_by_id(
        &mut self,
        workspace_id: &str,
        pane_id: Option<&str>,
        mode: Option<corvid_protocol::wire::SessionRestoreMode>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(ui) = self.session.as_ref().map(Session::ui) else {
            return false;
        };
        let view = ui
            .selected
            .clone()
            .filter(|s| s.workspace_id == workspace_id && pane_id.is_none_or(|p| s.pane_id == p))
            .or_else(|| {
                ui.inventory.as_ref().and_then(|inventory| {
                    inventory
                        .terminals
                        .iter()
                        .find_map(|terminal| {
                            terminal.location.as_ref().filter(|loc| {
                                loc.workspace_id == workspace_id
                                    && pane_id.is_none_or(|p| loc.pane_id == p)
                            })
                        })
                        .cloned()
                })
            })
            .or_else(|| {
                ui.inventory.as_ref().and_then(|inventory| {
                    inventory
                        .workspaces
                        .iter()
                        .filter(|ws| ws.workspace_id == workspace_id)
                        .find_map(|ws| {
                            ws.tabs.iter().find_map(|tab| {
                                tab.nodes.iter().find_map(|node| {
                                    let Some(
                                        corvid_protocol::wire::layout_node_state::Body::PaneId(
                                            ref id,
                                        ),
                                    ) = node.body
                                    else {
                                        return None;
                                    };
                                    pane_id.is_none_or(|p| p == id).then(|| ViewSelection {
                                        workspace_id: ws.workspace_id.clone(),
                                        tab_id: tab.tab_id.clone(),
                                        pane_id: id.clone(),
                                    })
                                })
                            })
                        })
                })
            });
        let Some(view) = view else {
            return false;
        };
        self.restore_sessions(view, pane_id.is_some(), mode, window, cx);
        true
    }

    pub(crate) fn restore_background_sessions(
        &mut self,
        destination: Destination,
        target: AttachTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismissed_restore_errors.clear();
        self.switch_to(destination, target, window, cx);
    }

    pub(super) fn restore_sessions(
        &mut self,
        view: ViewSelection,
        pane_only: bool,
        mode: Option<corvid_protocol::wire::SessionRestoreMode>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ui) = self
            .session
            .as_ref()
            .map(Session::ui)
            .filter(|ui| ui.restore_supported && !ui.changing)
        else {
            return;
        };
        let Some(host_id) = ui.host_id else { return };
        let Some(destination) = self.destination.clone() else {
            return;
        };
        self.dismissed_restore_errors.clear();
        self.switch_to(
            destination,
            AttachTarget::RestoreSessions {
                view,
                host_id,
                pane_only,
                automatic_epoch: None,
                mode,
            },
            window,
            cx,
        );
    }

    pub(super) fn prune_direct_sessions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.lifetime.prune_direct();
        self.direct_sessions.retain(|destination, live| {
            let ui = live.session.ui();
            let keep = is_direct_session_active(
                self.lifetime.direct_finished(destination),
                ui.connected,
                ui.changing,
            );
            if !keep {
                live.session.drop_all_images(Some(window), cx);
            }
            keep
        });
    }

    fn live_direct_session(&self, destination: &Destination) -> Option<&LiveDirectSession> {
        let direct = destination.with_daemon_mode(false);
        let live = self.direct_sessions.get(&direct)?;
        if self.lifetime.direct_finished(&direct) {
            return None;
        }
        let ui = live.session.ui();
        is_direct_session_active(false, ui.connected, ui.changing).then_some(live)
    }

    pub(super) fn has_live_direct_session(&self, destination: &Destination) -> bool {
        self.live_direct_session(destination).is_some()
    }

    pub(super) fn connect_daemon(
        &mut self,
        destination: Destination,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let destination = destination.with_daemon_mode(true);
        let target = if self
            .windows
            .tracked_host(&destination)
            .is_some_and(|known| {
                known.live
                    && known
                        .inventory
                        .as_ref()
                        .is_some_and(|inventory| inventory.workspaces.is_empty())
            }) {
            AttachTarget::FreshDefault
        } else {
            AttachTarget::Default
        };
        self.switch_to(destination, target, window, cx);
    }

    pub(super) fn connect_direct(
        &mut self,
        destination: Destination,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.switch_to(
            destination.with_daemon_mode(false),
            AttachTarget::Default,
            window,
            cx,
        );
    }

    pub(super) fn confirm_disconnect_direct(
        &self,
        destination: Destination,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let direct = destination.with_daemon_mode(false);
        if !self.has_live_direct_session(&direct) {
            return;
        }
        let title = format!("End {} direct session?", switcher::machine_label(&direct));
        let reply = window.prompt(
            PromptLevel::Warning,
            &title,
            Some("The direct session's terminals and their jobs will stop."),
            &[
                PromptButton::cancel("Cancel"),
                PromptButton::ok("Disconnect"),
            ],
            cx,
        );
        cx.spawn_in(window, async move |view, cx| {
            if reply.await == Ok(1) {
                let _ = view.update_in(cx, |view, window, cx| {
                    view.end_direct_session(&direct, window, cx);
                });
            }
        })
        .detach();
    }

    fn end_direct_session(
        &mut self,
        destination: &Destination,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let direct = destination.with_daemon_mode(false);
        if let Some(live) = self.direct_sessions.remove(&direct) {
            live.session.drop_all_images(Some(window), cx);
        }
        self.lifetime.stop_direct(&direct);
        if self.destination.as_ref() == Some(&direct) {
            if let Some(session) = &self.session {
                session.drop_all_images(Some(window), cx);
            }
            self.naming = None;
            self.selected = None;
            self.pane_hover.clear();
            self.synced_ui = None;
            self.terminal = None;
            self.pending_preview_tab = None;
            self.pending_select = None;
        }
        self.on_direct_disconnected(&direct);
        cx.notify();
    }

    fn focus_direct_session(
        &mut self,
        destination: &Destination,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.prune_direct_sessions(window, cx);
        let direct = destination.with_daemon_mode(false);
        let Some(live) = self.direct_sessions.get(&direct).cloned() else {
            return false;
        };
        self.lifetime.retire_active(true);

        self.restore_picker_shown = false;
        self.clear_error();
        self.clear_plugin_panes(cx);
        self.terminal = None;
        self.selected = None;
        self.pane_hover.clear();
        self.synced_ui = None;
        self.pending_preview_tab = None;
        self.pending_select = None;
        self.tab_bar = tab_bar::TabBar::default();
        self.zoom_pane = false;
        if self.destination.as_ref() != Some(&live.destination) {
            self.preferred_tabs.clear();
            self.preferred_panes.clear();
        }
        self.destination = Some(live.destination.clone());
        self.host_lookups.remove(&live.destination);
        self.lookup_errors.remove(&live.destination);
        let changes = live.session.changes();
        let mut view_changes = live.session.view_changes();
        if let Some(previous_session) = self.session.replace(live.session)
            && !self
                .direct_sessions
                .values()
                .any(|entry| entry.session.same_session(&previous_session))
        {
            previous_session.drop_all_images(Some(window), cx);
        }
        self.sync(window, cx);
        self.updates = Some(cx.spawn_in(window, async move |view, cx| {
            watch_on_frames(changes, cx, move |(), window, cx| {
                view.update(cx, |view, cx| view.sync(window, cx)).is_ok()
            })
            .await;
        }));
        self.events = Some(cx.spawn_in(window, async move |view, cx| {
            while view_changes.changed().await.is_ok() {
                if view
                    .update_in(cx, |view, window, cx| {
                        view.sync(window, cx);
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
        cx.notify();
        true
    }

    pub(super) fn start_direct_session(
        &mut self,
        destination: Destination,
        _target: AttachTarget,
        explicit: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let destination = destination.with_daemon_mode(false);
        let result = Session::start(
            destination.clone(),
            self.store.clone(),
            AttachTarget::Direct {
                workspace_id: None,
                label: None,
                directory: None,
            },
            explicit,
            self.lifetime.parked(),
        );
        let (session, job, _prompts, _activations) = match result {
            Ok(connection) => connection,
            Err(error) => {
                let error = crate::error_format::format_desktop_error(&error);
                self.creation_failed(error.clone(), cx);
                self.set_error(error, cx);
                return;
            }
        };
        self.lifetime.insert_direct(destination.clone(), job);
        self.direct_sessions.insert(
            destination.clone(),
            LiveDirectSession {
                destination: destination.clone(),
                session,
            },
        );
        self.focus_direct_session(&destination, window, cx);
    }

    pub(super) fn connect(
        &mut self,
        destination: Destination,
        target: AttachTarget,
        explicit: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.lifetime.available() {
            return;
        }
        let result = Session::start(
            destination.clone(),
            self.store.clone(),
            target,
            explicit,
            self.lifetime.parked(),
        );
        let connection = match result {
            Ok(connection) => connection,
            Err(error) => {
                let error = crate::error_format::format_desktop_error(&error);
                self.creation_failed(error.clone(), cx);
                self.set_error(error, cx);
                return;
            }
        };
        self.show_connection(destination, connection, window, cx);
    }

    pub(super) fn show_connection(
        &mut self,
        destination: Destination,
        (session, job, mut prompts, mut activations): Connection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.lifetime
            .replace(job, self.destination.as_ref() != Some(&destination));

        self.restore_picker_shown = false;
        self.clear_error();
        self.last_ui_message = None;
        self.toast = None;
        self.dismissed_restore_errors.clear();
        self.clear_plugin_panes(cx);
        self.terminal = None;
        self.selected = None;
        self.pane_hover.clear();
        self.synced_ui = None;
        self.pending_preview_tab = None;
        self.pending_select = None;
        self.tab_bar = tab_bar::TabBar::default();
        if self.destination.as_ref() != Some(&destination) {
            self.preferred_tabs.clear();
            self.preferred_panes.clear();
        }
        self.destination = Some(destination.clone());
        self.host_lookups.remove(&destination);
        self.lookup_errors.remove(&destination);
        let changes = session.changes();
        let mut view_changes = session.view_changes();
        if let Some(previous_session) = self.session.replace(session)
            && !self
                .direct_sessions
                .values()
                .any(|entry| entry.session.same_session(&previous_session))
        {
            previous_session.drop_all_images(Some(window), cx);
        }
        self.sync(window, cx);
        self.updates = Some(cx.spawn_in(window, async move |view, cx| {
            watch_on_frames(changes, cx, move |(), window, cx| {
                view.update(cx, |view, cx| view.sync(window, cx)).is_ok()
            })
            .await;
        }));
        self.events = Some(cx.spawn_in(window, async move |view, cx| {
            loop {
                corvid_async::select! {
                    changed = view_changes.changed() => {
                        // Move keyboard focus when the daemon changes the input route,
                        // even if the window has no frame scheduled for terminal output.
                        if changed.is_err() || view.update_in(cx, |view, window, cx| {
                            view.sync(window, cx);
                        }).is_err() {
                            break;
                        }
                    }
                    Some(activation) = activations.recv() => {
                        let _ = view.update_in(cx, |view, window, cx| {
                            if activation.reply.is_closed() {
                                return;
                            }
                            if view.session.as_ref().is_some_and(|session| {
                                session.matches_view(activation.view_epoch, activation.revision)
                            }) {
                                if view.session.as_ref().and_then(|session| session.ui().selected) != view.selected {
                                    view.sync(window, cx);
                                }
                                view.focus_from_plugin(window, cx, activation.reply);
                            } else {
                                activation.reply.finish();
                            }
                        });
                    }
                    Some(prompt) = prompts.recv() => {
                        let reply = view.update_in(cx, |_, window, cx| prompt.show(window, cx));
                        if let Ok(reply) = reply {
                            reply.await;
                        }
                    }
                    else => break,
                }
            }
        }));
        cx.notify();
    }

    pub(super) fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ui) = self.session.as_ref().map(Session::ui) else {
            self.synced_ui = None;
            self.pending_preview_tab = None;
            self.pending_select = None;
            return;
        };
        self.clear_stale_pending_preview(Some(&ui), ui.changing);
        self.sync_session_toast(&ui, cx);
        let window_id = window.window_handle().window_id();
        if ui.connected
            && ui.inventory_ready
            && !ui.direct_mode
            && let (Some(destination), Some(host_id), Some(epoch), Some(endpoint), Some(inventory)) = (
                self.destination.clone().filter(|d| !d.is_direct()),
                ui.host_id
                    .as_deref()
                    .and_then(|s| uuid::Uuid::parse_str(s).ok()),
                ui.epoch
                    .as_deref()
                    .and_then(|s| uuid::Uuid::parse_str(s).ok()),
                ui.endpoint.clone(),
                ui.inventory.as_ref(),
            )
        {
            self.windows
                .set_window_terminal_run(window_id, self.active_terminal_run());
            self.windows.record_active_host(
                window_id,
                destination,
                host_id,
                epoch,
                endpoint,
                Arc::clone(inventory),
                cx,
            );
        } else if !ui.connected || ui.direct_mode {
            self.windows.clear_window_active_host(window_id);
        }
        self.sync_creation(&ui, window, cx);
        if !ui.connected || ui.closed_view {
            self.pending_rename_tab = None;
            self.pending_select = None;
        }
        if ui.closed_view || (ui.direct_mode && !ui.connected && !ui.changing) {
            if let Some(session) = &self.session {
                session.drop_all_images(Some(window), cx);
            }
            self.clear_plugin_panes(cx);
            self.naming = None;
            self.selected = None;
            self.pane_hover.clear();
            self.synced_ui = None;
            self.terminal = None;
            self.pending_select = None;
            self.prune_direct_sessions(window, cx);
        }
        if !ui.connected
            && !ui.changing
            && let Some(destination) = self.destination.clone().filter(|d| !d.is_direct())
            && let (Some(host_id), Some(endpoint)) = (
                ui.host_id
                    .as_deref()
                    .and_then(|s| uuid::Uuid::parse_str(s).ok()),
                ui.endpoint.clone(),
            )
        {
            let epoch = ui
                .epoch
                .as_deref()
                .and_then(|s| uuid::Uuid::parse_str(s).ok());
            let inventory = ui.inventory_ready.then(|| ui.inventory.clone()).flatten();
            self.windows.register_discovered_host(
                destination,
                host_id,
                epoch,
                endpoint,
                inventory,
                cx,
            );
        }
        if ui.restore_unavailable && ui.selected.is_none() && !self.restore_picker_shown {
            self.restore_picker_shown = true;
            self.show_switcher(window, cx);
        }
        self.sync_plugin_panes(&ui, window, cx);
        if !self.sync_selected_terminal(&ui, window, cx)
            && ui.connected
            && !ui.changing
            && let Some(terminal) = &self.terminal
        {
            terminal.update(cx, |view, cx| view.notify_pending_pane_pointer(cx));
        }
        if ui.connected
            && !ui.changing
            && ui.inventory_ready
            && let Some((workspace_id, tab_id)) = self.pending_rename_tab.clone()
            && self
                .selected
                .as_ref()
                .is_some_and(|s| s.workspace_id == workspace_id && s.tab_id == tab_id)
        {
            self.pending_rename_tab = None;
            self.open_naming(window, cx);
        }
        let pending_select = if ui.connected && !ui.changing {
            self.pending_select
                .take()
                .filter(|(target, _)| should_flush_pending_select(target, &ui))
        } else {
            None
        };
        self.synced_ui = Some(ui);
        cx.notify();
        if let Some((target, open)) = pending_select {
            self.select(target, open, window, cx);
        }
    }

    fn sync_plugin_panes(&mut self, ui: &Ui, window: &mut Window, cx: &mut Context<Self>) {
        if !ui.connected || ui.closed_view {
            self.clear_plugin_panes(cx);
            return;
        }
        let Some(inventory) = &ui.inventory else {
            return;
        };
        let Some(session) = self.session.clone() else {
            return;
        };
        let mut active_nodes = Vec::new();
        for workspace in &inventory.workspaces {
            for tab in &workspace.tabs {
                for node in &tab.nodes {
                    if let Some(corvid_protocol::wire::layout_node_state::Body::PaneId(pane_id)) =
                        &node.body
                        && let Some(meta) = &node.plugin_pane
                    {
                        let selection = ViewSelection {
                            workspace_id: workspace.workspace_id.clone(),
                            tab_id: tab.tab_id.clone(),
                            pane_id: pane_id.clone(),
                        };
                        active_nodes.push((
                            pane_id.clone(),
                            selection,
                            node.title.clone(),
                            meta.clone(),
                        ));
                    }
                }
            }
        }
        let active_ids: HashSet<&str> = active_nodes
            .iter()
            .map(|(pane_id, _, _, _)| pane_id.as_str())
            .collect();
        let stale: Vec<String> = self
            .plugin_panes
            .keys()
            .filter(|id| !active_ids.contains(id.as_str()))
            .cloned()
            .collect();
        for id in stale {
            if let Some(pane) = self.plugin_panes.remove(&id) {
                pane.update(cx, |view, _| view.detach_and_cleanup());
            }
        }
        let workspace = cx.weak_entity();
        let leader = self.leader;
        for (pane_id, selection, title, meta) in active_nodes {
            if let Some(existing) = self.plugin_panes.get(&pane_id) {
                existing.update(cx, |view, cx| {
                    view.sync_metadata(title, meta.state_json, meta.status_summary, cx);
                });
                continue;
            }
            let workspace_for_leader = workspace.clone();
            let workspace_for_select = workspace.clone();
            let view = cx.new(|cx| {
                let mut pane = plugin_pane::PluginPaneView::new(
                    session.clone(),
                    selection,
                    meta.plugin_id,
                    meta.view_kind,
                    title,
                    meta.state_json,
                    meta.status_summary,
                    self.windows.clone(),
                    window,
                    cx,
                );
                pane.set_leader_active(leader, cx);
                pane.set_leader_handler(Rc::new(move |text, window, cx| {
                    let _ = workspace_for_leader
                        .update(cx, |view, cx| view.leader_text(text, window, cx));
                }));
                pane.set_select_handler(Rc::new(move |target, window, cx| {
                    let _ = workspace_for_select.update(cx, |view, cx| {
                        view.select(target.clone(), false, window, cx);
                    });
                }));
                pane
            });
            self.plugin_panes.insert(pane_id, view);
        }
    }

    pub(super) fn sync_selected_terminal(
        &mut self,
        ui: &Ui,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !ui.connected {
            return false;
        }
        let Some(selected) = ui.selected.as_ref() else {
            return false;
        };
        if self.selected.as_ref() == Some(selected) {
            return false;
        }
        self.preferred_tabs
            .insert(selected.workspace_id.clone(), selected.tab_id.clone());
        self.preferred_panes
            .insert(selected.tab_id.clone(), selected.pane_id.clone());
        let pane = selected.pane_id.clone();
        self.naming = None;
        let is_plugin = ui
            .inventory
            .as_ref()
            .is_some_and(|inventory| inventory.is_plugin_pane(selected));
        if is_plugin {
            self.pending_pane_pointer = None;
            self.clear_error();
            self.selected = Some(selected.clone());
            let leader = self.leader;
            if let Some(plugin_pane) = self.plugin_panes.get(&pane) {
                plugin_pane.update(cx, |view, cx| view.set_leader_active(leader, cx));
            }
            if self.should_focus_terminal() {
                self.focus_terminal(window, cx);
                cx.defer_in(window, |view, window, cx| {
                    if view.should_focus_terminal() {
                        view.focus_terminal(window, cx);
                    }
                });
            }
            return true;
        }
        let session = self.session.clone().expect("connected session");
        let pending = self
            .pending_pane_pointer
            .take()
            .and_then(|(target, pending)| {
                (target == *selected && !pending.is_expired()).then_some(pending)
            });
        self.clear_error();
        self.selected = Some(selected.clone());
        let leader = self.leader;
        if let Some(terminal) = &self.terminal {
            terminal.update(cx, |view, cx| {
                view.switch_pane(pane, pending, leader);
                cx.notify();
            });
        } else {
            let workspace = cx.weak_entity();
            let workspace_links = cx.weak_entity();
            self.terminal = Some(cx.new(|cx| {
                let mut view = TerminalView::new(session, pane, self.windows.clone(), window, cx);
                view.set_pending_pane_pointer(pending);
                view.set_leader_active(leader, cx);
                view.set_leader_handler(Rc::new(move |text, window, cx| {
                    let _ = workspace.update(cx, |view, cx| view.leader_text(text, window, cx));
                }));
                view.set_file_link_handler(Rc::new(move |req, window, cx| {
                    workspace_links
                        .update(cx, |view, cx| view.open_file_in_viewer(req, window, cx))
                        .unwrap_or(false)
                }));
                view
            }));
        }
        if self.should_focus_terminal() {
            self.focus_terminal(window, cx);
            cx.defer_in(window, |view, window, cx| {
                if view.should_focus_terminal() {
                    view.focus_terminal(window, cx);
                }
            });
        }
        true
    }
}

fn is_connecting(has_host_switch: bool, ui_state: Option<(bool, bool)>) -> bool {
    has_host_switch || matches!(ui_state, Some((false, true)))
}

fn is_direct_session_active(finished: bool, connected: bool, changing: bool) -> bool {
    !finished && (connected || changing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_connecting_reflects_host_switch_and_transitioning_ui() {
        assert!(is_connecting(true, None));
        assert!(!is_connecting(false, None));
        assert!(!is_connecting(false, Some((false, false))));
        assert!(is_connecting(false, Some((false, true))));
        assert!(!is_connecting(false, Some((true, true))));
        assert!(!is_connecting(false, Some((true, false))));
    }

    #[test]
    fn is_direct_session_active_requires_unfinished_and_connected_or_changing() {
        assert!(is_direct_session_active(false, true, false));
        assert!(is_direct_session_active(false, false, true));
        assert!(is_direct_session_active(false, true, true));
        assert!(!is_direct_session_active(false, false, false));
        assert!(!is_direct_session_active(true, true, false));
        assert!(!is_direct_session_active(true, false, true));
    }
}
