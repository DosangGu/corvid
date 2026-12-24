use corvid_core::InputRoute;
use uuid::Uuid;

use super::super::handle::{
    Action, Event, Reply, input_busy, overloaded, stale_route, terminal_fault,
};
use super::super::launch::Launch;
use super::super::lease::{Lease, encode_mouse_click};
use super::super::ui::history_view::HistoryView;
use super::super::ui::keys::{InputMode, KeyCommand};
use super::super::ui::navigation::Overlay;
use super::super::ui::paste::Paste;
use super::super::ui::status::TuiViewport;
use super::{Running, Worker, bump_version};

impl Worker {
    pub(super) fn apply(
        &mut self,
        client: Uuid,
        request_id: Option<String>,
        action: Action,
    ) -> Reply<()> {
        let lease = self
            .lease
            .as_mut()
            .filter(|lease| lease.armed && lease.route.client_id == client)
            .ok_or_else(stale_route)?;
        if self.terminal.is_none() {
            return Err(terminal_fault());
        }
        if lease.frozen && !matches!(action, Action::FrameApplied { .. } | Action::Ping) {
            return Err(stale_route());
        }
        if lease.switch_pending
            && !matches!(
                action,
                Action::FrameApplied { .. } | Action::Ping | Action::Rejected(_)
            )
        {
            return Ok(());
        }
        match action {
            Action::Input {
                route,
                sequence,
                bytes,
            } => self.apply_input(route, sequence, bytes),
            Action::ToggleCommandPalette { route } => self.apply_toggle_command_palette(route),
            Action::MouseClick { route, mouse } => self.apply_mouse_click(route, mouse),
            Action::PasteBegin {
                route,
                sequence,
                id,
            } => self.apply_paste_begin(route, sequence, id, request_id),
            Action::PasteChunk { id, bytes } => self.apply_paste_chunk(id, &bytes),
            Action::PasteEnd { id } => self.apply_paste_end(id),
            Action::Resize {
                connection_generation,
                viewport,
                cell_width_px,
                cell_height_px,
            } => self.apply_resize(
                connection_generation,
                viewport,
                cell_width_px,
                cell_height_px,
            ),
            Action::FrameApplied {
                generation,
                frame_id,
            } => lease.ack(generation, frame_id),
            Action::Redraw { view_revision } => self.apply_redraw(view_revision),
            Action::Ping => {
                if lease.events.try_send(Event::Pong { request_id }).is_err() {
                    self.revoke();
                }
                Ok(())
            }
            Action::Rejected(fault) => Err(fault),
        }
    }

    fn apply_input(&mut self, route: InputRoute, sequence: u64, bytes: Vec<u8>) -> Reply<()> {
        let lease = self.lease.as_mut().ok_or_else(stale_route)?;
        let terminal = self.terminal.as_mut().ok_or_else(terminal_fault)?;
        lease.check_input(route, sequence, terminal)?;
        let passthrough = lease.input_mode() == InputMode::Passthrough && !bytes.is_empty();
        let exited = terminal.is_held_exit();
        let display = lease
            .keymap
            .workspace_ui
            .then(|| self.scope.metadata.display());
        let command = lease.keys(
            sequence,
            bytes,
            &mut terminal.session,
            display.as_ref().map(|display| display.layout.as_ref()),
            &self.scope,
            exited,
        )?;
        if !exited
            && passthrough
            && command.is_none()
            && lease.input_mode() == InputMode::Passthrough
        {
            let id = terminal.id;
            self.scope
                .registry
                .request(move |registry| registry.record_terminal_input(id));
        }
        if let Some(command) = command {
            self.apply_key_command(command, display);
        }
        Ok(())
    }

