use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use crate::runtime::executor::time::timeout;
use corvid_async::watch;
use corvid_protocol::wire::AttentionAcknowledged;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::{COMMAND_TIMEOUT, ProtocolFault, Session};
use uuid::Uuid;

use super::{Registry, Reply, Workspaces};

const RPC_HISTORY: usize = 4096;
const RPC_LIFETIME: Duration = Duration::from_secs(600);

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum ControllerCommand {
    Acknowledge { terminal: Uuid, attention: Uuid },
}

impl ControllerCommand {
    pub(crate) fn parse(session: &Session, body: &Body) -> Reply<Self> {
        let (controller, command) = match body {
            Body::AcknowledgeAttention(ack) => (
                &ack.controller_id,
                Self::Acknowledge {
                    terminal: parse_uuid(&ack.terminal_id)?,
                    attention: parse_uuid(&ack.attention_id)?,
                },
            ),
            _ => return Err(invalid("unknown controller command")),
        };
        if session.controller_id.as_deref() != Some(controller) {
            return Err(ProtocolFault::new(
                "Unauthorized",
                "controller does not match Hello",
            ));
        }
        Ok(command)
    }
}

#[derive(Default)]
pub(super) struct Controllers {
    journal: Journal,
}

#[derive(Default)]
struct Journal {
    entries: BTreeMap<RpcKey, Entry>,
    order: VecDeque<RpcKey>,
}

type RpcKey = (String, String);
type Outcome = Reply<Body>;
pub(super) type Sender = watch::Sender<Option<Outcome>>;
type Receipt = watch::Receiver<Option<Outcome>>;

struct Entry {
    created: Instant,
    command: ControllerCommand,
    receipt: Receipt,
}

impl Journal {
    fn begin(
        &mut self,
        controller: &str,
        request: &str,
        command: &ControllerCommand,
        now: Instant,
    ) -> Reply<(Receipt, Option<Sender>)> {
        while let Some(oldest) = self.order.front() {
            if now.duration_since(self.entries[oldest].created) < RPC_LIFETIME {
                break;
            }
            self.entries.remove(oldest);
            self.order.pop_front();
        }
        let key = (controller.to_owned(), request.to_owned());
        if let Some(entry) = self.entries.get(&key) {
            if entry.command != *command {
                return Err(invalid("request ID was reused for another command"));
            }
            return Ok((entry.receipt.clone(), None));
        }
        if self.entries.len() == RPC_HISTORY {
            return Err(ProtocolFault::new(
                "LimitExceeded",
                "controller request history is full",
            ));
        }
        let (sender, receipt) = watch::channel(None);
        self.order.push_back(key.clone());
        self.entries.insert(
            key,
            Entry {
                created: now,
                command: command.clone(),
                receipt: receipt.clone(),
            },
        );
        Ok((receipt, Some(sender)))
    }
}

impl Workspaces {
    pub(crate) async fn controller_command(
        &self,
        controller: &str,
        request: &str,
        command: ControllerCommand,
    ) -> Outcome {
        let controller = controller.to_owned();
        let request = request.to_owned();
        let receipt = self
            .registry
            .request(move |registry| {
                let now = Instant::now();
                let (receipt, sender) =
                    registry
                        .controllers
                        .journal
                        .begin(&controller, &request, &command, now)?;
                if let Some(sender) = sender {
                    let outcome = registry.execute_controller(&controller, command);
                    sender.send_replace(Some(outcome));
                }
                Ok(receipt)
            })
            .await?;
        timeout(COMMAND_TIMEOUT, wait_receipt(receipt))
            .await
            .map_err(|_| {
                ProtocolFault::new("Timeout", "controller command result is unavailable")
            })?
    }
}

async fn wait_receipt(mut receipt: Receipt) -> Outcome {
    loop {
        if let Some(outcome) = receipt.borrow_and_update().clone() {
            return outcome;
        }
        receipt.changed().await.map_err(|_| no_client())?;
    }
}

impl Registry {
    fn execute_controller(&mut self, _controller: &str, command: ControllerCommand) -> Outcome {
        self.require_publication()?;
        match command {
            ControllerCommand::Acknowledge {
                terminal,
                attention,
            } => {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                let acknowledged = self.attention.acknowledge(terminal, attention);
                #[cfg(windows)]
                let acknowledged = None;
                let acknowledged = acknowledged.ok_or_else(super::target_gone)?;
                self.publish(Vec::new());
                Ok(Body::AttentionAcknowledged(AttentionAcknowledged {
                    terminal_id: terminal.to_string(),
                    attention_id: attention.to_string(),
                    acknowledged_unix_ms: acknowledged,
                    commit_sequence: self.publication.sequence()?,
                }))
            }
        }
    }

    pub(super) fn require_publication(&self) -> Reply<()> {
        if self.publication.sequence()? == u64::MAX {
            Err(ProtocolFault::new(
                "LimitExceeded",
                "publication sequence exhausted",
            ))
        } else {
            Ok(())
        }
    }
}

fn parse_uuid(value: &str) -> Reply<Uuid> {
    Uuid::parse_str(value)
        .ok()
        .filter(|id| !id.is_nil())
        .ok_or_else(|| invalid("invalid controller command ID"))
}

fn invalid(message: &str) -> ProtocolFault {
    ProtocolFault::new("InvalidMessage", message)
}

pub(super) fn no_client() -> ProtocolFault {
    ProtocolFault::new(
        "NoAttachedClient",
        "requested terminal client is unavailable",
    )
}
