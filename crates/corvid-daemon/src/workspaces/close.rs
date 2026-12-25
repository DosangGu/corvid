use std::collections::HashSet;
use std::sync::Arc;

use corvid_core::layout::{CloseTarget, Layout, Location};
use uuid::Uuid;

use super::{
    Active, ActiveTarget, ClientRoute, Registry, Reply, ReservedSwitch, ReservedSwitchTerminal,
    Switched, Workspaces, input_busy, limit, open_pane, target_gone, writer_required,
};
use crate::sync::publication::{Group, Projection};

pub(crate) enum Closed {
    Unchanged,
    Switched(Box<Switched>),
    Detached,
}

struct Closing(super::RegistryActor, CloseTarget);

impl Drop for Closing {
    fn drop(&mut self) {
        let target = self.1;
        self.0
            .defer(move |registry| registry.closing.retain(|pending| *pending != target));
    }
}

impl Workspaces {
    pub(crate) async fn close(&self, old: &Active, target: CloseTarget) -> Reply<Closed> {
        let client = old.route.client_id;
        let source = old.view();
        enum CloseDestination {
            None,
            Terminal(ReservedSwitch),
            Plugin(Location),
        }
        let reservation = self
            .transaction(move |registry, workspaces| {
                let old = &source;
                registry.require_route(old.route)?;
                registry.require_workspace_control(client, old.location)?;
                if target.workspace() != old.location.workspace {
                    return Err(writer_required());
                }
                let previous = registry.metadata.layout();
                let mut layout = Arc::clone(&previous);
                let removed = Arc::make_mut(&mut layout)
                    .close(target)
                    .map_err(|_| target_gone())?;
                for location in &removed {
                    registry.check_pane_available(client, *location)?;
                    if registry
                        .slots
                        .get(&location.pane)
                        .is_some_and(|slot| slot.reserved)
                    {
                        return Err(input_busy());
                    }
                }
                if !target.contains(old.location) {
                    registry.commit_close(layout, &removed, target, client, false, None);
                    return Ok(None);
                }
                let dest = match registry.close_destination(&previous, &layout, old) {
                    None => CloseDestination::None,
                    Some(location) if layout.is_plugin_pane(location) => {
                        CloseDestination::Plugin(location)
                    }
                    Some(location) => CloseDestination::Terminal(workspaces.reserve_view(
                        registry,
                        old,
                        location,
                        old.route.writer_lease_generation,
                        None,
                        false,
                    )?),
                };
                registry.closing.push(target);
                Ok(Some((dest, Closing(workspaces.registry.clone(), target))))
            })
            .await?;
        let Some((dest, _closing)) = reservation else {
            return Ok(Closed::Unchanged);
        };

        let (destination, reserved_parts, mut reservation, plugin_dest) = match dest {
            CloseDestination::None => (None, None, None, None),
            CloseDestination::Plugin(location) => (None, None, None, Some(location)),
            CloseDestination::Terminal(ReservedSwitch::Terminal(term)) => {
                let ReservedSwitchTerminal {
                    location,
                    terminal,
                    spec,
                    events,
                    reservation,
                    ..
                } = *term;
                (
                    Some(location.pane),
                    Some((location, terminal, spec, events)),
                    Some(reservation),
                    None,
                )
            }
            CloseDestination::Terminal(ReservedSwitch::Plugin { location, .. }) => {
                (None, None, None, Some(location))
            }
        };
        let result = async {
            let next = match (reserved_parts, plugin_dest) {
                (Some((location, terminal, spec, events)), _) => Some(
                    self.open_close_destination(location, terminal, spec, events)
                        .await?,
                ),
                (None, Some(location)) => {
                    let next_revision = old.route.view_revision.checked_add(1).ok_or_else(limit)?;
                    Some(Active {
                        location,
                        viewport: old.viewport,
                        route: ClientRoute {
                            client_id: old.route.client_id,
                            connection_generation: old.route.connection_generation,
                            view_revision: next_revision,
                            writer_lease_generation: old.route.writer_lease_generation,
                            terminal_id: None,
                        },
                        target: ActiveTarget::Plugin,
                        resume_token: None,
                        terminal_colors: old.terminal_colors.clone(),
                    })
                }
                (None, None) => None,
            };
            let paste_discarded = match old.terminal_handle() {
                Some((old_terminal, old_route)) => old_terminal.fence(old_route).await?,
                None => false,
            };
            Ok::<_, corvid_protocol::ProtocolFault>((next, paste_discarded))
        }
        .await;

        self.registry
            .request(move |registry| {
                if let Some(mut guard) = reservation.take() {
                    guard.disarm();
                }
                if let Some(pane) = destination {
                    if let Some(slot) = registry.slots.get_mut(&pane) {
                        slot.reserved = false;
                    }
                    if result.is_err() {
                        registry.remove_pane_claim(pane, client);
                    }
                }
                let (next, paste_discarded) = result?;
                // Apply to the latest layout so disjoint edits made during fencing survive.
                let mut layout = registry.metadata.layout();
                let removed = Arc::make_mut(&mut layout)
                    .close(target)
                    .map_err(|_| target_gone())?;
                registry.commit_close(
                    layout,
                    &removed,
                    target,
                    client,
                    true,
                    next.as_ref().map(Active::view).as_ref(),
                );
                Ok(match next {
                    Some(active) => Closed::Switched(Box::new(Switched {
                        active,
                        paste_discarded,
                    })),
                    None => Closed::Detached,
                })
            })
            .await
    }

