use std::time::Instant;

use corvid_core::InputRoute;
use corvid_core::layout::Location;
use corvid_protocol::{COMMAND_TIMEOUT, ProtocolFault};
use uuid::Uuid;

use super::controllers::no_client;
use super::{Active, Registry, Reply, ReservedSwitch, Workspaces, open_pane, target_gone};
use crate::terminal::InputMode;

#[derive(Clone)]
pub(super) struct FocusTarget {
    pub(super) client: Uuid,
    pub(super) run: Uuid,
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
    Restored(InputRoute),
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
    pub(crate) async fn focus_own_agent(
        &self,
        old: &Active,
        run: Uuid,
        location: Location,
    ) -> Result<Focused, Box<FocusRejected>> {
        let target = FocusTarget {
            client: old.route.client_id,
            run,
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
        let mut reservation = reserved.reservation;
        let result = self
            .switch_focus(
                old,
                target,
                destination,
                (
                    reserved.location,
                    reserved.terminal,
                    reserved.spec,
                    reserved.events,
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
            if old.route.terminal_id == destination.terminal {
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
        if next.route.terminal_id != destination.terminal {
            return Err(target_gone().into());
        }
        target.require_time()?;
        if let Err(fault) = old.terminal.freeze(old.route).await {
            let recovery = if fault.code == "Timeout" {
                self.restore_source(old).await
            } else {
                FocusRecovery::Unchanged
            };
            return Err(Box::new(FocusRejected { fault, recovery }));
        }

        let committed = async {
            target.require_time()?;
            next.terminal.activate(next.route, next.viewport).await?;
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
        let restored = old.terminal.thaw(old.route).await;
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
                    view.route = route;
                    view.input_mode = InputMode::Passthrough;
                    FocusRecovery::Restored(route)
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

        let (location, terminal) = self.agent_terminal(target.run)?;
        let FocusAuthorization::Writer { location: expected } = target.authorization;
        if location != expected {
            return Err(target_gone());
        }
        let lease = if client.keymap.pane_writer {
            let view = client.view.as_ref().expect("validated client view");
            if view.location.workspace != location.workspace {
                return Err(super::writer_required());
            }
            self.check_pane_available(target.client, location)?;
            view.route.writer_lease_generation
        } else {
            self.require_writer(target.client, location.workspace)?
        };
        debug_assert_eq!(client.view.as_ref().unwrap().route.client_id, target.client);
        Ok(FocusDestination {
            location,
            terminal,
            lease,
        })
    }

    pub(super) fn agent_terminal(&self, run: Uuid) -> Reply<(Location, Uuid)> {
        self.require_publication()?;
        let terminal = self.agents.focus_terminal(run).ok_or_else(target_gone)?;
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

    pub(super) fn require_route(&self, route: InputRoute) -> Reply<()> {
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

    fn attach_target(tab: Option<&str>, agent_run: Option<Uuid>) -> AttachTarget {
        AttachTarget {
            agent_run,
            pane: None,
            take_over: false,
            expected_terminal: None,
            resume_token: None,
            issue_resume_token: false,
            offer_recovery: false,
            terminal_colors: None,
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
            launch: agent_run.is_none().then(|| Launch {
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

    async fn observe_agent(workspaces: &Workspaces, target: &Active) -> Uuid {
        let terminal = target.route.terminal_id;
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
        Uuid::parse_str(&workspaces.agents().await.agents[0].agent_run_id).unwrap()
    }

    #[compio::test]
    async fn attaching_by_run_opens_its_exact_pane_and_respects_the_existing_writer() {
        let workspaces = workspaces();
        let target = attach(&workspaces, Some("Agent")).await;
        let run = observe_agent(&workspaces, &target).await;
        let fault = workspaces
            .attach(Uuid::new_v4(), attach_target(None, Some(run)), None)
            .await
            .err()
            .expect("an attached agent pane must keep its writer");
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
            .expect("an unknown run must never attach a default pane");
        assert!(
            matches!(fault, crate::workspaces::AttachFailure::Fault(fault) if fault.code == "TargetGone")
        );

        let (location, terminal) = (target.location, target.route.terminal_id);
        target.terminal.retire_view(target.route).await.unwrap();
        workspaces.release(target.route.client_id).await;
        let active = workspaces
            .attach(Uuid::new_v4(), attach_target(None, Some(run)), None)
            .await
            .unwrap();
        assert_eq!(active.location, location);
        assert_eq!(active.route.terminal_id, terminal);
    }

    #[compio::test]
    async fn expired_focus_after_fence_restores_source_with_a_new_input_token() {
        let workspaces = workspaces();
        let target = attach(&workspaces, None).await;
        let run = observe_agent(&workspaces, &target).await;
        let expected_location = target.location;
        workspaces.release(target.route.client_id).await;
        drop(target);

        let mut old = attach(&workspaces, Some("Source")).await;
        let client = old.route.client_id;
        let focus = FocusTarget {
            client,
            run,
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
        let next = open_pane(
            reserved.terminal,
            reserved.location,
            reserved.spec,
            reserved.events,
        )
        .await
        .unwrap();
        old.terminal
            .action(
                client,
                None,
                Action::Input {
                    route: old.route,
                    sequence: 1,
                    bytes: vec![KEY_LEADER],
                },
            )
            .await
            .unwrap();
        old.terminal.freeze(old.route).await.unwrap();
        assert_eq!(
            workspaces.clients().await.clients[0].input_mode,
            Some(TuiInputMode::Command as i32)
        );
        next.terminal
            .activate(next.route, next.viewport)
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
        assert_eq!(client_state.view_revision, Some(restored.view_revision));
        assert_eq!(
            client_state.input_mode,
            Some(TuiInputMode::Passthrough as i32)
        );
        assert_eq!(
            client_state.terminal_id.as_deref(),
            Some(restored.terminal_id.to_string().as_str())
        );

        old.terminal
            .action(
                client,
                None,
                Action::Input {
                    route: old.route,
                    sequence: 2,
                    bytes: b"stale".to_vec(),
                },
            )
            .await
            .unwrap();
        timeout(COMMAND_TIMEOUT, async {
            loop {
                if let Event::Error { fault, .. } =
                    old.events.recv().await.expect("source view closed")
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
