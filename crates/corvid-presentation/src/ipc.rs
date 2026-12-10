use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use compio::time::{sleep, sleep_until, timeout};
use corvid_async::{mpsc, oneshot, watch};
use corvid_companion::{PresentationAddress, PresentationClient};
use corvid_protocol::ProtocolFault;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    GetPresentationSlots, LocalActivation, Ping, PresentedBinding, WaitPresentationChange,
};
use uuid::Uuid;

use crate::model::Snapshot;

const REFRESH: Duration = Duration::from_millis(700);
const RETRY: Duration = Duration::from_secs(1);
const QUERY_TIMEOUT: Duration = Duration::from_secs(4);
const WATCH_WAIT_TIMEOUT: Duration = Duration::from_secs(20);
const PRESENTATION_WATCH_CAPABILITY: &str = "presentation_watch.v1";

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Link {
    #[default]
    Connecting,
    Online,
    Unavailable,
    Incompatible,
}

#[derive(Clone, Default)]
pub struct Display {
    pub link: Link,
    pub snapshot: Option<Arc<Snapshot>>,
    pub last_ready: Option<Instant>,
    pub completion: Option<Completion>,
}

impl Display {
    pub fn accepts(&self, command: &Command) -> bool {
        self.link == Link::Online
            && self.snapshot.as_ref().is_some_and(|snapshot| {
                snapshot.link == command.link
                    && snapshot.page == command.page
                    && snapshot.generation() == Some(command.generation)
            })
    }
}

#[derive(Clone)]
pub struct Completion {
    pub id: Uuid,
    pub message: String,
    pub failed: bool,
    pub paired: Option<PresentedBinding>,
}

pub struct Command {
    pub id: Uuid,
    pub link: Uuid,
    pub page: u32,
    pub generation: Uuid,
    pub body: Body,
}

pub struct DesktopClient {
    pub display: watch::Receiver<Display>,
    pub commands: mpsc::Sender<Command>,
    pub page: watch::Sender<u32>,
    _shutdown: oneshot::Sender<()>,
}

impl DesktopClient {
    pub fn start(
        address: <PresentationAddress as ToOwned>::Owned,
        notify: impl Fn() + Send + 'static,
    ) -> Result<Self> {
        Self::start_scoped(address, None, notify)
    }

    pub fn start_scoped(
        address: <PresentationAddress as ToOwned>::Owned,
        identity: Option<(Uuid, Uuid)>,
        notify: impl Fn() + Send + 'static,
    ) -> Result<Self> {
        let (display, view) = watch::channel(Display::default());
        let (commands, receive) = mpsc::channel(1);
        let (page, pages) = watch::channel(0);
        let (shutdown, stop) = oneshot::channel();
        let (started, startup) = std::sync::mpsc::sync_channel(1);
        let mut worker = Worker {
            display,
            commands: receive,
            page: pages,
            identity,
            notify: Box::new(notify),
        };

        thread::Builder::new()
            .name("corvid-presentation".to_owned())
            .spawn(move || {
                let runtime = compio::runtime::Runtime::new();
                match runtime {
                    Ok(runtime) => {
                        if started.send(Ok(())).is_ok() {
                            runtime.block_on(async {
                                corvid_async::select! {
                                    _ = worker.run(&address) => {}
                                    _ = stop => {}
                                }
                            });
                        }
                    }
                    Err(error) => {
                        let _ = started.send(Err(error));
                    }
                }
            })?;
        startup
            .recv()
            .context("starting the presentation client")??;
        Ok(Self {
            display: view,
            commands,
            page,
            _shutdown: shutdown,
        })
    }
}

struct Worker {
    display: watch::Sender<Display>,
    commands: mpsc::Receiver<Command>,
    page: watch::Receiver<u32>,
    identity: Option<(Uuid, Uuid)>,
    notify: Box<dyn Fn() + Send>,
}