    fn apply_key_command(
        &mut self,
        command: KeyCommand,
        display: Option<crate::sync::metadata::DisplayLayout>,
    ) {
        let (Some(lease), Some(terminal)) = (self.lease.as_mut(), self.terminal.as_mut()) else {
            return;
        };
        let mut should_revoke = false;
        match command {
            KeyCommand::BeginRename(target_tab) => {
                self.begin_rename(target_tab, display);
                return;
            }
            KeyCommand::RenameTab { tab, name } => {
                should_revoke = lease
                    .events
                    .try_send(Event::RenameTab {
                        route: lease.route,
                        tab,
                        name,
                    })
                    .is_err();
            }
            KeyCommand::Detach => {
                let _ = lease.events.try_send(Event::Detached);
                should_revoke = true;
            }
            KeyCommand::Tab(command) => {
                lease.switch_pending = true;
                should_revoke = lease.events.try_send(Event::Tab(command)).is_err();
            }
            KeyCommand::RequestRestartPane => {
                lease.confirm_restart = true;
                lease.set_notice(
                    "Restart this pane with updated terminal host? Running jobs will stop. [y/N]",
                );
            }
            KeyCommand::ConfirmRestartPane => {
                lease.confirm_restart = false;
                lease.notice = None;
                should_revoke = lease
                    .events
                    .try_send(Event::Restart(lease.location))
                    .is_err();
            }
            KeyCommand::Browse(kind) => {
                let display = display.expect("workspace navigation has a layout");
                lease.overlay = Some(Overlay::open(kind, &display.layout, lease.location));
            }
            KeyCommand::InvokePlugin {
                plugin_id,
                action_id,
                title,
            } => {
                self.invoke_plugin_action(plugin_id, action_id, title);
                return;
            }
            KeyCommand::PreviousCommand => open_previous_command(lease, terminal),
            KeyCommand::CopyLastOutput => copy_last_output(lease, terminal),
            KeyCommand::End(target) => {
                lease.switch_pending = true;
                should_revoke = lease.events.try_send(Event::Close(target)).is_err();
            }
            KeyCommand::Click(pane, mouse) => {
                lease.switch_pending = true;
                should_revoke = lease.events.try_send(Event::Click(pane, mouse)).is_err();
            }
            KeyCommand::DisconnectOthers => {
                should_revoke = lease.events.try_send(Event::DisconnectOthers).is_err();
            }
        }
        if should_revoke {
            self.revoke();
        }
    }

    fn begin_rename(
        &mut self,
        target_tab: Option<Uuid>,
        display: Option<crate::sync::metadata::DisplayLayout>,
    ) {
        let Some(lease) = self.lease.as_mut() else {
            return;
        };
        let display = display.unwrap_or_else(|| self.scope.metadata.display());
        let tab_id = target_tab.unwrap_or(lease.location.tab);
        let (label, manual) = display
            .layout
            .workspaces
            .iter()
            .find(|workspace| workspace.id == lease.location.workspace)
            .and_then(|workspace| {
                workspace
                    .tabs
                    .iter()
                    .enumerate()
                    .find(|(_, tab)| tab.id == tab_id)
                    .map(|(index, tab)| {
                        (
                            tab.display_name(index, &display.titles),
                            tab.manual_name.as_deref(),
                        )
                    })
            })
            .unwrap_or_else(|| (String::new(), None));
        lease.naming = Some(super::super::ui::rename::NameEditor::for_tab(
            tab_id, &label, manual,
        ));
    }

    fn invoke_plugin_action(&mut self, plugin_id: String, action_id: String, title: String) {
        let Some(lease) = self.lease.as_mut() else {
            return;
        };
        let should_revoke = match self.scope.invoke_plugin_command(&plugin_id, &action_id) {
            Ok(Some(req)) if !corvid_protocol::valid_launcher_argv(&req.argv) => {
                lease.set_notice(format!(
                    "Plugin '{plugin_id}' provided an invalid launch command."
                ));
                false
            }
            Ok(Some(req)) => {
                let axis = match req.target {
                    corvid_extension_host::PluginLaunchTarget::SplitHorizontal
                        if lease.keymap.panes =>
                    {
                        Some(corvid_core::layout::Axis::Horizontal)
                    }
                    corvid_extension_host::PluginLaunchTarget::SplitVertical
                        if lease.keymap.panes =>
                    {
                        Some(corvid_core::layout::Axis::Vertical)
                    }
                    _ => None,
                };
                let cmd = super::super::ui::keys::TabCommand::Launch {
                    launch: Launch {
                        argv: req.argv.into_iter().map(std::ffi::OsString::from).collect(),
                        display_label: Some(req.label),
                        use_shell_env: true,
                        ..Default::default()
                    },
                    axis,
                };
                lease.switch_pending = true;
                lease.navigation_dirty = true;
                lease.events.try_send(Event::Tab(cmd)).is_err()
            }
            Ok(None) => {
                lease.set_notice(format!("Ran {title}"));
                lease.navigation_dirty = true;
                false
            }
            Err(message) => {
                lease.set_notice(message);
                lease.navigation_dirty = true;
                false
            }
        };
        if should_revoke {
            self.revoke();
        }
    }

