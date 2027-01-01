use std::path::PathBuf;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use corvid_ai_agents::AI_AGENTS_SERVICE_ID;
use corvid_ai_agents::intelligence::{
    AcknowledgeAttentionRequest, AgentKey, AgentSnapshot, AttentionKey, PinAgentRequest,
    TOPIC_AGENTS_UPDATED,
};
use corvid_plugin_sdk::{HubClient, HubServiceEvent, HubServiceSubscription, TerminalTarget};

const INITIAL_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(5);
const CLIENT_NAME: &str = "corvid-stream-deck";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HubCommand {
    FocusTerminal(TerminalTarget),
    PinAgent(AgentKey),
    UnpinAgent(AgentKey),
    AcknowledgeAttention(AttentionKey),
}

#[derive(Clone, Debug)]
pub struct HubCommandEnvelope {
    pub context: String,
    pub command: HubCommand,
}

#[derive(Clone, Debug)]
pub enum HubUpdate {
    Snapshot(AgentSnapshot),
    Disconnected,
    CommandResult {
        context: String,
        ok: bool,
        error: Option<String>,
    },
}

enum WorkerMsg {
    Command(HubCommandEnvelope),
    ServiceEvent(HubServiceEvent),
    SubscriptionClosed,
    Shutdown,
}

/// Handle to the background `corvid-hub` IPC worker thread.
pub struct HubClientHandle {
    worker_tx: mpsc::Sender<WorkerMsg>,
    updates_rx: async_channel::Receiver<HubUpdate>,
    thread: Option<JoinHandle<()>>,
}

impl HubClientHandle {
    pub fn spawn(runtime_dir: Option<PathBuf>) -> Self {
        let (worker_tx, worker_rx) = mpsc::channel::<WorkerMsg>();
        let (updates_tx, updates_rx) = async_channel::bounded::<HubUpdate>(64);
        let sub_tx = worker_tx.clone();
        let thread = std::thread::Builder::new()
            .name("corvid-sd-hub".to_owned())
            .spawn(move || run_hub_worker(runtime_dir, worker_rx, sub_tx, updates_tx))
            .expect("spawn corvid-sd-hub worker");
        Self {
            worker_tx,
            updates_rx,
            thread: Some(thread),
        }
    }

    pub fn send_command(&self, context: String, command: HubCommand) {
        let _ = self
            .worker_tx
            .send(WorkerMsg::Command(HubCommandEnvelope { context, command }));
    }

    pub fn try_recv_update(&self) -> Option<HubUpdate> {
        self.updates_rx.try_recv().ok()
    }