impl Worker {
    async fn run(&mut self, address: &PresentationAddress) {
        loop {
            let error = match PresentationClient::connect(address).await {
                Ok(client) => match self.follow(address, client).await {
                    Ok(()) => return,
                    Err(error) => error,
                },
                Err(error) => error,
            };
            self.publish(|display| display.link = failed_link(&error));
            sleep(RETRY).await;
        }
    }

    async fn follow(
        &mut self,
        address: &PresentationAddress,
        mut client: PresentationClient,
    ) -> Result<()> {
        let link = Uuid::new_v4();
        let supports_watch = client
            .session()
            .capabilities
            .iter()
            .any(|cap| cap == PRESENTATION_WATCH_CAPABILITY);
        if supports_watch {
            let watch_client = timeout(QUERY_TIMEOUT, PresentationClient::connect(address))
                .await
                .context("connecting presentation watch client timed out")??;
            ensure!(
                watch_client.session().host_id == client.session().host_id
                    && watch_client.session().server_epoch == client.session().server_epoch,
                "companion session changed during watch setup"
            );
            let (watch_client, initial_rev) =
                wait_presentation_change(watch_client, 0, QUERY_TIMEOUT).await;
            let mut revision = initial_rev.context("initial presentation revision probe")?;
            self.refresh(&mut client, link).await?;

            let mut wait = std::pin::pin!(wait_presentation_change(
                watch_client,
                revision,
                WATCH_WAIT_TIMEOUT
            ));
            loop {
                let mut should_refresh = false;
                let completion = corvid_async::select! {
                    command = self.commands.recv() => {
                        let Some(command) = command else { return Ok(()) };
                        should_refresh = true;
                        if !self.display.borrow().accepts(&command) || *self.page.borrow() != command.page {
                            Some(Completion {
                                id: command.id,
                                message: "Display changed. Review the updated slots and try again.".to_owned(),
                                failed: true,
                                paired: None,
                            })
                        } else {
                            Some(self.execute(&mut client, command).await?)
                        }
                    }
                    change = self.page.changed() => {
                        if change.is_err() {
                            return Ok(());
                        }
                        should_refresh = true;
                        None
                    }
                    (watch_client, changed) = &mut wait => {
                        let next_rev = changed?;
                        if next_rev > revision {
                            revision = next_rev;
                            should_refresh = true;
                        } else {
                            let ping = timeout(QUERY_TIMEOUT, client.request(Body::Ping(Ping {})))
                                .await
                                .context("presentation keepalive ping timed out")??;
                            ensure!(matches!(ping, Body::Pong(_)), "unexpected ping response");
                            if next_rev == 0 {
                                sleep(REFRESH).await;
                            }
                        }
                        wait.set(wait_presentation_change(watch_client, revision, WATCH_WAIT_TIMEOUT));
                        None
                    }
                };
                if should_refresh {
                    let refreshed = self.refresh(&mut client, link).await;
                    if let Some(completion) = completion {
                        self.publish(|display| display.completion = Some(completion));
                    }
                    refreshed?;
                }
            }
        } else {
            self.refresh(&mut client, link).await?;
            let mut refresh_at = Instant::now() + REFRESH;
            loop {
                let periodic = async {
                    sleep_until(refresh_at).await;
                    refresh_at = Instant::now() + REFRESH;
                };
                let completion = corvid_async::select! {
                    command = self.commands.recv() => {
                        let Some(command) = command else { return Ok(()) };
                        if !self.display.borrow().accepts(&command) || *self.page.borrow() != command.page {
                            Some(Completion {
                                id: command.id,
                                message: "Display changed. Review the updated slots and try again.".to_owned(),
                                failed: true,
                                paired: None,
                            })
                        } else {
                            Some(self.execute(&mut client, command).await?)
                        }
                    }
                    change = self.page.changed() => {
                        if change.is_err() {
                            return Ok(());
                        }
                        None
                    }
                    _ = periodic => None,
                };
                let refreshed = self.refresh(&mut client, link).await;
                if let Some(completion) = completion {
                    self.publish(|display| display.completion = Some(completion));
                }
                refreshed?;
            }
        }
    }