    fn apply_toggle_command_palette(&mut self, route: InputRoute) -> Reply<()> {
        let lease = self.lease.as_mut().ok_or_else(stale_route)?;
        let terminal = self.terminal.as_ref().ok_or_else(terminal_fault)?;
        if route != lease.route || terminal.is_clean_exit() {
            return Err(stale_route());
        }
        if lease.paste.is_some() {
            return Err(input_busy());
        }
        if lease.leader.is_some() {
            let exited = terminal.is_held_exit();
            lease.leader = None;
            let _ = exited;
        }
        lease.command_help = false;
        lease.confirm_restart = false;
        lease.notice = None;
        lease.naming = None;
        if lease.is_command_palette_open() {
            lease.overlay = None;
        } else if lease.keymap.workspace_ui {
            let display = self.scope.metadata.display();
            lease.overlay = Some(Overlay::open(
                super::super::ui::navigation::Kind::Commands,
                &display.layout,
                lease.location,
            ));
        }
        lease.navigation_dirty = true;
        Ok(())
    }

    fn apply_mouse_click(
        &mut self,
        route: InputRoute,
        mouse: super::super::ui::navigation::Mouse,
    ) -> Reply<()> {
        let lease = self.lease.as_mut().ok_or_else(stale_route)?;
        let terminal = self.terminal.as_mut().ok_or_else(terminal_fault)?;
        if route != lease.route || !lease.keymap.workspace_ui {
            return Err(stale_route());
        }
        // Refresh the hosted renderer's input mode after the route has changed.
        let size = self
            .scope
            .content(lease.viewport, lease.location, lease.keymap);
        terminal
            .session
            .render(None, size, None)
            .map_err(|_| terminal_fault())?;
        if !terminal.is_held_exit() {
            let (bytes, swallow) = encode_mouse_click(mouse, &terminal.session.rendered_meta());
            if !bytes.is_empty() {
                if !terminal.session.keys(bytes) {
                    return Err(overloaded());
                }
                lease.swallow_release = swallow;
            }
        }
        Ok(())
    }

    fn apply_paste_begin(
        &mut self,
        route: InputRoute,
        sequence: u64,
        id: Uuid,
        request_id: Option<String>,
    ) -> Reply<()> {
        let lease = self.lease.as_mut().ok_or_else(stale_route)?;
        let terminal = self.terminal.as_mut().ok_or_else(terminal_fault)?;
        lease.check_input(route, sequence, terminal)?;
        if terminal.session.paste_pending() {
            return Err(input_busy());
        }
        if !lease.command_help && lease.naming.is_none() {
            let exited = terminal.is_held_exit();
            lease.flush_leader(&mut terminal.session, exited)?;
        }
        lease.paste = Some(Paste::new(id, route, request_id));
        lease.input_sequence = sequence;
        Ok(())
    }

    fn apply_paste_chunk(&mut self, id: Uuid, bytes: &[u8]) -> Reply<()> {
        let lease = self.lease.as_mut().ok_or_else(stale_route)?;
        let mut paste = lease.paste.take().ok_or_else(stale_route)?;
        paste.check(id, lease.route)?;
        paste.append(bytes)?;
        lease.paste = Some(paste);
        Ok(())
    }

    fn apply_paste_end(&mut self, id: Uuid) -> Reply<()> {
        let lease = self.lease.as_mut().ok_or_else(stale_route)?;
        let terminal = self.terminal.as_mut().ok_or_else(terminal_fault)?;
        let paste = lease.paste.take().ok_or_else(stale_route)?;
        paste.check(id, lease.route)?;
        if terminal.is_clean_exit() {
            return Err(stale_route());
        }
        let bytes = paste.finish();
        if let Some(editor) = &mut lease.naming {
            editor.append(&String::from_utf8_lossy(&bytes));
        } else if !terminal.is_held_exit() && lease.overlay.is_none() && !lease.command_help {
            let non_empty = !bytes.is_empty();
            if !terminal.session.paste(bytes) {
                return Err(input_busy());
            }
            if non_empty {
                let id = terminal.id;
                self.scope
                    .registry
                    .request(move |registry| registry.record_terminal_input(id));
            }
        }
        Ok(())
    }

