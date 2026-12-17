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
        self.host_switch.is_some() || ui.is_some_and(|ui| !ui.connected && ui.changing)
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
                self.set_error(error.to_string(), cx);
                return;
            }
        };
        self.switch_to(Destination::Ssh(alias), AttachTarget::Default, window, cx);
    }

    pub(super) fn reconnect_ssh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = &self.session else { return };
        let ui = session.ui();
        if ui.connected && ui.inventory_offline {
            session.reconnect_ssh_controls();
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

    pub(crate) fn restore_agents_by_id(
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
        self.restore_agents(view, pane_id.is_some(), mode, window, cx);
        true
    }

    pub(super) fn restore_agents(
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
            AttachTarget::ResumeAgents {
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
            let keep = !self.lifetime.direct_finished(destination) && (ui.connected || ui.changing);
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
        (ui.connected || ui.changing).then_some(live)
    }

    pub(super) fn has_live_direct_session(&self, destination: &Destination) -> bool {
        self.live_direct_session(destination).is_some()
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
        self.terminal = None;
        self.selected = None;
        self.synced_ui = None;
        self.pending_preview_tab = None;
        self.pending_select = None;
        self.tab_bar = tab_bar::TabBar::default();
        self.zoom_pane = false;
        if self.destination.as_ref() != Some(&live.destination) {
            self.preferred_tabs.clear();
            self.preferred_panes.clear();
        }
        let previous = self.destination.replace(live.destination.clone());
        self.host_lookups.remove(&live.destination);
        self.lookup_errors.remove(&live.destination);
        if let Some(previous) =
            previous.filter(|previous| !previous.is_direct() && previous != &live.destination)
        {
            self.watch_host(previous, window, cx);
        }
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
                let error = format!("{error:#}");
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
                let error = format!("{error:#}");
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
        self.terminal = None;
        self.selected = None;
        self.synced_ui = None;
        self.pending_preview_tab = None;
        self.pending_select = None;
        self.tab_bar = tab_bar::TabBar::default();
        if self.destination.as_ref() != Some(&destination) {
            self.preferred_tabs.clear();
            self.preferred_panes.clear();
        }
        let previous = self.destination.replace(destination.clone());
        self.host_lookups.remove(&destination);
        self.lookup_errors.remove(&destination);
        if let Some(known) = self.known_sessions.get_mut(&destination) {
            known.watch = None;
            known.live = false;
        }
        if let Some(previous) =
            previous.filter(|previous| !previous.is_direct() && previous != &destination)
        {
            self.watch_host(previous, window, cx);
        }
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
                                view.focus_from_deck(window, cx, activation.reply);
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

    pub(super) fn watch_host(
        &mut self,
        destination: Destination,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(known) = self
            .known_sessions
            .get(&destination)
            .filter(|known| known.watch.is_none())
        else {
            return;
        };
        let Ok(updates) = host_watch::start(known.endpoint.clone(), known.host_id.clone()) else {
            return;
        };
        if self
            .known_sessions
            .values()
            .filter(|known| known.watch.is_some())
            .count()
            >= MAX_BACKGROUND_HOSTS
            && let Some(oldest) = self
                .known_sessions
                .values_mut()
                .filter(|known| known.watch.is_some())
                .min_by_key(|known| known.watch.as_ref().map(|(started, _)| *started))
        {
            oldest.watch = None;
            oldest.live = false;
        }
        let target = destination.clone();
        let task = cx.spawn_in(window, async move |view, cx| {
            watch_on_frames(updates, cx, move |inventory, _, cx| {
                view.update(cx, |view, cx| {
                    if let Some(known) = view.known_sessions.get_mut(&target) {
                        known.live = inventory.is_some();
                        if let Some(inventory) = inventory {
                            known.inventory = Some(inventory);
                        }
                        cx.notify();
                    }
                })
                .is_ok()
            })
            .await;
        });
        let known = self
            .known_sessions
            .get_mut(&destination)
            .expect("known host");
        known.watch = Some((Instant::now(), task));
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
        if ui.connected
            && ui.inventory_ready
            && let (Some(host_id), Some(epoch), Some(endpoint), Some(inventory)) = (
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
            let label = self
                .destination
                .as_ref()
                .map_or("Local", Destination::label)
                .to_owned();
            self.windows.publish_hub_inventory(
                window.window_handle().window_id(),
                host_id,
                epoch,
                label.clone(),
                endpoint,
                inventory,
            );
            let current_terminal = self.active_terminal_run();
            self.windows.observe_attention_inventory(
                window.window_handle().window_id(),
                window.is_window_active(),
                current_terminal,
                host_id,
                epoch,
                &label,
                inventory,
                cx,
            );
        } else if !ui.connected || ui.direct_mode {
            let window_id = window.window_handle().window_id();
            self.windows.clear_window_hub_host(window_id);
            self.windows.clear_window_terminal_run(window_id);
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
            self.naming = None;
            self.selected = None;
            self.synced_ui = None;
            self.terminal = None;
            self.pending_select = None;
            self.prune_direct_sessions(window, cx);
        }
        if ui.inventory_ready
            && let (Some(destination), Some(host_id), Some(endpoint), Some(inventory)) =
                (&self.destination, &ui.host_id, &ui.endpoint, &ui.inventory)
            && self
                .known_sessions
                .get(destination)
                .and_then(|known| known.inventory.as_ref())
                .is_none_or(|cached| !Arc::ptr_eq(cached, inventory))
        {
            self.known_sessions.insert(
                destination.clone(),
                KnownSessions {
                    host_id: host_id.clone(),
                    endpoint: endpoint.clone(),
                    inventory: Some(Arc::clone(inventory)),
                    live: true,
                    watch: None,
                },
            );
        }
        if !ui.connected
            && !ui.changing
            && let Some(destination) = &self.destination
            && !destination.is_direct()
        {
            if let (Some(host_id), Some(endpoint)) = (&ui.host_id, &ui.endpoint) {
                self.known_sessions
                    .entry(destination.clone())
                    .or_insert_with(|| KnownSessions {
                        host_id: host_id.clone(),
                        endpoint: endpoint.clone(),
                        inventory: None,
                        live: false,
                        watch: None,
                    });
            }
            if ui.ssh_offline {
                if let Some(known) = self.known_sessions.get_mut(destination) {
                    known.watch = None;
                    known.live = false;
                }
            } else {
                self.watch_host(destination.clone(), window, cx);
            }
        }
        if ui.restore_unavailable && ui.selected.is_none() && !self.restore_picker_shown {
            self.restore_picker_shown = true;
            self.show_switcher(window, cx);
        }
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
            self.terminal = Some(cx.new(|cx| {
                let mut view = TerminalView::new(session, pane, self.windows.clone(), window, cx);
                view.set_pending_pane_pointer(pending);
                view.set_leader_active(leader, cx);
                view.set_leader_handler(Rc::new(move |text, window, cx| {
                    let _ = workspace.update(cx, |view, cx| view.leader_text(text, window, cx));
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