    async fn refresh(&mut self, client: &mut PresentationClient, link: Uuid) -> Result<()> {
        let page = *self.page.borrow_and_update();
        let query = Body::GetPresentationSlots(GetPresentationSlots {
            count: None,
            overflow_page: page,
        });
        let reply = timeout(QUERY_TIMEOUT, client.request(query))
            .await
            .context("slot refresh timed out")??;
        let Body::PresentationSlots(slots) = reply else {
            bail!("unexpected slot response");
        };
        let snapshot = Arc::new(Snapshot::new(link, client.session(), page, slots)?);
        if let Some((host, controller)) = self.identity {
            ensure!(
                snapshot.host == host
                    && Uuid::parse_str(&snapshot.data.controller_id).ok() == Some(controller),
                "unexpected companion identity"
            );
        }
        self.publish(|display| {
            display.link = Link::Online;
            if snapshot.generation().is_some() {
                display.last_ready = Some(Instant::now());
            } else if display.snapshot.as_ref().map(|previous| previous.host) != Some(snapshot.host)
            {
                display.last_ready = None;
            }
            display.snapshot = Some(snapshot);
        });
        Ok(())
    }

    async fn execute(
        &mut self,
        client: &mut PresentationClient,
        command: Command,
    ) -> Result<Completion> {
        let result = execute_presentation_command(client, command.id, command.body).await;
        if let Err(error) = &result {
            self.publish(|display| {
                display.link = failed_link(error);
                display.completion = Some(Completion {
                    id: command.id,
                    message:
                        "Action result unavailable. Check the refreshed slots before trying again."
                            .to_owned(),
                    failed: true,
                    paired: None,
                });
            });
        }
        result
    }

    fn publish(&self, update: impl FnOnce(&mut Display)) {
        self.display.send_modify(update);
        (self.notify)();
    }
}

pub async fn execute_presentation_command(
    client: &mut PresentationClient,
    id: Uuid,
    body: Body,
) -> Result<Completion> {
    let expected = Expected::for_request(&body)?;
    let reply = timeout(QUERY_TIMEOUT, client.request(body))
        .await
        .context("presentation command timed out")?;
    let result = match reply {
        Ok(reply) => {
            let paired = match &reply {
                Body::ClientBindingRegistered(binding) => Some(PresentedBinding {
                    client_id: binding.client_id.clone(),
                    revision: binding.binding_revision,
                    wezterm: None,
                }),
                _ => None,
            };
            expected
                .summarize(reply)
                .map(|message| (message.to_owned(), paired))
        }
        Err(error) if error.is::<ProtocolFault>() && failed_link(&error) != Link::Incompatible => {
            let fault = error.downcast::<ProtocolFault>()?;
            return Ok(Completion {
                id,
                message: expected.fault_message(&fault),
                failed: true,
                paired: None,
            });
        }
        Err(error) => Err(error),
    };
    let (message, paired) = result?;
    Ok(Completion {
        id,
        message,
        failed: false,
        paired,
    })
}

async fn wait_presentation_change(
    mut client: PresentationClient,
    after_revision: u64,
    wait_timeout: Duration,
) -> (PresentationClient, Result<u64>) {
    let result = match timeout(
        wait_timeout,
        client.request(Body::WaitPresentationChange(WaitPresentationChange {
            after_revision,
        })),
    )
    .await
    {
        Ok(Ok(Body::PresentationChanged(changed))) => Ok(changed.revision),
        Ok(Ok(_)) => Err(anyhow::anyhow!("unexpected presentation watch response")),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(anyhow::anyhow!("presentation watch timed out")),
    };
    (client, result)
}

