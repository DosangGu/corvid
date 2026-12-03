use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use compio::io::util::Splittable;
use compio::net::UnixStream;
use compio::runtime::spawn;
use compio::time::timeout;
use corvid_protocol::unix::{RuntimeDir, SocketRole};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    HubActionResult, HubAgentList, HubAttentionList, HubEventBatch, HubHostList, HubTopic, Pong,
};
use corvid_protocol::{
    COMMAND_TIMEOUT, CompioFrameReader, CompioFrameWriter, FrameRole, HUB_ACTIONS_CAPABILITY,
    HUB_EVENTS_CAPABILITY, PeerRole, ProtocolFault, Session, accept_hello,
};
use uuid::Uuid;

use crate::extract::HostSnapshot;
use crate::state::{HostConnectionState, HubAgentKey, HubAttentionKey, HubEvent, HubState};
use crate::wire;

const MAX_PEERS: usize = 32;
const SUBSCRIBER_QUEUE_LIMIT: usize = 64;

pub trait HubActionHandler: Send + Sync {
    fn focus_agent(&self, key: HubAgentKey) -> std::result::Result<(), (String, String)>;
    fn acknowledge_attention(
        &self,
        key: HubAttentionKey,
    ) -> std::result::Result<(), (String, String)>;
}

pub struct UnavailableActions;

impl HubActionHandler for UnavailableActions {
    fn focus_agent(&self, _key: HubAgentKey) -> std::result::Result<(), (String, String)> {
        Err((
            "Unavailable".to_owned(),
            "no action handler configured".to_owned(),
        ))
    }

    fn acknowledge_attention(
        &self,
        _key: HubAttentionKey,
    ) -> std::result::Result<(), (String, String)> {
        Err((
            "Unavailable".to_owned(),
            "no action handler configured".to_owned(),
        ))
    }
}

struct Subscriber {
    topics: BTreeSet<i32>,
    tx: async_channel::Sender<Vec<HubEvent>>,
}

struct HubInner {
    state: HubState,
    next_sub_id: u64,
    subscribers: HashMap<u64, Subscriber>,
}

#[derive(Clone)]
pub struct HubHandle {
    inner: Arc<Mutex<HubInner>>,
}

impl HubHandle {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(HubInner {
                state: HubState::default(),
                next_sub_id: 1,
                subscribers: HashMap::new(),
            })),
        }
    }

    pub fn upsert_host_snapshot(&self, host_id: Uuid, label: String, snapshot: HostSnapshot) {
        let mut inner = self.inner.lock().unwrap();
        let events = inner.state.upsert_host_snapshot(host_id, label, snapshot);
        if !events.is_empty() {
            broadcast(&mut inner.subscribers, &events);
        }
    }

    pub fn set_host_connection(&self, host_id: Uuid, label: String, state: HostConnectionState) {
        let mut inner = self.inner.lock().unwrap();
        let events = inner.state.set_host_connection(host_id, label, state);
        if !events.is_empty() {
            broadcast(&mut inner.subscribers, &events);
        }
    }

    pub fn remove_host(&self, host_id: Uuid) {
        let mut inner = self.inner.lock().unwrap();
        let events = inner.state.remove_host(host_id);
        if !events.is_empty() {
            broadcast(&mut inner.subscribers, &events);
        }
    }

    fn subscribe(
        &self,
        topics: &[i32],
        replay_initial: bool,
    ) -> (u64, async_channel::Receiver<Vec<HubEvent>>, Vec<HubEvent>) {
        let topic_set: BTreeSet<i32> = if topics.is_empty() {
            [
                HubTopic::Hosts as i32,
                HubTopic::Agents as i32,
                HubTopic::Attention as i32,
            ]
            .into_iter()
            .collect()
        } else {
            topics.iter().copied().collect()
        };
        let (tx, rx) = async_channel::bounded(SUBSCRIBER_QUEUE_LIMIT);
        let mut inner = self.inner.lock().unwrap();
        let id = inner.next_sub_id;
        inner.next_sub_id = inner.next_sub_id.wrapping_add(1).max(1);
        let initial = if replay_initial {
            let mut batch = Vec::new();
            if topic_set.contains(&(HubTopic::Hosts as i32)) {
                batch.extend(
                    inner
                        .state
                        .hosts()
                        .into_iter()
                        .map(HubEvent::HostStateChanged),
                );
            }
            if topic_set.contains(&(HubTopic::Agents as i32)) {
                batch.extend(
                    inner
                        .state
                        .agents(None)
                        .into_iter()
                        .map(HubEvent::AgentUpserted),
                );
            }
            if topic_set.contains(&(HubTopic::Attention as i32)) {
                batch.extend(
                    inner
                        .state
                        .attention(None)
                        .into_iter()
                        .map(HubEvent::AttentionAdded),
                );
            }
            batch
        } else {
            Vec::new()
        };
        inner.subscribers.insert(
            id,
            Subscriber {
                topics: topic_set,
                tx,
            },
        );
        (id, rx, initial)
    }

    fn unsubscribe(&self, id: u64) {
        self.inner.lock().unwrap().subscribers.remove(&id);
    }
}