    pub(crate) async fn close_exited(&self, old: &Active, terminal_id: Uuid) -> Reply<Closed> {
        let client = old.route.client_id;
        let source = old.view();
        let old_pane = source.location.pane;
        let target = CloseTarget::Pane(old.location);
        enum ExitedDestination {
            None,
            Terminal(ReservedSwitch),
            Plugin(Location),
        }
        let reservation = self
            .transaction(move |registry, workspaces| {
                let Some(entry) = registry.clients.get(&client) else {
                    return Ok(None);
                };
                if entry.generation != source.route.connection_generation {
                    return Ok(None);
                }
                let matches_exit = registry.pending_exit_closes.get(&source.location.pane)
                    == Some(&(client, source.location))
                    || registry.terminals.get(&terminal_id) == Some(&source.location);
                if !matches_exit {
                    return Ok(None);
                }

                let previous = registry.metadata.layout();
                let mut layout = Arc::clone(&previous);
                if Arc::make_mut(&mut layout).close(target).is_err() {
                    registry.pending_exit_closes.remove(&source.location.pane);
                    return Ok(None);
                }
                let dest = match registry.close_destination(&previous, &layout, &source) {
                    None => ExitedDestination::None,
                    Some(location) if layout.is_plugin_pane(location) => {
                        ExitedDestination::Plugin(location)
                    }
                    Some(location) => ExitedDestination::Terminal(workspaces.reserve_view(
                        registry,
                        &source,
                        location,
                        source.route.writer_lease_generation,
                        None,
                        false,
                    )?),
                };
                registry.closing.push(target);
                Ok(Some((dest, Closing(workspaces.registry.clone(), target))))
            })
            .await?;
        let Some((dest, _closing)) = reservation else {
            return Ok(Closed::Detached);
        };

        let (destination, reserved_parts, mut reservation, plugin_dest) = match dest {
            ExitedDestination::None => (None, None, None, None),
            ExitedDestination::Plugin(location) => (None, None, None, Some(location)),
            ExitedDestination::Terminal(ReservedSwitch::Terminal(term)) => {
                let ReservedSwitchTerminal {
                    location,
                    terminal,
                    spec,
                    events,
                    reservation,
                    ..
                } = *term;
                (
                    Some(location.pane),
                    Some((location, terminal, spec, events)),
                    Some(reservation),
                    None,
                )
            }
            ExitedDestination::Terminal(ReservedSwitch::Plugin { location, .. }) => {
                (None, None, None, Some(location))
            }
        };
        let next = match (reserved_parts, plugin_dest) {
            (Some((location, terminal, spec, events)), _) => self
                .open_close_destination(location, terminal, spec, events)
                .await
                .ok(),
            (None, Some(location)) => {
                old.route
                    .view_revision
                    .checked_add(1)
                    .map(|next_revision| Active {
                        location,
                        viewport: old.viewport,
                        route: ClientRoute {
                            client_id: old.route.client_id,
                            connection_generation: old.route.connection_generation,
                            view_revision: next_revision,
                            writer_lease_generation: old.route.writer_lease_generation,
                            terminal_id: None,
                        },
                        target: ActiveTarget::Plugin,
                        resume_token: None,
                        terminal_colors: old.terminal_colors.clone(),
                    })
            }
            (None, None) => None,
        };

        self.registry
            .request(move |registry| {
                if let Some(mut guard) = reservation.take() {
                    guard.disarm();
                }
                if let Some(pane) = destination {
                    if let Some(slot) = registry.slots.get_mut(&pane) {
                        slot.reserved = false;
                    }
                    if next.is_none() {
                        registry.remove_pane_claim(pane, client);
                    }
                }
                registry.pending_exit_closes.remove(&old_pane);
                let mut layout = registry.metadata.layout();
                if let Ok(removed) = Arc::make_mut(&mut layout).close(target) {
                    registry.commit_close(
                        layout,
                        &removed,
                        target,
                        client,
                        true,
                        next.as_ref().map(Active::view).as_ref(),
                    );
                } else {
                    if let Some(active) = &next {
                        registry.set_view(&active.view());
                    } else if let Some(entry) = registry.clients.get_mut(&client) {
                        entry.view = None;
                    }
                    let projection = registry.client_projection(client);
                    registry.publish(vec![projection]);
                }
                Ok(match next {
                    Some(active) => Closed::Switched(Box::new(Switched {
                        active,
                        paste_discarded: false,
                    })),
                    None => Closed::Detached,
                })
            })
            .await
    }

