use std::time::Instant;

use corvid_core::layout::Location;
use corvid_protocol::{COMMAND_TIMEOUT, ProtocolFault};
use uuid::Uuid;

use super::{
    Active, ClientRoute, Registry, Reply, ReservedSwitch, ReservedSwitchTerminal, Workspaces,
    no_client, open_pane, target_gone,
};
use crate::terminal::InputMode;

#[derive(Clone)]
pub(super) struct FocusTarget {
    pub(super) client: Uuid,
    pub(super) terminal: Uuid,
    pub(super) authorization: FocusAuthorization,
    pub(super) expires: Instant,
}

#[derive(Clone)]
pub(super) enum FocusAuthorization {
    Writer { location: Location },
}

pub(crate) struct Focused {
    pub(crate) active: Option<Active>,
}

pub(crate) struct FocusRejected {
    pub(crate) fault: ProtocolFault,
    pub(crate) recovery: FocusRecovery,
}

pub(crate) enum FocusRecovery {
    Unchanged,
    Restored(ClientRoute),
    Lost,
}

impl From<ProtocolFault> for Box<FocusRejected> {
    fn from(fault: ProtocolFault) -> Self {
        Box::new(FocusRejected {
            fault,
            recovery: FocusRecovery::Unchanged,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FocusDestination {
    location: Location,
    terminal: Uuid,
    lease: u64,
}

enum Prepared {
    Current,
    Move(FocusDestination, Box<ReservedSwitch>),
}

impl Workspaces {
    pub(crate) async fn focus_own_terminal(
        &self,
        old: &Active,
        terminal: Uuid,
        location: Location,
    ) -> Result<Focused, Box<FocusRejected>> {
        let target = FocusTarget {
            client: old.route.client_id,
            terminal,
            authorization: FocusAuthorization::Writer { location },
            expires: Instant::now() + COMMAND_TIMEOUT,
        };
        self.focus_target(old, &target).await
    }

    async fn focus_target(
        &self,
        old: &Active,
        target: &FocusTarget,
    ) -> Result<Focused, Box<FocusRejected>> {
        let (destination, reserved) = match self.prepare_focus(old, target).await? {
            Prepared::Current => {
                return Ok(Focused { active: None });
            }
            Prepared::Move(destination, reserved) => (destination, *reserved),
        };
        let ReservedSwitch::Terminal(term) = reserved else {
            unreachable!("focus destination must be a terminal");
        };
        let ReservedSwitchTerminal {
            location: reserved_location,
            terminal: reserved_terminal,
            spec: reserved_spec,
            events: reserved_events,
            mut reservation,
            ..
        } = *term;
        let result = self
            .switch_focus(
                old,
                target,
                destination,
                (
                    reserved_location,
                    reserved_terminal,
                    reserved_spec,
                    reserved_events,
                ),
            )
            .await;
        let client = old.route.client_id;
        self.registry
            .request(move |registry| {
                reservation.disarm();
                if let Some(slot) = registry.slots.get_mut(&destination.location.pane) {
                    slot.reserved = false;
                }
                if result.is_err() {
                    registry.remove_pane_claim(destination.location.pane, client);
                }
                result
            })
            .await
    }

    async fn prepare_focus(&self, old: &Active, target: &FocusTarget) -> Reply<Prepared> {
        let old = old.view();
        let target = target.clone();
        self.transaction(move |registry, workspaces| {
            let destination = registry.focus_destination(&target)?;
            registry.require_route(old.route)?;
            if old.route.terminal_id == Some(destination.terminal) {
                return Ok(Prepared::Current);
            }
            let reserved = workspaces.reserve_view(
                registry,
                &old,
                destination.location,
                destination.lease,
                None,
                false,
            )?;
            Ok(Prepared::Move(destination, Box::new(reserved)))
        })
        .await
    }

    async fn switch_focus(
        &self,
        old: &Active,
        target: &FocusTarget,
        destination: FocusDestination,
        reserved_parts: (
            Location,
            crate::terminal::TerminalHandle,
            crate::terminal::AttachSpec,
            corvid_async::mpsc::Receiver<crate::terminal::Event>,
        ),
    ) -> Result<Focused, Box<FocusRejected>> {
        let (reserved_location, reserved_terminal, reserved_spec, reserved_events) = reserved_parts;
        let next = open_pane(
            reserved_terminal,
            reserved_location,
            reserved_spec,
            reserved_events,
        )
        .await?;
        if next.route.terminal_id != Some(destination.terminal) {
            return Err(target_gone().into());
        }
        target.require_time()?;
        if let Some((old_terminal, old_route)) = old.terminal_handle()
            && let Err(fault) = old_terminal.freeze(old_route).await
        {
            let recovery = if fault.code == "Timeout" {
                self.restore_source(old).await
            } else {
                FocusRecovery::Unchanged
            };
            return Err(Box::new(FocusRejected { fault, recovery }));
        }

        let committed = async {
            target.require_time()?;
            let (next_terminal, next_route) = next
                .terminal_handle()
                .expect("focus destination must be a terminal");
            next_terminal.activate(next_route, next.viewport).await?;
            self.commit_focus(old, &next, target, destination).await
        }
        .await;
        match committed {
            Ok(()) => Ok(Focused { active: Some(next) }),
            Err(fault) => {
                drop(next);
                let recovery = self.restore_source(old).await;
                Err(Box::new(FocusRejected { fault, recovery }))
            }
        }
    }

    async fn commit_focus(
        &self,
        old: &Active,
        next: &Active,
        target: &FocusTarget,
        expected: FocusDestination,
    ) -> Reply<()> {
        let old = old.view();
        let next = next.view();
        let target = target.clone();
        self.registry
            .request(move |registry| {
                let destination = registry.focus_destination(&target)?;
                registry.require_route(old.route)?;
                if destination != expected
                    || next.route.writer_lease_generation != destination.lease
                {
                    return Err(target_gone());
                }
                registry.record_view(&next);
                Ok(())
            })
            .await
    }

    async fn restore_source(&self, old: &Active) -> FocusRecovery {
        let Some((old_terminal, old_route)) = old.terminal_handle() else {
            return FocusRecovery::Unchanged;
        };
        let restored = old_terminal.thaw(old_route).await;
        let old = old.view();
        self.registry
            .request(move |registry| {
                let Some(view) = registry
                    .clients
                    .get_mut(&old.route.client_id)
                    .and_then(|client| client.view.as_mut())
                    .filter(|view| view.route == old.route)
                else {
                    return FocusRecovery::Lost;
                };
                let recovery = if let Ok(route) = restored {
                    let client_route = ClientRoute::from(route);
                    view.route = client_route;
                    view.input_mode = InputMode::Passthrough;
                    FocusRecovery::Restored(client_route)
                } else {
                    registry
                        .clients
                        .get_mut(&old.route.client_id)
                        .expect("client still exists")
                        .view = None;
                    FocusRecovery::Lost
                };
                registry.publish_client(old.route.client_id);
                recovery
            })
            .await
    }
}

impl FocusTarget {
    fn require_time(&self) -> Reply<()> {
        if Instant::now() < self.expires {
            Ok(())
        } else {
            Err(ProtocolFault::new(
                "Timeout",
                "focus command expired before commit",
            ))
        }
    }
}

impl Registry {
    fn focus_destination(&self, target: &FocusTarget) -> Reply<FocusDestination> {
        target.require_time()?;
        self.require_publication()?;
        let client = self
            .clients
            .get(&target.client)
            .filter(|client| client.view.is_some())
            .ok_or_else(no_client)?;

        let (location, terminal) = self.live_terminal(target.terminal)?;
        let FocusAuthorization::Writer { location: expected } = target.authorization;
        if location != expected {
            return Err(target_gone());
        }
        let view = client.view.as_ref().expect("validated client view");
        if view.location.workspace != location.workspace {
            return Err(super::writer_required());
        }
        self.check_pane_available(target.client, location)?;
        let lease = view.route.writer_lease_generation;
        debug_assert_eq!(client.view.as_ref().unwrap().route.client_id, target.client);
        Ok(FocusDestination {
            location,
            terminal,
            lease,
        })
    }

    pub(super) fn live_terminal(&self, terminal: Uuid) -> Reply<(Location, Uuid)> {
        self.require_publication()?;
        let location = *self.terminals.get(&terminal).ok_or_else(target_gone)?;
        if !self
            .slots
            .get(&location.pane)
            .is_some_and(|slot| slot.terminal.has_live_terminal())
        {
            return Err(target_gone());
        }
        Ok((location, terminal))
    }

    pub(super) fn require_route(&self, route: ClientRoute) -> Reply<()> {
        if self
            .clients
            .get(&route.client_id)
            .and_then(|client| client.view.as_ref())
            .is_some_and(|view| view.route == route)
        {
            Ok(())
        } else {
            Err(no_client())
        }
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use std::ffi::OsString;

    use crate::runtime::executor::time::timeout;
    use corvid_core::layout::Layout;
    use corvid_core::{KEY_LEADER, Viewport};
    use corvid_protocol::COMMAND_TIMEOUT;
    use corvid_protocol::wire::TuiInputMode;

    use super::*;
    use crate::sync::metadata::MetadataUpdates;
    use crate::terminal::{Action, Event, Keymap, Launch, TuiViewport};
    use crate::workspaces::AttachTarget;

    fn workspaces() -> Workspaces {
        let metadata = MetadataUpdates::in_memory(Layout::empty_terminal());
        Workspaces::new(metadata)
    }

    fn attach_target(tab: Option<&str>, terminal_id: Option<Uuid>) -> AttachTarget {
        AttachTarget {
            terminal_id,
            pane: None,
            take_over: false,
            expected_terminal: None,
            resume_token: None,
            issue_resume_token: false,
            offer_recovery: false,
            terminal_colors: None,
            palette_shortcut_hint: None,
            plugin_panes_enabled: false,
            workspace: None,
            tab: None,
            new_workspace: None,
            workspace_directory: None,
            fallback_directory: None,
            new_tab: tab.map(str::to_owned),
            keymap: Keymap::default(),
            viewport: TuiViewport {
                outer: Viewport::new(80, 24).unwrap(),
                status_bar: false,
                cell_width_px: 0,
                cell_height_px: 0,
            },
            launch: terminal_id.is_none().then(|| Launch {
                argv: ["/bin/sleep", "30"].map(OsString::from).to_vec(),
                cwd: None,
                if_empty: false,
                ..Default::default()
            }),
        }
    }

    async fn attach(workspaces: &Workspaces, tab: Option<&str>) -> Active {
        workspaces
            .attach(Uuid::new_v4(), attach_target(tab, None), None)
            .await
            .unwrap()
    }

    async fn observe_terminal(workspaces: &Workspaces, target: &Active) -> Uuid {
        let terminal = target.route.terminal_id.expect("terminal active");
        workspaces
            .registry
            .request(move |registry| {
                registry.record_program_status(
                    terminal,
                    Some(corvid_protocol::wire::ProgramStatus {
                        phase: corvid_protocol::wire::ProgramPhase::Working as i32,
                        wait_kind: 0,
                        progress: None,
                        app: "claude".to_owned(),
                        title: String::new(),
                        message: String::new(),
                        osc_7501: true,
                        session_id: None,
                    }),
                );
            })
            .await;
        terminal
    }

    #[compio::test]
    async fn attaching_by_terminal_id_opens_its_exact_pane_and_respects_the_existing_writer() {
        let workspaces = workspaces();
        let target = attach(&workspaces, Some("Agent")).await;
        let term_id = observe_terminal(&workspaces, &target).await;
        let fault = workspaces
            .attach(Uuid::new_v4(), attach_target(None, Some(term_id)), None)
            .await
            .err()
            .expect("an attached pane must keep its writer");
        assert!(
            matches!(fault, crate::workspaces::AttachFailure::Fault(fault) if fault.code == "WorkspaceBusy")
        );

        let fault = workspaces
            .attach(
                Uuid::new_v4(),
                attach_target(None, Some(Uuid::new_v4())),
                None,
            )
            .await
            .err()
            .expect("an unknown terminal must never attach a default pane");
        assert!(
            matches!(fault, crate::workspaces::AttachFailure::Fault(fault) if fault.code == "TargetGone")
        );

        let (location, terminal) = (target.location, target.route.terminal_id.expect("terminal"));
        if let Some((handle, route)) = target.terminal_handle() {
            handle.retire_view(route).await.unwrap();
        }
        workspaces.release(target.route.client_id).await;
        let active = workspaces
            .attach(Uuid::new_v4(), attach_target(None, Some(term_id)), None)
            .await
            .unwrap();
        assert_eq!(active.location, location);
        assert_eq!(active.route.terminal_id, Some(terminal));
    }

    #[compio::test]
    async fn expired_focus_after_fence_restores_source_with_a_new_input_token() {
        let workspaces = workspaces();
        let target = attach(&workspaces, None).await;
        let term_id = observe_terminal(&workspaces, &target).await;
        let expected_location = target.location;
        workspaces.release(target.route.client_id).await;
        drop(target);

        let mut old = attach(&workspaces, Some("Source")).await;
        let client = old.route.client_id;
        let focus = FocusTarget {
            client,
            terminal: term_id,
            authorization: FocusAuthorization::Writer {
                location: expected_location,
            },
            expires: Instant::now() + COMMAND_TIMEOUT,
        };

        let Prepared::Move(destination, reserved) =
            workspaces.prepare_focus(&old, &focus).await.unwrap()
        else {
            panic!("focus must prepare a distinct view");
        };
        let ReservedSwitch::Terminal(term) = *reserved else {
            panic!("focus destination must be a terminal");
        };
        let ReservedSwitchTerminal {
            terminal,
            location,
            spec,
            events,
            ..
        } = *term;
        let next = open_pane(terminal, location, spec, events).await.unwrap();
        let (old_handle, old_route) = old.terminal_handle().expect("old terminal");
        old_handle
            .action(
                client,
                None,
                Action::Input {
                    route: old_route,
                    sequence: 1,
                    bytes: vec![KEY_LEADER],
                },
            )
            .await
            .unwrap();
        old_handle.freeze(old_route).await.unwrap();
        assert_eq!(
            workspaces.clients().await.clients[0]
                .pane_writer_view
                .as_ref()
                .map(|view| view.input_mode),
            Some(TuiInputMode::Command as i32)
        );
        let (next_handle, next_route) = next.terminal_handle().expect("next terminal");
        next_handle
            .activate(next_route, next.viewport)
            .await
            .unwrap();

        let expired = FocusTarget {
            expires: Instant::now() - COMMAND_TIMEOUT,
            ..focus
        };
        let fault = workspaces
            .commit_focus(&old, &next, &expired, destination)
            .await
            .unwrap_err();
        assert_eq!(fault.code, "Timeout");
        drop(next);
        let FocusRecovery::Restored(restored) = workspaces.restore_source(&old).await else {
            panic!("source was not restored");
        };
        assert_eq!(restored.terminal_id, old.route.terminal_id);
        assert_eq!(restored.view_revision, old.route.view_revision + 1);
        let client_state = workspaces.clients().await.clients.pop().unwrap();
        let pane_view = client_state.pane_writer_view.as_ref().unwrap();
        assert_eq!(pane_view.view_revision, restored.view_revision);
        assert_eq!(pane_view.input_mode, TuiInputMode::Passthrough as i32);
        assert_eq!(
            pane_view.terminal_id,
            restored.terminal_id.expect("terminal").to_string()
        );

        let (old_handle, old_route) = old.terminal_handle().expect("old terminal");
        old_handle
            .action(
                client,
                None,
                Action::Input {
                    route: old_route,
                    sequence: 2,
                    bytes: b"stale".to_vec(),
                },
            )
            .await
            .unwrap();
        timeout(COMMAND_TIMEOUT, async {
            loop {
                if let Event::Error { fault, .. } = old
                    .terminal_events_mut()
                    .expect("old terminal events")
                    .recv()
                    .await
                    .expect("source view closed")
                {
                    assert_eq!(fault.code, "StaleRoute");
                    break;
                }
            }
        })
        .await
        .unwrap();
        workspaces.release(client).await;
        drop(old);
        workspaces.shutdown().await.unwrap();
    }
}