pub fn failed_link(error: &anyhow::Error) -> Link {
    match error
        .downcast_ref::<ProtocolFault>()
        .map(|fault| fault.code.as_str())
    {
        Some("ProtocolMismatch" | "UnsupportedCapability") => Link::Incompatible,
        _ => Link::Unavailable,
    }
}

enum Expected {
    Focus {
        client: String,
        run: String,
    },
    Acknowledge {
        run: String,
        attention: String,
    },
    Edit,
    #[cfg(windows)]
    Pair,
}

impl Expected {
    fn fault_message(&self, fault: &ProtocolFault) -> String {
        #[cfg(windows)]
        if matches!(self, Self::Pair) && fault.code == "Unauthorized" {
            return "The pairing code is unavailable. Open a new code in the intended TUI."
                .to_owned();
        }
        fault_message(fault)
    }

    fn for_request(body: &Body) -> Result<Self> {
        Ok(match body {
            Body::FocusSlot(focus) => Self::Focus {
                client: focus
                    .binding
                    .as_ref()
                    .context("missing selected binding")?
                    .client_id
                    .clone(),
                run: focus
                    .slot
                    .as_ref()
                    .and_then(|slot| slot.run.as_ref())
                    .context("missing selected run")?
                    .agent_run_id
                    .clone(),
            },
            Body::AckPresentedAttention(ack) => Self::Acknowledge {
                run: ack
                    .run
                    .as_ref()
                    .context("missing acknowledged run")?
                    .agent_run_id
                    .clone(),
                attention: ack.attention_id.clone(),
            },
            Body::EditSlotLayout(_) => Self::Edit,
            #[cfg(windows)]
            Body::PairTerminal(_) => Self::Pair,
            _ => bail!("unsupported desktop action"),
        })
    }

    fn summarize(self, reply: Body) -> Result<&'static str> {
        Ok(match (self, reply) {
            (Self::Focus { client, run }, Body::SlotFocused(result)) => {
                let remote = result.remote.context("missing remote selection")?;
                ensure!(
                    remote.client_id == client && remote.agent_run_id == run,
                    "focus result target mismatch"
                );
                ensure!(
                    remote.view_revision != 0
                        && remote.selection.is_some()
                        && Uuid::parse_str(&remote.terminal_id).is_ok_and(|id| !id.is_nil()),
                    "focus result missing a valid selection"
                );
                match LocalActivation::try_from(result.local_activation) {
                    Ok(LocalActivation::Activated) => {
                        "Selected run and brought the registered window forward."
                    }
                    Ok(LocalActivation::PaneSelectedForegroundUnknown) => {
                        "Selected run and pane. Bring the registered window forward."
                    }
                    Ok(LocalActivation::ManualRequired) => {
                        "Selected run. Switch to the registered terminal."
                    }
                    Ok(LocalActivation::Unavailable) => {
                        "Selected run. Local terminal activation was unavailable."
                    }
                    Ok(LocalActivation::NotAttempted) => {
                        "Selected run. Local activation was not attempted."
                    }
                    _ => {
                        return Err(ProtocolFault::new(
                            "UnsupportedCapability",
                            "unknown local activation result",
                        )
                        .into());
                    }
                }
            }
            (Self::Acknowledge { run, attention }, Body::AttentionAcknowledged(result))
                if result.agent_run_id == run && result.attention_id == attention =>
            {
                "Alert acknowledged. Handle any pending request in the terminal."
            }
            (Self::Edit, Body::SlotLayoutEdited(_)) => "Slot layout saved.",
            #[cfg(windows)]
            (Self::Pair, Body::ClientBindingRegistered(binding)) => {
                ensure!(
                    binding.binding_revision != 0
                        && binding.commit_sequence != 0
                        && Uuid::parse_str(&binding.client_id).is_ok_and(|id| !id.is_nil()),
                    "invalid terminal registration result"
                );
                "Terminal paired. Choose it under Target terminal."
            }
            _ => bail!("unexpected desktop action result"),
        })
    }
}

