use std::sync::Arc;

use corvid_async::mpsc;
use corvid_core::layout::{CloseTarget, Location};
use corvid_core::{InputRoute, Viewport};
use corvid_protocol::ProtocolFault;
use uuid::Uuid;

use super::actor::RegistryActor;
use super::{
    Active, ClientView, EVENT_CAPACITY, MAX_PTY_WORKERS, Registry, Reply, ReservedSwitch, View,
    Workspaces, busy, disconnect_client, input_busy, limit, target_gone, writer_required,
};
use crate::runtime::executor::Task;
use crate::terminal::{AttachSpec, Keymap, Launch, TerminalHandle};

pub(super) struct SlotReservation {
    pub(super) registry: RegistryActor,
    pub(super) pane: Uuid,
    pub(super) release_pane_claim: Option<Uuid>,
    pub(super) release_all_claims: Option<Uuid>,
    pub(super) release_workspace_claim: Option<(Uuid, Uuid)>,
    pub(super) cleanup_created_layout: Option<Location>,
    pub(super) armed: bool,
}

impl SlotReservation {
    pub(super) fn for_pane(registry: RegistryActor, pane: Uuid) -> Self {
        Self {
            registry,
            pane,
            release_pane_claim: None,
            release_all_claims: None,
            release_workspace_claim: None,
            cleanup_created_layout: None,
            armed: true,
        }
    }

    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for SlotReservation {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let pane = self.pane;
        let release_pane_claim = self.release_pane_claim;
        let release_all_claims = self.release_all_claims;
        let release_workspace_claim = self.release_workspace_claim;
        let cleanup_created_layout = self.cleanup_created_layout;
        self.registry.defer(move |registry| {
            if let Some(slot) = registry.slots.get_mut(&pane) {
                slot.reserved = false;
            }
            if let Some(client) = release_pane_claim {
                registry.remove_pane_claim(pane, client);
            }
            if let Some(client) = release_all_claims {
                registry.release_claims(client);
            }
            if let Some((workspace, client)) = release_workspace_claim
                && registry
                    .claims
                    .get(&workspace)
                    .is_some_and(|claim| claim.client == client)
            {
                registry.claims.remove(&workspace);
            }
            if let Some(location) = cleanup_created_layout
                && !registry.has_live_at(location)
            {
                if let Some(slot) = registry.slots.remove(&location.pane) {
                    registry.retired.push(slot.task);
                }
                let mut current = registry.metadata.layout();
                if Arc::make_mut(&mut current)
                    .close(CloseTarget::Pane(location))
                    .is_ok()
                {
                    registry.publish_layout(current, Vec::new());
                }
            }
        });
    }
}

#[derive(Clone, Copy)]
pub(super) struct Claim {
    pub(super) client: Uuid,
    pub(super) generation: u64,
}

pub(super) struct Slot {
    pub(super) workspace: Uuid,
    pub(super) terminal: TerminalHandle,
    pub(super) task: Task,
    pub(super) reserved: bool,
    pub(super) resume_token: Option<(Uuid, Uuid)>,
}

impl Workspaces {
    pub(crate) async fn disconnect_others(&self, active: &Active) -> Reply<u32> {
        let active = active.view();
        self.registry
            .request(move |registry| {
                let caller = active.route.client_id;
                let workspace = active.location.workspace;
                registry.require_route(active.route)?;
                registry.require_pane_writer(caller, active.location)?;
                let mut count = 0;
                for (id, client) in &mut registry.clients {
                    if *id != caller
                        && client
                            .view
                            .as_ref()
                            .is_some_and(|view| view.location.workspace == workspace)
                    {
                        count += u32::from(disconnect_client(&mut client.disconnect));
                    }
                }
                Ok(count)
            })
            .await
    }

    pub(crate) async fn release(&self, client: Uuid) {
        self.registry
            .request(move |registry| {
                registry.release_claims(client);
                registry.controllers.disconnect(client);
                if registry.clients.remove(&client).is_some() {
                    registry.publish(vec![(super::Group::Client(client), Vec::new())]);
                }
            })
            .await
    }