impl Default for HubHandle {
    fn default() -> Self {
        Self::new()
    }
}

fn broadcast(subscribers: &mut HashMap<u64, Subscriber>, events: &[HubEvent]) {
    subscribers.retain(|_, sub| {
        let filtered: Vec<HubEvent> = events
            .iter()
            .filter(|event| sub.topics.contains(&event_topic(event)))
            .cloned()
            .collect();
        if filtered.is_empty() {
            return !sub.tx.is_closed();
        }
        sub.tx.try_send(filtered).is_ok()
    });
}

fn event_topic(event: &HubEvent) -> i32 {
    match event {
        HubEvent::HostStateChanged(_) => HubTopic::Hosts as i32,
        HubEvent::AgentUpserted(_) | HubEvent::AgentRemoved(_) => HubTopic::Agents as i32,
        HubEvent::AttentionAdded(_) | HubEvent::AttentionRemoved(_) => HubTopic::Attention as i32,
    }
}

pub struct HubServer {
    runtime: RuntimeDir,
    hub_id: Uuid,
    epoch: Uuid,
    actions: Arc<dyn HubActionHandler>,
    handle: HubHandle,
}

impl HubServer {
    pub fn new(
        runtime_dir: &Path,
        hub_id: Uuid,
        epoch: Uuid,
        actions: Arc<dyn HubActionHandler>,
    ) -> Result<(Self, HubHandle)> {
        let runtime = RuntimeDir::create(runtime_dir)?;
        let handle = HubHandle::new();
        let server = Self {
            runtime,
            hub_id,
            epoch,
            actions,
            handle: handle.clone(),
        };
        Ok((server, handle))
    }

    pub async fn run(
        self,
        stop: async_channel::Receiver<()>,
        ready: Option<async_channel::Sender<()>>,
    ) -> Result<()> {
        let instance = self.runtime.lock_instance()?;
        let listener = instance.bind_compio(SocketRole::Hub).await?;
        if let Some(tx) = ready {
            let _ = tx.try_send(());
        }
        let active_peers = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        loop {
            let stream = corvid_async::select! {
                _ = stop.recv() => break,
                accepted = listener.accept() => accepted?,
            };
            let Some(stream) = stream else {
                break;
            };
            if active_peers.load(std::sync::atomic::Ordering::Relaxed) >= MAX_PEERS {
                continue;
            }
            let peers = Arc::clone(&active_peers);
            peers.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let handle = self.handle.clone();
            let actions = Arc::clone(&self.actions);
            let hub_id = self.hub_id.to_string();
            let epoch = self.epoch.to_string();
            spawn(async move {
                let _ = serve_peer(stream, &hub_id, &epoch, handle, actions).await;
                peers.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            })
            .detach();
        }
        Ok(())
    }
}