fn fault_message(fault: &ProtocolFault) -> String {
    match fault.code.as_str() {
        "StaleBinding" | "TargetGone" => {
            "The selected slot or registration changed. Review the refreshed slots.".to_owned()
        }
        "LocalTerminalUnavailable" => {
            "The local registration could not be verified. Pair the intended terminal again."
                .to_owned()
        }
        "NoAttachedClient" | "AmbiguousClient" => "Choose an attached, paired terminal.".to_owned(),
        "ConnectionRequired" | "Offline" | "EpochMismatch" => {
            "Wait for the companion to synchronize.".to_owned()
        }
        "WriterRequired" | "WorkspaceBusy" => {
            "The chosen terminal must already hold the workspace writer lease.".to_owned()
        }
        "InputBusy" => "Wait for the active paste to finish before switching.".to_owned(),
        "OutcomeUnknown" => {
            "Action result unavailable. Check the refreshed slots before trying again.".to_owned()
        }
        _ => format!("Companion rejected the action ({})", fault.code),
    }
}

#[cfg(test)]
mod tests {
    use corvid_protocol::wire::{FocusApplied, SlotFocused, ViewSelection};

    use crate::model::tests::ready_snapshot;

    use super::*;

    #[test]
    fn rejects_queued_actions_after_page_change_or_reconnect() {
        let mut snapshot = ready_snapshot();
        let command = Command {
            id: Uuid::new_v4(),
            link: snapshot.link,
            page: snapshot.page,
            generation: snapshot.generation().unwrap(),
            body: snapshot
                .focus(&snapshot.data.slots[0], &snapshot.data.bindings[0])
                .unwrap(),
        };
        let mut display = Display {
            link: Link::Online,
            ..Default::default()
        };
        snapshot.page = 1;
        display.snapshot = Some(Arc::new(snapshot));
        assert!(!display.accepts(&command));

        let current = Arc::get_mut(display.snapshot.as_mut().unwrap()).unwrap();
        current.page = 0;
        assert!(display.accepts(&command));

        let current = Arc::get_mut(display.snapshot.as_mut().unwrap()).unwrap();
        current.link = Uuid::new_v4();
        assert!(!display.accepts(&command));
    }

    #[test]
    fn rejects_an_unknown_or_incomplete_focus_result() {
        let snapshot = ready_snapshot();
        let slot = &snapshot.data.slots[0];
        let binding = &snapshot.data.bindings[0];
        let request = snapshot.focus(slot, binding).unwrap();
        let summarize = |result| {
            Expected::for_request(&request)
                .unwrap()
                .summarize(Body::SlotFocused(result))
        };
        let valid = SlotFocused {
            remote: Some(FocusApplied {
                client_id: binding.client_id.clone(),
                agent_run_id: slot
                    .run
                    .as_ref()
                    .unwrap()
                    .key
                    .as_ref()
                    .unwrap()
                    .agent_run_id
                    .clone(),
                terminal_id: Uuid::new_v4().to_string(),
                selection: Some(ViewSelection {
                    workspace_id: Uuid::new_v4().to_string(),
                    tab_id: Uuid::new_v4().to_string(),
                    pane_id: Uuid::new_v4().to_string(),
                }),
                view_revision: 1,
                commit_sequence: 2,
            }),
            local_activation: LocalActivation::ManualRequired as i32,
            wezterm: None,
        };
        assert!(summarize(valid.clone()).is_ok());

        let mut incomplete = valid.clone();
        incomplete.remote.as_mut().unwrap().view_revision = 0;
        assert!(summarize(incomplete).is_err());

        let mut future = valid;
        future.local_activation = i32::MAX;
        let error = summarize(future).unwrap_err();
        assert!(failed_link(&error) == Link::Incompatible);
    }
}