    pub(crate) async fn claim(
        &self,
        client: Uuid,
        workspace: Uuid,
        viewport: Viewport,
    ) -> Reply<u64> {
        self.registry
            .request(move |registry| {
                if registry
                    .metadata
                    .layout()
                    .locate(Some(workspace), None)
                    .is_none()
                {
                    return Err(target_gone());
                }
                if registry.clients[&client].keymap.pane_writer {
                    registry.check_workspace_writer(client, workspace)?;
                    return Ok(registry.clients[&client].generation);
                }
                if let Some(claim) = registry.claims.get(&workspace) {
                    return if claim.client == client {
                        Ok(claim.generation)
                    } else {
                        Err(busy())
                    };
                }
                if registry.has_shared_writer_or_reservation(workspace) {
                    return Err(busy());
                }
                let generation = registry.next_generation()?;
                registry
                    .claims
                    .insert(workspace, Claim { client, generation });
                registry.resize_hidden(client, viewport, None);
                registry.publish_client(client);
                Ok(generation)
            })
            .await
    }

    pub(super) fn reserve_view(
        &self,
        registry: &mut Registry,
        old: &View,
        location: Location,
        lease_generation: u64,
        launch: Option<Launch>,
        created_layout: bool,
    ) -> Reply<ReservedSwitch> {
        let revision = old.route.view_revision.checked_add(1).ok_or_else(limit)?;
        let keymap = registry.clients[&old.route.client_id].keymap;
        let terminal_colors = registry.clients[&old.route.client_id]
            .terminal_colors
            .clone();
        registry.check_not_closing(location)?;
        let terminal = self.reserve_slot(registry, location, launch.is_some())?;
        if keymap.pane_writer {
            registry.insert_claim(location, keymap, old.route.client_id, lease_generation);
        }
        let (events, receiver) = mpsc::channel(EVENT_CAPACITY);
        let spec = AttachSpec {
            location,
            client_id: old.route.client_id,
            generation: old.route.connection_generation,
            lease_generation,
            revision,
            dormant: true,
            keymap,
            viewport: old.viewport,
            launch,
            terminal_colors,
            events,
        };
        Ok(ReservedSwitch {
            location,
            terminal,
            spec,
            events: receiver,
            created_layout,
            reservation: SlotReservation {
                registry: self.registry.clone(),
                pane: location.pane,
                release_pane_claim: keymap.pane_writer.then_some(old.route.client_id),
                release_workspace_claim: None,
                release_all_claims: None,
                cleanup_created_layout: created_layout.then_some(location),
                armed: true,
            },
        })
    }

    pub(super) fn reserve_slot(
        &self,
        registry: &mut Registry,
        location: Location,
        launch: bool,
    ) -> Reply<TerminalHandle> {
        if let Some(slot) = registry.slots.get_mut(&location.pane) {
            if slot.reserved {
                return Err(busy());
            }
            slot.reserved = true;
            return Ok(slot.terminal.clone());
        }
        if !launch {
            return Err(ProtocolFault::new(
                "NoTerminal",
                "use corvid attach --new to start a terminal",
            ));
        }
        if registry.slots.len() + registry.retired.len() >= MAX_PTY_WORKERS {
            return Err(limit());
        }
        let scope = self.launch_scope(location);
        let (terminal, task) = TerminalHandle::start(scope);
        registry.slots.insert(
            location.pane,
            Slot {
                workspace: location.workspace,
                terminal: terminal.clone(),
                task,
                reserved: true,
                resume_token: None,
            },
        );
        Ok(terminal)
    }
}

impl Registry {
    pub(super) fn sweep(&mut self) {
        self.retired.retain(|worker| !worker.is_finished());
        let inactive: Vec<_> = self
            .slots
            .iter()
            .filter_map(|(pane, slot)| {
                (!slot.reserved && !slot.terminal.has_live_terminal() && !slot.terminal.has_view())
                    .then_some(*pane)
            })
            .collect();
        for pane in inactive {
            if let Some(slot) = self.slots.remove(&pane) {
                self.retired.push(slot.task);
            }
        }
    }

    pub(super) fn check_attach(&self, location: Location, keymap: Keymap) -> Reply<()> {
        self.check_not_closing(location)?;
        if self.claims.contains_key(&location.workspace)
            || if keymap.pane_writer {
                self.pane_claims.contains_key(&location.pane)
            } else {
                self.has_shared_writer_or_reservation(location.workspace)
            }
        {
            return Err(busy());
        }
        Ok(())
    }

    pub(super) fn require_writer(&self, client: Uuid, workspace: Uuid) -> Reply<u64> {
        let claim = self.claims.get(&workspace).ok_or_else(writer_required)?;
        if claim.client != client {
            return Err(busy());
        }
        Ok(claim.generation)
    }