async fn serve_peer(
    stream: UnixStream,
    hub_id: &str,
    epoch: &str,
    handle: HubHandle,
    actions: Arc<dyn HubActionHandler>,
) -> Result<()> {
    let (read, write) = stream.split();
    let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly).await?;
    let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly).await?;
    let request = timeout(COMMAND_TIMEOUT, reader.next_envelope())
        .await
        .context("Hub Hello timed out")??
        .context("missing Hub Hello")?;
    let (session, reply) = match accept_hello(
        &request,
        PeerRole::Hub,
        hub_id,
        epoch,
        &[HUB_EVENTS_CAPABILITY, HUB_ACTIONS_CAPABILITY],
    ) {
        Ok(accepted) => accepted,
        Err(fault) => {
            let reply = corvid_protocol::wire::Envelope {
                protocol_major: corvid_protocol::PROTOCOL_MAJOR,
                protocol_minor: corvid_protocol::PROTOCOL_MINOR,
                request_id: request.request_id,
                body: Some(Body::Error(fault.into_wire())),
                ..Default::default()
            };
            let _ = writer.envelope(&reply).await;
            return Ok(());
        }
    };
    writer.envelope(&reply).await?;

    while let Some(request) = reader.next_envelope().await? {
        let request_id = request.request_id.clone();
        let body = match session.validate_request(&request) {
            Ok(body) => body,
            Err(fault) => {
                send_reply(
                    &session,
                    &mut writer,
                    request_id,
                    Body::Error(fault.into_wire()),
                )
                .await?;
                continue;
            }
        };
        match body {
            Body::Ping(_) => {
                send_reply(&session, &mut writer, request_id, Body::Pong(Pong {})).await?;
            }
            Body::ListHubHosts(_) => {
                let hosts = handle
                    .inner
                    .lock()
                    .unwrap()
                    .state
                    .hosts()
                    .iter()
                    .map(wire::host_to_wire)
                    .collect();
                send_reply(
                    &session,
                    &mut writer,
                    request_id,
                    Body::HubHostList(HubHostList { hosts }),
                )
                .await?;
            }
            Body::ListHubAgents(query) => {
                let filter = match query.host_id.as_deref() {
                    Some(raw) => match Uuid::parse_str(raw) {
                        Ok(id) => Some(id),
                        Err(_) => {
                            let fault = ProtocolFault::new("InvalidArgument", "invalid host_id");
                            send_reply(
                                &session,
                                &mut writer,
                                request_id,
                                Body::Error(fault.into_wire()),
                            )
                            .await?;
                            continue;
                        }
                    },
                    None => None,
                };
                let agents = handle
                    .inner
                    .lock()
                    .unwrap()
                    .state
                    .agents(filter)
                    .iter()
                    .map(wire::agent_to_wire)
                    .collect();
                send_reply(
                    &session,
                    &mut writer,
                    request_id,
                    Body::HubAgentList(HubAgentList { agents }),
                )
                .await?;
            }
            Body::ListHubAttention(query) => {
                let filter = match query.host_id.as_deref() {
                    Some(raw) => match Uuid::parse_str(raw) {
                        Ok(id) => Some(id),
                        Err(_) => {
                            let fault = ProtocolFault::new("InvalidArgument", "invalid host_id");
                            send_reply(
                                &session,
                                &mut writer,
                                request_id,
                                Body::Error(fault.into_wire()),
                            )
                            .await?;
                            continue;
                        }
                    },
                    None => None,
                };
                let attention = handle
                    .inner
                    .lock()
                    .unwrap()
                    .state
                    .attention(filter)
                    .iter()
                    .map(wire::attention_to_wire)
                    .collect();
                send_reply(
                    &session,
                    &mut writer,
                    request_id,
                    Body::HubAttentionList(HubAttentionList { attention }),
                )
                .await?;
            }
            Body::HubFocusAgent(req) => {
                let result = match req
                    .key
                    .as_ref()
                    .and_then(|k| wire::agent_key_from_wire(k).ok())
                {
                    Some(key) => match actions.focus_agent(key) {
                        Ok(()) => HubActionResult {
                            ok: true,
                            error_code: None,
                            error_message: None,
                        },
                        Err((code, msg)) => HubActionResult {
                            ok: false,
                            error_code: Some(code),
                            error_message: Some(msg),
                        },
                    },
                    None => HubActionResult {
                        ok: false,
                        error_code: Some("InvalidArgument".to_owned()),
                        error_message: Some("invalid HubAgentKey".to_owned()),
                    },
                };
                send_reply(
                    &session,
                    &mut writer,
                    request_id,
                    Body::HubActionResult(result),
                )
                .await?;
            }
            Body::HubAcknowledgeAttention(req) => {
                let result = match req
                    .key
                    .as_ref()
                    .and_then(|k| wire::attention_key_from_wire(k).ok())
                {
                    Some(key) => match actions.acknowledge_attention(key) {
                        Ok(()) => HubActionResult {
                            ok: true,
                            error_code: None,
                            error_message: None,
                        },
                        Err((code, msg)) => HubActionResult {
                            ok: false,
                            error_code: Some(code),
                            error_message: Some(msg),
                        },
                    },
                    None => HubActionResult {
                        ok: false,
                        error_code: Some("InvalidArgument".to_owned()),
                        error_message: Some("invalid HubAttentionKey".to_owned()),
                    },
                };
                send_reply(
                    &session,
                    &mut writer,
                    request_id,
                    Body::HubActionResult(result),
                )
                .await?;
            }
            Body::SubscribeHubEvents(sub) => {
                let (sub_id, rx, initial) = handle.subscribe(&sub.topics, sub.replay_initial);
                let initial_batch = HubEventBatch {
                    events: initial.iter().map(wire::event_to_wire).collect(),
                };
                if send_reply(
                    &session,
                    &mut writer,
                    request_id,
                    Body::HubEventBatch(initial_batch),
                )
                .await
                .is_err()
                {
                    handle.unsubscribe(sub_id);
                    return Ok(());
                }
                while let Ok(batch) = rx.recv().await {
                    let wire_batch = HubEventBatch {
                        events: batch.iter().map(wire::event_to_wire).collect(),
                    };
                    if send_reply(&session, &mut writer, None, Body::HubEventBatch(wire_batch))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                handle.unsubscribe(sub_id);
                return Ok(());
            }
            _ => {
                let fault = ProtocolFault::new("UnsupportedCapability", "unsupported Hub command");
                send_reply(
                    &session,
                    &mut writer,
                    request_id,
                    Body::Error(fault.into_wire()),
                )
                .await?;
            }
        }
    }
    Ok(())
}

async fn send_reply<W: compio::io::AsyncWrite>(
    session: &Session,
    writer: &mut CompioFrameWriter<W>,
    request_id: Option<String>,
    body: Body,
) -> Result<()> {
    let envelope = session.envelope(request_id, body);
    timeout(COMMAND_TIMEOUT, writer.envelope(&envelope))
        .await
        .context("Hub reply timed out")??;
    Ok(())
}