    async fn open_close_destination(
        &self,
        location: Location,
        terminal: crate::terminal::TerminalHandle,
        spec: crate::terminal::AttachSpec,
        events: corvid_async::mpsc::Receiver<crate::terminal::Event>,
    ) -> Reply<Active> {
        let active = open_pane(terminal, location, spec, events).await?;
        let (handle, route) = active
            .terminal_handle()
            .expect("close destination must be a terminal");
        handle.activate(route, active.viewport).await?;
        Ok(active)
    }
}

impl Registry {
    fn close_destination(
        &self,
        previous: &Layout,
        layout: &Layout,
        old: &super::View,
    ) -> Option<Location> {
        let here = old.location;
        let client = old.route.client_id;
        let plugin_panes_enabled = self
            .clients
            .get(&client)
            .is_some_and(|c| c.plugin_panes_enabled);
        let available_pane = |workspace, tab| {
            layout.panes(workspace, tab).into_iter().find(|location| {
                if layout.is_plugin_pane(*location) {
                    return plugin_panes_enabled && self.check_not_closing(*location).is_ok();
                }
                self.slots
                    .get(&location.pane)
                    .is_some_and(|slot| !slot.reserved && slot.terminal.has_live_terminal())
                    && self.check_pane_available(client, *location).is_ok()
            })
        };
        if let Some(location) = available_pane(here.workspace, here.tab) {
            return Some(location);
        }
        let workspace = previous
            .workspaces
            .iter()
            .find(|workspace| workspace.id == here.workspace)?;
        let index = workspace.tabs.iter().position(|tab| tab.id == here.tab)?;
        (1..workspace.tabs.len())
            .flat_map(|distance| [Some(index + distance), index.checked_sub(distance)])
            .flatten()
            .filter_map(|index| workspace.tabs.get(index))
            .find_map(|tab| available_pane(here.workspace, tab.id))
    }