    pub fn shutdown(mut self) {
        let _ = self.worker_tx.send(WorkerMsg::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for HubClientHandle {
    fn drop(&mut self) {
        let _ = self.worker_tx.send(WorkerMsg::Shutdown);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn connect_hub(runtime_dir: Option<&PathBuf>) -> Result<HubClient, String> {
    let result = match runtime_dir {
        Some(dir) => HubClient::connect(dir, CLIENT_NAME),
        None => HubClient::connect_default(CLIENT_NAME),
    };
    result.map_err(|err| err.to_string())
}

fn fetch_snapshot(client: &HubClient) -> Result<AgentSnapshot, String> {
    client
        .call_service_json(AI_AGENTS_SERVICE_ID, "get_snapshot", &serde_json::json!({}))
        .map_err(|err| err.to_string())
}

fn spawn_subscription_forwarder(
    mut subscription: HubServiceSubscription,
    worker_tx: mpsc::Sender<WorkerMsg>,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("corvid-sd-hub-events".to_owned())
        .spawn(move || {
            loop {
                match subscription.next_event() {
                    Ok(Some(event)) => {
                        if worker_tx.send(WorkerMsg::ServiceEvent(event)).is_err() {
                            break;
                        }
                    }
                    Ok(None) | Err(_) => {
                        let _ = worker_tx.send(WorkerMsg::SubscriptionClosed);
                        break;
                    }
                }
            }
        })
        .expect("spawn corvid-sd-hub-events forwarder")
}

fn execute_command(client: &HubClient, envelope: HubCommandEnvelope) -> HubUpdate {
    let result: Result<(), String> = match envelope.command {
        HubCommand::FocusTerminal(target) => {
            client.focus_terminal(target).map_err(|err| err.to_string())
        }
        HubCommand::PinAgent(key) => client
            .call_service_json::<_, serde_json::Value>(
                AI_AGENTS_SERVICE_ID,
                "pin_agent",
                &PinAgentRequest { key },
            )
            .map(|_| ())
            .map_err(|err| err.to_string()),
        HubCommand::UnpinAgent(key) => client
            .call_service_json::<_, serde_json::Value>(
                AI_AGENTS_SERVICE_ID,
                "unpin_agent",
                &PinAgentRequest { key },
            )
            .map(|_| ())
            .map_err(|err| err.to_string()),
        HubCommand::AcknowledgeAttention(key) => client
            .call_service_json::<_, serde_json::Value>(
                AI_AGENTS_SERVICE_ID,
                "acknowledge_attention",
                &AcknowledgeAttentionRequest { key },
            )
            .map(|_| ())
            .map_err(|err| err.to_string()),
    };
    match result {
        Ok(()) => HubUpdate::CommandResult {
            context: envelope.context,
            ok: true,
            error: None,
        },
        Err(err) => HubUpdate::CommandResult {
            context: envelope.context,
            ok: false,
            error: Some(err),
        },
    }
}

fn run_hub_worker(
    runtime_dir: Option<PathBuf>,
    worker_rx: mpsc::Receiver<WorkerMsg>,
    worker_tx: mpsc::Sender<WorkerMsg>,
    updates_tx: async_channel::Sender<HubUpdate>,
) {
    let mut backoff = INITIAL_BACKOFF;
    loop {
        let client = match connect_hub(runtime_dir.as_ref()) {
            Ok(client) => client,
            Err(_) => {
                if !wait_during_backoff(&worker_rx, &updates_tx, backoff) {
                    return;
                }
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
        };

        let snapshot = match fetch_snapshot(&client) {
            Ok(snapshot) => snapshot,
            Err(_) => {
                let _ = updates_tx.send_blocking(HubUpdate::Disconnected);
                if !wait_during_backoff(&worker_rx, &updates_tx, backoff) {
                    return;
                }
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
        };

        let subscription =
            match client.subscribe_service(AI_AGENTS_SERVICE_ID, &[TOPIC_AGENTS_UPDATED]) {
                Ok(sub) => sub,
                Err(_) => {
                    let _ = updates_tx.send_blocking(HubUpdate::Disconnected);
                    if !wait_during_backoff(&worker_rx, &updates_tx, backoff) {
                        return;
                    }
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
            };

        backoff = INITIAL_BACKOFF;
        if updates_tx
            .send_blocking(HubUpdate::Snapshot(snapshot))
            .is_err()
        {
            return;
        }

        let _forwarder = spawn_subscription_forwarder(subscription, worker_tx.clone());
        let stay_running = serve_connected(&client, &worker_rx, &updates_tx);
        if !stay_running {
            return;
        }
        let _ = updates_tx.send_blocking(HubUpdate::Disconnected);
    }
}

fn serve_connected(
    client: &HubClient,
    worker_rx: &mpsc::Receiver<WorkerMsg>,
    updates_tx: &async_channel::Sender<HubUpdate>,
) -> bool {
    loop {
        let Ok(msg) = worker_rx.recv() else {
            return false;
        };
        match msg {
            WorkerMsg::Shutdown => return false,
            WorkerMsg::Command(envelope) => {
                let outcome = execute_command(client, envelope);
                let _ = updates_tx.send_blocking(outcome);
            }
            WorkerMsg::ServiceEvent(HubServiceEvent::Events(events)) => {
                for event in events {
                    if event.service_id == AI_AGENTS_SERVICE_ID
                        && event.topic == TOPIC_AGENTS_UPDATED
                        && let Ok(snapshot) =
                            serde_json::from_slice::<AgentSnapshot>(&event.payload_json)
                        && updates_tx
                            .send_blocking(HubUpdate::Snapshot(snapshot))
                            .is_err()
                    {
                        return false;
                    }
                }
            }
            WorkerMsg::ServiceEvent(HubServiceEvent::ProviderChanged {
                service_id,
                available,
                ..
            }) if service_id == AI_AGENTS_SERVICE_ID => {
                if !available {
                    let _ = updates_tx.send_blocking(HubUpdate::Disconnected);
                } else if let Ok(snapshot) = fetch_snapshot(client) {
                    let _ = updates_tx.send_blocking(HubUpdate::Snapshot(snapshot));
                }
            }
            WorkerMsg::ServiceEvent(HubServiceEvent::ProviderChanged { .. }) => {}
            WorkerMsg::SubscriptionClosed => return true,
        }
    }
}

fn wait_during_backoff(
    worker_rx: &mpsc::Receiver<WorkerMsg>,
    updates_tx: &async_channel::Sender<HubUpdate>,
    duration: Duration,
) -> bool {
    let deadline = std::time::Instant::now() + duration;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return true;
        }
        match worker_rx.recv_timeout(remaining) {
            Ok(WorkerMsg::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => return false,
            Ok(WorkerMsg::Command(envelope)) => {
                let _ = updates_tx.send_blocking(HubUpdate::CommandResult {
                    context: envelope.context,
                    ok: false,
                    error: Some("Corvid Desktop is not connected".to_owned()),
                });
            }
            Ok(WorkerMsg::ServiceEvent(_)) | Ok(WorkerMsg::SubscriptionClosed) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => return true,
        }
    }
}