    fn apply_resize(
        &mut self,
        connection_generation: u64,
        viewport: corvid_core::Viewport,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Reply<()> {
        let lease = self.lease.as_mut().ok_or_else(stale_route)?;
        let terminal = self.terminal.as_mut().ok_or_else(terminal_fault)?;
        if connection_generation != lease.route.connection_generation {
            return Err(stale_route());
        }
        if terminal.session.paste_pending() {
            return Err(input_busy());
        }
        let revision = lease
            .route
            .view_revision
            .checked_add(1)
            .ok_or_else(overloaded)?;
        let generation = lease
            .render_generation
            .checked_add(1)
            .ok_or_else(overloaded)?;
        let next_viewport = TuiViewport {
            outer: viewport,
            cell_width_px,
            cell_height_px,
            ..lease.viewport
        };
        terminal
            .resize_active_with_cell_size(
                self.scope
                    .content(next_viewport, lease.location, lease.keymap),
                cell_width_px,
                cell_height_px,
            )
            .map_err(|_| terminal_fault())?;
        lease.viewport = next_viewport;
        if let Some(cache) = &mut lease.composition {
            cache.visible = None;
            cache.pending_layout = None;
        }
        lease.leader = None;
        if let Some(paste) = lease.paste.take()
            && lease
                .events
                .try_send(Event::Error {
                    request_id: paste.request_id,
                    fault: stale_route(),
                })
                .is_err()
        {
            self.revoke();
            return Ok(());
        }
        terminal.dirty = true;
        lease.route.view_revision = revision;
        lease.render_generation = generation;
        lease.previous = None;
        bump_version(&self.screen_version);
        if lease
            .events
            .try_send(Event::ViewChanged {
                route: lease.route,
                viewport,
                cell_width_px,
                cell_height_px,
            })
            .is_err()
        {
            self.revoke();
        }
        Ok(())
    }

    fn apply_redraw(&mut self, view_revision: u64) -> Reply<()> {
        let lease = self.lease.as_mut().ok_or_else(stale_route)?;
        let terminal = self.terminal.as_mut().ok_or_else(terminal_fault)?;
        if view_revision != lease.route.view_revision {
            return Err(stale_route());
        }
        lease.render_generation = lease
            .render_generation
            .checked_add(1)
            .ok_or_else(overloaded)?;
        lease.previous = None;
        lease.in_flight = None;
        terminal.dirty = true;
        Ok(())
    }
}

fn open_previous_command(lease: &mut Lease, terminal: &mut Running) {
    let rows = lease.history_rows();
    match terminal.session.history(false) {
        Ok(history) => match HistoryView::open_previous(history, rows) {
            Ok(view) => {
                lease.history = Some(view);
                lease.navigation_dirty = true;
            }
            Err(message) => lease.set_notice(message),
        },
        Err(_) => lease.set_notice("Terminal history is unavailable."),
    }
}

fn copy_last_output(lease: &mut Lease, terminal: &mut Running) {
    match terminal.session.history(false) {
        Ok(history) => match corvid_protocol::history::last_command_output(&history) {
            Ok(output) if corvid_protocol::valid_clipboard_text(&output.text) => {
                let _ = lease.events.try_send(Event::ClipboardWrite {
                    route: lease.route,
                    text: output.text,
                    user_initiated: true,
                });
                lease.set_notice(if output.truncated {
                    "Copied last command output (older rows omitted)"
                } else {
                    "Copied last command output"
                });
            }
            Ok(_) => lease.set_notice("Last command output exceeds the 64 KiB clipboard limit."),
            Err(corvid_protocol::history::CommandOutputError::NoCommands) => {
                lease.set_notice("No command markers in this terminal.");
            }
            Err(corvid_protocol::history::CommandOutputError::NoOutput) => {
                lease.set_notice("Last command produced no output.");
            }
        },
        Err(_) => lease.set_notice("Terminal history is unavailable."),
    }
}