    pub(super) fn retire_closed_panes(
        &mut self,
        removed: &[Location],
        projections: &mut Vec<Projection>,
    ) {
        let panes: HashSet<Uuid> = removed.iter().map(|location| location.pane).collect();
        let mut titles_changed = false;
        for pane in &panes {
            self.pane_claims.remove(pane);
            self.pending_exit_closes.remove(pane);
            if let Some(slot) = self.slots.remove(pane) {
                self.retired.push(slot.task);
            }
            if self.titles.contains_key(pane) {
                Arc::make_mut(&mut self.titles).remove(pane);
                titles_changed = true;
            }
            self.metadata.publish_exit_status(*pane, None);
            self.metadata.publish_program_status(*pane, None);
            self.metadata.publish_program_resume(*pane, None);
            self.metadata.publish_reported_directory(*pane, None);
            self.metadata.publish_execution_context(*pane, None);
            self.metadata.publish_user_vars(*pane, Vec::new());
        }
        self.terminals.retain(|id, location| {
            if !panes.contains(&location.pane) {
                return true;
            }
            self.terminal_observations.remove(id);
            self.terminal_hosts.remove(id);
            self.terminal_exits.remove(id);
            projections.push((Group::Terminal(*id), Vec::new()));
            false
        });
        if titles_changed {
            self.metadata.publish_display(&self.titles);
        }
        if let Some(snapshots) = self.snapshots.clone()
            && !panes.is_empty()
        {
            let closed_panes: Vec<Uuid> = panes.into_iter().collect();
            if compio::runtime::Runtime::try_current().is_some() {
                crate::runtime::executor::spawn(async move {
                    let _ = crate::runtime::executor::blocking(move || {
                        for pane in closed_panes {
                            snapshots.remove_pane(pane);
                        }
                    })
                    .await;
                })
                .detach();
            } else {
                for pane in closed_panes {
                    snapshots.remove_pane(pane);
                }
            }
        }
    }

    pub(super) fn close_pending_exit_panes(&mut self, client: Uuid) {
        let pending: Vec<Location> = self
            .pending_exit_closes
            .iter()
            .filter_map(|(_, (owner, location))| (*owner == client).then_some(*location))
            .collect();
        if pending.is_empty() {
            return;
        }
        let mut layout = self.metadata.layout();
        let mut projections = Vec::new();
        let mut changed = false;
        for location in pending {
            self.pending_exit_closes.remove(&location.pane);
            if self.closing.iter().any(|target| target.contains(location))
                || self.pane_claims.contains_key(&location.pane)
                || self
                    .slots
                    .get(&location.pane)
                    .is_some_and(|slot| slot.reserved)
            {
                continue;
            }
            if let Ok(removed) = Arc::make_mut(&mut layout).close(CloseTarget::Pane(location)) {
                self.retire_closed_panes(&removed, &mut projections);
                changed = true;
            }
        }
        if changed {
            self.publish_layout(layout, projections);
        }
    }

    fn commit_close(
        &mut self,
        layout: Arc<Layout>,
        removed: &[Location],
        _target: CloseTarget,
        client: Uuid,
        moved: bool,
        next: Option<&super::View>,
    ) {
        let mut projections = Vec::new();
        self.retire_closed_panes(removed, &mut projections);
        if let Some(next) = next {
            self.set_view(next);
        } else if moved && let Some(entry) = self.clients.get_mut(&client) {
            entry.view = None;
        }
        projections.push(self.client_projection(client));
        self.publish_layout(layout, projections);
        if moved {
            self.close_pending_exit_panes(client);
        }
    }
}
