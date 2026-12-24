use std::sync::atomic::Ordering;

use corvid_async::mpsc;
use corvid_core::InputRoute;
use corvid_protocol::ProtocolFault;

use super::super::handle::{
    AttachSpec, Event, Reply, input_busy, overloaded, stale_route, terminal_fault,
};
use super::super::launch::spawn_error_message;
use super::super::lease::Lease;
use super::super::ui::status::TuiViewport;
use super::{Running, Worker, load_cold_seed};

impl Worker {
    pub(super) fn attach(&mut self, spec: AttachSpec) -> Reply<InputRoute> {
        if self.lease.is_some() {
            return Err(ProtocolFault::new(
                "WorkspaceBusy",
                "workspace already has a writer",
            ));
        }
        let content = self
            .scope
            .content(spec.viewport, spec.location, spec.keymap);
        let launch = spec
            .launch
            .filter(|launch| !launch.if_empty || self.terminal.is_none());
        match (&mut self.terminal, launch) {
            (Some(terminal), None) if !terminal.is_viewable() => return Err(terminal_fault()),
            (Some(_), None) if spec.dormant => {}
            (Some(terminal), None) => {
                terminal
                    .resize_with_cell_size(
                        content,
                        spec.viewport.cell_width_px,
                        spec.viewport.cell_height_px,
                    )
                    .map_err(|_| terminal_fault())?;
                self.bump_screen_version();
            }
            (Some(_), Some(_)) => {
                return Err(ProtocolFault::new(
                    "TerminalExists",
                    "attach to the existing terminal",
                ));
            }
            (None, Some(launch)) => {
                let display_label = launch.display_label.clone();
                let cold_seed = load_cold_seed(&self.scope);
                self.terminal = Some(
                    Running::spawn(launch, content, &self.scope, cold_seed).map_err(|error| {
                        ProtocolFault::new(
                            "TerminalStartFailed",
                            &spawn_error_message(display_label.as_deref(), &error),
                        )
                    })?,
                );
                self.live.store(true, Ordering::Release);
                self.bump_screen_version();
            }
            (None, None) => {
                return Err(ProtocolFault::new(
                    "NoTerminal",
                    "no terminal is running in this pane",
                ));
            }
        }
        let terminal = self.terminal.as_mut().ok_or_else(terminal_fault)?;
        if let Some(colors) = spec.terminal_colors {
            let _ = terminal.session.set_colors(*colors);
        }
        terminal.dirty = true;
        let route = InputRoute {
            client_id: spec.client_id,
            terminal_id: terminal.id,
            connection_generation: spec.generation,
            view_revision: spec.revision,
            writer_lease_generation: spec.lease_generation,
        };
        self.lease = Some(Lease::new(
            route,
            spec.events,
            !spec.dormant,
            spec.keymap,
            spec.viewport,
            spec.location,
            spec.palette_shortcut_hint,
        ));
        self.viewing.store(true, Ordering::Release);
        Ok(route)
    }

    pub(super) fn fence(&mut self, route: InputRoute) -> Reply<bool> {
        let lease = self
            .lease
            .as_ref()
            .filter(|lease| lease.armed && lease.route == route)
            .ok_or_else(stale_route)?;
        let terminal = self.terminal.as_ref().ok_or_else(terminal_fault)?;
        if terminal.session.paste_pending() {
            return Err(input_busy());
        }
        let discarded = lease.paste.is_some();
        self.revoke();
        Ok(discarded)
    }

    pub(super) fn transfer(
        &mut self,
        route: InputRoute,
        spec: AttachSpec,
    ) -> Reply<(InputRoute, mpsc::Sender<Event>)> {
        let lease = self
            .lease
            .as_ref()
            .filter(|lease| lease.route == route && lease.armed && lease.location == spec.location)
            .ok_or_else(stale_route)?;
        let terminal = self
            .terminal
            .as_mut()
            .filter(|terminal| terminal.is_viewable())
            .ok_or_else(terminal_fault)?;
        if lease.frozen
            || lease.switch_pending
            || lease.paste.is_some()
            || terminal.session.paste_pending()
        {
            return Err(input_busy());
        }
        terminal
            .resize_active_with_cell_size(
                self.scope
                    .content(spec.viewport, spec.location, spec.keymap),
                spec.viewport.cell_width_px,
                spec.viewport.cell_height_px,
            )
            .map_err(|_| input_busy())?;
        // Keep the retired connection's event stream alive through the registry commit.
        let previous_events = lease.events.clone();
        let route = InputRoute {
            client_id: spec.client_id,
            terminal_id: terminal.id,
            connection_generation: spec.generation,
            view_revision: spec.revision,
            writer_lease_generation: spec.lease_generation,
        };
        let lease = Lease::new(
            route,
            spec.events,
            true,
            spec.keymap,
            spec.viewport,
            spec.location,
            spec.palette_shortcut_hint,
        );
        self.lease = Some(lease);
        terminal.dirty = true;
        Ok((route, previous_events))
    }

    pub(super) fn freeze(&mut self, route: InputRoute) -> Reply<()> {
        let lease = self
            .lease
            .as_mut()
            .filter(|lease| lease.armed && lease.route == route && !lease.frozen)
            .ok_or_else(stale_route)?;
        let terminal = self
            .terminal
            .as_mut()
            .filter(|terminal| terminal.is_viewable())
            .ok_or_else(terminal_fault)?;
        if lease.switch_pending || lease.paste.is_some() || terminal.session.paste_pending() {
            return Err(input_busy());
        }
        terminal.fence_input().map_err(|_| input_busy())?;
        lease.frozen = true;
        lease.leader = None;
        lease.command_help = false;
        lease.naming = None;
        Ok(())
    }

    pub(super) fn thaw(&mut self, route: InputRoute) -> Reply<InputRoute> {
        let lease = self
            .lease
            .as_mut()
            .filter(|lease| lease.armed && lease.route == route && lease.frozen)
            .ok_or_else(stale_route)?;
        let terminal = self
            .terminal
            .as_mut()
            .filter(|terminal| terminal.is_viewable())
            .ok_or_else(terminal_fault)?;
        let revision = route.view_revision.checked_add(1).ok_or_else(overloaded)?;
        let generation = lease
            .render_generation
            .checked_add(1)
            .ok_or_else(overloaded)?;
        lease.route.view_revision = revision;
        lease.render_generation = generation;
        lease.previous = None;
        lease.in_flight = None;
        lease.frozen = false;
        terminal.dirty = true;
        Ok(lease.route)
    }

    pub(super) fn activate(&mut self, route: InputRoute, viewport: TuiViewport) -> Reply<()> {
        let lease = self
            .lease
            .as_mut()
            .filter(|lease| !lease.armed && lease.route == route)
            .ok_or_else(stale_route)?;
        let terminal = self
            .terminal
            .as_mut()
            .filter(|terminal| terminal.is_viewable())
            .ok_or_else(terminal_fault)?;
        terminal
            .resize_with_cell_size(
                self.scope.content(viewport, lease.location, lease.keymap),
                viewport.cell_width_px,
                viewport.cell_height_px,
            )
            .map_err(|_| terminal_fault())?;
        lease.viewport = viewport;
        terminal.dirty = true;
        lease.armed = true;
        self.bump_screen_version();
        Ok(())
    }
}