    fn has_shared_writer_or_reservation(&self, workspace: Uuid) -> bool {
        self.slots.iter().any(|(pane, slot)| {
            slot.workspace == workspace && (slot.reserved || self.pane_claims.contains_key(pane))
        })
    }

    fn writer_at(&self, location: Location) -> Option<&Claim> {
        self.claims
            .get(&location.workspace)
            .or_else(|| self.pane_claims.get(&location.pane))
    }

    pub(super) fn writer_view(&self, workspace: Uuid) -> Option<&ClientView> {
        self.clients
            .values()
            .filter_map(|client| client.view.as_ref())
            .filter(|view| view.location.workspace == workspace)
            .max_by_key(|view| view.route.connection_generation)
    }

    pub(super) fn takeover_source(&self, location: Location) -> Reply<Option<InputRoute>> {
        self.check_not_closing(location)?;
        let Some(claim) = self.writer_at(location) else {
            return Ok(None);
        };
        self.clients
            .get(&claim.client)
            .and_then(|client| client.view.as_ref())
            .filter(|view| view.location == location)
            .map(|view| Some(view.route))
            .ok_or_else(busy)
    }

    pub(super) fn resume_source(
        &self,
        location: Location,
        token: Option<Uuid>,
    ) -> Reply<Option<InputRoute>> {
        self.check_not_closing(location)?;
        let Some(claim) = self.writer_at(location) else {
            return Ok(None);
        };
        let token = token.ok_or_else(busy)?;
        self.clients
            .get(&claim.client)
            .filter(|client| client.resume_token == Some(token))
            .and_then(|client| client.view.as_ref())
            .filter(|view| {
                view.location == location && view.route.writer_lease_generation == claim.generation
            })
            .map(|view| Some(view.route))
            .ok_or_else(busy)
    }

    pub(super) fn require_pane_writer(&self, client: Uuid, location: Location) -> Reply<u64> {
        let claim = self.writer_at(location).ok_or_else(writer_required)?;
        if claim.client != client {
            return Err(busy());
        }
        Ok(claim.generation)
    }

    pub(super) fn check_workspace_writer(&self, client: Uuid, workspace: Uuid) -> Reply<()> {
        if self
            .claims
            .get(&workspace)
            .is_some_and(|claim| claim.client != client)
        {
            return Err(busy());
        }
        Ok(())
    }

    pub(super) fn check_not_closing(&self, location: Location) -> Reply<()> {
        if self.closing.iter().any(|target| target.contains(location)) {
            return Err(input_busy());
        }
        Ok(())
    }

    pub(super) fn check_pane_available(&self, client: Uuid, location: Location) -> Reply<()> {
        self.check_not_closing(location)?;
        if self
            .writer_at(location)
            .is_some_and(|claim| claim.client != client)
        {
            return Err(busy());
        }
        Ok(())
    }

    pub(super) fn insert_claim(
        &mut self,
        location: Location,
        keymap: Keymap,
        client: Uuid,
        generation: u64,
    ) {
        let claim = Claim { client, generation };
        if keymap.pane_writer {
            self.pane_claims.insert(location.pane, claim);
        } else {
            self.claims.insert(location.workspace, claim);
        }
    }

    pub(super) fn remove_pane_claim(&mut self, pane: Uuid, client: Uuid) {
        if self
            .pane_claims
            .get(&pane)
            .is_some_and(|claim| claim.client == client)
        {
            self.pane_claims.remove(&pane);
        }
    }

    pub(super) fn release_claims(&mut self, client: Uuid) {
        self.claims.retain(|_, claim| claim.client != client);
        self.pane_claims.retain(|_, claim| claim.client != client);
    }

    pub(super) fn movable_terminal(&self, location: Location) -> Reply<Uuid> {
        let slot = self.slots.get(&location.pane).ok_or_else(target_gone)?;
        if slot.reserved || slot.terminal.has_view() {
            return Err(ProtocolFault::new(
                "InputBusy",
                "select another tab before moving this terminal",
            ));
        }
        if !slot.terminal.has_live_terminal() {
            return Err(target_gone());
        }
        self.terminals
            .iter()
            .find_map(|(id, current)| (*current == location).then_some(*id))
            .ok_or_else(target_gone)
    }

    pub(super) fn next_generation(&mut self) -> Reply<u64> {
        self.generation = self.generation.checked_add(1).ok_or_else(limit)?;
        Ok(self.generation)
    }
}
