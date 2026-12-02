use std::time::Instant;

use corvid_async::mpsc::error::TrySendError;
use corvid_core::InputRoute;
use corvid_core::layout::Location;
use corvid_protocol::wire::FocusApplied;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::{COMMAND_TIMEOUT, ProtocolFault};
use uuid::Uuid;

use super::controllers::{Sender, no_client};
use super::{Active, Registry, Reply, ReservedSwitch, Workspaces, open_pane, target_gone};
use crate::projection::selection;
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
    Binding { controller: String, revision: u64 },
    Writer { location: Location },
}

pub(crate) struct FocusDispatch {
    target: FocusTarget,
    receipt: Sender,
}

impl FocusDispatch {
    pub(super) fn new(target: FocusTarget, receipt: Sender) -> Self {
        Self { target, receipt }
    }

    pub(crate) fn complete(self, outcome: Reply<FocusApplied>) {
        self.receipt
            .send_replace(Some(outcome.map(Body::FocusApplied)));
    }
}

pub(crate) struct Focused {
    pub(crate) reply: FocusApplied,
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
    Current(FocusApplied),
    Move(FocusDestination, Box<ReservedSwitch>),
}

impl Workspaces {
    pub(crate) async fn focus(
        &self,
        old: &Active,
        dispatch: &FocusDispatch,
    ) -> Result<Focused, Box<FocusRejected>> {
        self.focus_target(old, &dispatch.target).await
    }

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
            Prepared::Current(reply) => {
                return Ok(Focused {
                    reply,
                    active: None,
                });
            }
            Prepared::Move(destination, reserved) => (destination, *reserved),
        };
        let result = self.switch_focus(old, target, destination, reserved).await;
        let client = old.route.client_id;
        self.registry
            .request(move |registry| {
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
                return Ok(Prepared::Current(registry.focus_reply(&target, &old)?));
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
        reserved: ReservedSwitch,
    ) -> Result<Focused, Box<FocusRejected>> {
        let next = open_pane(
            reserved.terminal,
            reserved.location,
            reserved.spec,
            reserved.events,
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
            Ok(reply) => Ok(Focused {
                reply,
                active: Some(next),
            }),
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
    ) -> Reply<FocusApplied> {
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
                registry.focus_reply(&target, &next)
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
    pub(super) fn dispatch_focus(&self, dispatch: FocusDispatch) {
        if let Err(fault) = self.focus_destination(&dispatch.target) {
            dispatch.complete(Err(fault));
            return;
        }
        let client = &self.clients[&dispatch.target.client];
        if let Err(error) = client.focuses.try_send(dispatch) {
            let (dispatch, fault) = match error {
                TrySendError::Full(dispatch) => (
                    dispatch,
                    ProtocolFault::new("InputBusy", "client has a pending focus command"),
                ),
                TrySendError::Closed(dispatch) => (dispatch, no_client()),
            };
            dispatch.complete(Err(fault));
        }
    }

    fn focus_destination(&self, target: &FocusTarget) -> Reply<FocusDestination> {
        target.require_time()?;
        self.require_publication()?;
        let client = self
            .clients
            .get(&target.client)
            .filter(|client| client.view.is_some() && !client.focuses.is_closed())
            .ok_or_else(no_client)?;
        if let FocusAuthorization::Binding {
            controller,
            revision,
        } = &target.authorization
        {
            self.controllers
                .verify(target.client, controller, *revision)?;
        }

        let (location, terminal) = self.agent_terminal(target.run)?;
        if matches!(target.authorization, FocusAuthorization::Writer { location: expected } if location != expected)
        {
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
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let terminal = self
            .agents
            .focus_terminal(run)
            .filter(|(_, owner)| owner.is_none_or(|owner| owner.is_current()))
            .map(|(terminal, _)| terminal);
        #[cfg(windows)]
        let terminal = self.agents.focus_terminal(run);
        let terminal = terminal.ok_or_else(target_gone)?;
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

    fn focus_reply(&self, target: &FocusTarget, view: &super::View) -> Reply<FocusApplied> {
        Ok(FocusApplied {
            client_id: target.client.to_string(),
            agent_run_id: target.run.to_string(),
            terminal_id: view.route.terminal_id.to_string(),
            selection: Some(selection(view.location)),
            view_revision: view.route.view_revision,
            commit_sequence: self.publication.sequence()?,
        })
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::sync::Arc;

    use crate::executor::time::timeout;
    use corvid_async::mpsc;
    use corvid_core::agent::{ProcessLiveness, Provider, Source};
    use corvid_core::layout::Layout;
    use corvid_core::{KEY_LEADER, Viewport};
    use corvid_protocol::COMMAND_TIMEOUT;
    use corvid_protocol::wire::TuiInputMode;

    use super::*;
    use crate::agents::ManagedLaunch;
    use crate::collector::HookEnvironment;
    use crate::identity::Identity;
    use crate::metadata::MetadataUpdates;
    use crate::process::{self, ProcessImage};
    use crate::terminal::{Action, Event, Keymap, Launch, TuiViewport};
    use crate::workspaces::{AttachTarget, ControllerCommand};

    fn workspaces() -> Workspaces {
        let metadata = MetadataUpdates::in_memory(Layout::empty_terminal());
        let identity = Identity {
            host_id: Uuid::new_v4().to_string(),
            epoch: Uuid::new_v4().to_string(),
        };
        Workspaces::new(
            metadata,
            Arc::new(HookEnvironment {
                shell_commands: None,
                runtime: PathBuf::from("/tmp"),
                identity: Arc::new(identity),
            }),
        )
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
                provider: None,
                if_empty: false,
            }),
        }
    }

    async fn attach(
        workspaces: &Workspaces,
        tab: Option<&str>,
    ) -> (Active, mpsc::Receiver<FocusDispatch>) {
        let (sender, receiver) = mpsc::channel(1);
        let active = workspaces
            .attach(Uuid::new_v4(), attach_target(tab, None), sender, None, None)
            .await
            .unwrap();
        (active, receiver)
    }

    async fn observe_agent(workspaces: &Workspaces, target: &Active) -> (Uuid, ManagedLaunch) {
        let registry = workspaces.registry.downgrade();
        let location = target.location;
        let terminal = target.route.terminal_id;
        let managed = crate::executor::blocking(move || {
            let managed = ManagedLaunch::reserve(
                &registry,
                location,
                terminal,
                Provider::Claude,
                false,
                None,
            )
            .unwrap();
            let incarnation = process::incarnation(std::process::id(), process::boot_id().unwrap());
            let owner =
                incarnation.and_then(|incarnation| ProcessImage::capture(incarnation, None));
            managed.started(
                ProcessLiveness::Running,
                Source::ProcessProbe,
                incarnation,
                owner,
            );
            managed
        })
        .await
        .unwrap();
        let run = Uuid::parse_str(&workspaces.agents().await.agents[0].agent_run_id).unwrap();
        (run, managed)
    }

    #[compio::test]
    async fn attaching_by_run_opens_its_exact_pane_and_respects_the_existing_writer() {
        let workspaces = workspaces();
        let (target, _mailbox) = attach(&workspaces, Some("Agent")).await;
        let (run, _managed) = observe_agent(&workspaces, &target).await;
        let (sender, _receiver) = mpsc::channel(1);
        let fault = workspaces
            .attach(
                Uuid::new_v4(),
                attach_target(None, Some(run)),
                sender.clone(),
                None,
                None,
            )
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
                sender.clone(),
                None,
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
            .attach(
                Uuid::new_v4(),
                attach_target(None, Some(run)),
                sender,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(active.location, location);
        assert_eq!(active.route.terminal_id, terminal);
    }

    #[compio::test]
    async fn revoking_binding_after_fence_restores_source_with_a_new_input_token() {
        let workspaces = workspaces();
        let (target, _target_mailbox) = attach(&workspaces, None).await;
        let (run, managed) = observe_agent(&workspaces, &target).await;
        workspaces.release(target.route.client_id).await;
        drop(target);

        let (mut old, _source_mailbox) = attach(&workspaces, Some("Source")).await;
        let client = old.route.client_id;
        let offer = workspaces
            .issue_pairing_code(client, old.route.connection_generation)
            .await
            .unwrap();
        let code = Uuid::parse_str(&offer.code).unwrap();
        let Body::ClientBindingRegistered(binding) = workspaces
            .controller_command("controller", "pair", ControllerCommand::Register { code })
            .await
            .unwrap()
        else {
            panic!("missing binding")
        };
        let target = FocusTarget {
            client,
            run,
            authorization: FocusAuthorization::Binding {
                controller: "controller".to_owned(),
                revision: binding.binding_revision,
            },
            expires: Instant::now() + COMMAND_TIMEOUT,
        };

        let Prepared::Move(destination, reserved) =
            workspaces.prepare_focus(&old, &target).await.unwrap()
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
        workspaces
            .controller_command(
                "controller",
                "unpair",
                ControllerCommand::Unregister {
                    client,
                    revision: binding.binding_revision,
                },
            )
            .await
            .unwrap();

        let fault = workspaces
            .commit_focus(&old, &next, &target, destination)
            .await
            .unwrap_err();
        assert_eq!(fault.code, "StaleBinding");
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
        drop(managed);
        workspaces.shutdown().await.unwrap();
    }
}
