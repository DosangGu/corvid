use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use compio::runtime::CancelToken;
#[cfg(windows)]
use compio::runtime::FutureExt as _;
use compio::time::timeout;
use corvid_protocol::local::{AcceptOptions, accept_session, ensure_runtime_dir};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    HubActionResult, HubAttentionList, HubEventBatch, HubHostList, HubTerminalList, HubTopic, Pong,
};
use corvid_protocol::{
    COMMAND_TIMEOUT, CompioFrameWriter, HUB_ACTIONS_CAPABILITY, HUB_EVENTS_CAPABILITY, PeerRole,
    ProtocolFault, Session,
};
use uuid::Uuid;

use crate::extract::HostSnapshot;
use crate::state::{
    HostConnectionState, HostRecord, HubAttentionKey, HubAttentionRecord, HubEvent, HubState,
    HubTerminalRecord, HubTerminalTarget,
};
use crate::transport::{self, ServerStream};
use crate::wire;

const MAX_PEERS: usize = 32;
const SUBSCRIBER_QUEUE_LIMIT: usize = 64;
pub const MAX_HUB_EVENTS_PER_BATCH: usize = 256;
const MAX_HUB_LIST_ITEMS: usize = 1024;

pub trait HubActionHandler: Send + Sync {
    fn focus_terminal(
        &self,
        target: HubTerminalTarget,
    ) -> std::result::Result<(), (String, String)>;
    fn acknowledge_attention(
        &self,
        key: HubAttentionKey,
    ) -> std::result::Result<(), (String, String)>;
}

pub struct UnavailableActions;

impl HubActionHandler for UnavailableActions {
    fn focus_terminal(
        &self,
        _target: HubTerminalTarget,
    ) -> std::result::Result<(), (String, String)> {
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

#[derive(Clone, Debug)]
pub enum SubscriberEvent {
    Batch(Vec<HubEvent>),
    Overflowed,
}

pub struct HubEventReceiver {
    rx: async_channel::Receiver<Vec<HubEvent>>,
    overflow: Arc<AtomicBool>,
}

impl HubEventReceiver {
    pub async fn recv(&mut self) -> Option<SubscriberEvent> {
        if self.overflow.swap(false, Ordering::AcqRel) {
            return Some(SubscriberEvent::Overflowed);
        }
        match self.rx.recv().await {
            Ok(batch) => {
                if self.overflow.swap(false, Ordering::AcqRel) {
                    Some(SubscriberEvent::Overflowed)
                } else {
                    Some(SubscriberEvent::Batch(batch))
                }
            }
            Err(_) => self
                .overflow
                .swap(false, Ordering::AcqRel)
                .then_some(SubscriberEvent::Overflowed),
        }
    }
}

struct Subscriber {
    topics: BTreeSet<i32>,
    tx: async_channel::Sender<Vec<HubEvent>>,
    overflow: Arc<AtomicBool>,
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

    pub fn hosts(&self) -> Vec<HostRecord> {
        self.inner.lock().unwrap().state.hosts()
    }

    pub fn attention(&self, host_id: Option<Uuid>) -> Vec<HubAttentionRecord> {
        self.inner.lock().unwrap().state.attention(host_id)
    }

    pub fn terminals(&self, host_id: Option<Uuid>) -> Vec<HubTerminalRecord> {
        self.inner.lock().unwrap().state.terminals(host_id)
    }

    pub fn subscribe(
        &self,
        topics: &[i32],
        replay_initial: bool,
    ) -> (u64, HubEventReceiver, Vec<HubEvent>) {
        let topic_set: BTreeSet<i32> = if topics.is_empty() {
            [
                HubTopic::Hosts as i32,
                HubTopic::Attention as i32,
                HubTopic::Terminals as i32,
            ]
            .into_iter()
            .collect()
        } else {
            topics.iter().copied().collect()
        };
        let (tx, rx) = async_channel::bounded(SUBSCRIBER_QUEUE_LIMIT);
        let overflow = Arc::new(AtomicBool::new(false));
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
            if topic_set.contains(&(HubTopic::Attention as i32)) {
                batch.extend(
                    inner
                        .state
                        .attention(None)
                        .into_iter()
                        .map(HubEvent::AttentionAdded),
                );
            }
            if topic_set.contains(&(HubTopic::Terminals as i32)) {
                batch.extend(
                    inner
                        .state
                        .terminals(None)
                        .into_iter()
                        .map(HubEvent::TerminalUpserted),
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
                overflow: Arc::clone(&overflow),
            },
        );
        (id, HubEventReceiver { rx, overflow }, initial)
    }

    pub fn unsubscribe(&self, id: u64) {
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
        for chunk in filtered.chunks(MAX_HUB_EVENTS_PER_BATCH) {
            match sub.tx.try_send(chunk.to_vec()) {
                Ok(()) => {}
                Err(async_channel::TrySendError::Full(_)) => {
                    sub.overflow.store(true, Ordering::Release);
                    sub.tx.close();
                    return false;
                }
                Err(async_channel::TrySendError::Closed(_)) => {
                    return false;
                }
            }
        }
        true
    });
}

fn event_topic(event: &HubEvent) -> i32 {
    match event {
        HubEvent::HostStateChanged(_) => HubTopic::Hosts as i32,
        HubEvent::AttentionAdded(_) | HubEvent::AttentionRemoved(_) => HubTopic::Attention as i32,
        HubEvent::TerminalUpserted(_) | HubEvent::TerminalRemoved(_) => HubTopic::Terminals as i32,
    }
}

pub struct HubServer {
    runtime_dir: PathBuf,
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
        ensure_runtime_dir(runtime_dir)?;
        let handle = HubHandle::new();
        let server = Self {
            runtime_dir: runtime_dir.to_path_buf(),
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
        if !matches!(stop.try_recv(), Err(async_channel::TryRecvError::Empty)) {
            return Ok(());
        }
        let listener = corvid_async::select! {
            _ = stop.recv() => return Ok(()),
            bound = transport::bind(&self.runtime_dir) => bound?,
        };
        let cancel = CancelToken::new();
        let stop_cancel = cancel.clone();
        let stop_watcher = corvid_async::task::spawn(async move {
            let _ = stop.recv().await;
            stop_cancel.cancel();
        });
        if let Some(tx) = ready {
            let _ = tx.try_send(());
        }

        let active_peers = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handle = self.handle;
        let actions = self.actions;
        let hub_id = self.hub_id.to_string();
        let epoch = self.epoch.to_string();
        let mut peer_tasks: Vec<corvid_async::task::JoinHandle<()>> = Vec::new();
        let accept_result = transport::accept_loop(&listener, &cancel, |stream| {
            if active_peers.load(Ordering::Relaxed) >= MAX_PEERS {
                return;
            }
            peer_tasks.retain(|task| !task.is_finished());
            let peers = Arc::clone(&active_peers);
            peers.fetch_add(1, Ordering::Relaxed);
            let handle = handle.clone();
            let actions = Arc::clone(&actions);
            let hub_id = hub_id.clone();
            let epoch = epoch.clone();
            let peer_cancel = cancel.clone();
            peer_tasks.push(corvid_async::task::spawn(async move {
                let fut = serve_peer(
                    stream,
                    &hub_id,
                    &epoch,
                    handle,
                    actions,
                    peer_cancel.clone(),
                );
                #[cfg(windows)]
                let fut = fut.with_cancel(peer_cancel);
                let _ = fut.await;
                peers.fetch_sub(1, Ordering::Relaxed);
            }));
        })
        .await;

        cancel.cancel();
        stop_watcher.abort();
        let _ = stop_watcher.await;
        let _ = timeout(std::time::Duration::from_secs(1), async {
            for task in &mut peer_tasks {
                let _ = task.await;
            }
        })
        .await;
        for task in peer_tasks {
            if !task.is_finished() {
                task.abort();
            }
        }
        accept_result
    }
}

async fn serve_peer(
    stream: ServerStream,
    hub_id: &str,
    epoch: &str,
    handle: HubHandle,
    actions: Arc<dyn HubActionHandler>,
    cancel: CancelToken,
) -> Result<()> {
    let accepted = match accept_session(
        stream,
        AcceptOptions::new(
            PeerRole::Hub,
            hub_id,
            epoch,
            &[HUB_EVENTS_CAPABILITY, HUB_ACTIONS_CAPABILITY],
        ),
    )
    .await
    {
        Ok(accepted) => accepted,
        Err(_) => return Ok(()),
    };
    let session = accepted.session;
    let mut reader = accepted.reader;
    let mut writer = accepted.writer;

    loop {
        #[cfg(not(windows))]
        let next_request = corvid_async::select! {
            _ = cancel.clone().wait() => return Ok(()),
            next = reader.next_envelope() => next?,
        };
        #[cfg(windows)]
        let next_request = reader.next_envelope().await?;
        let Some(request) = next_request else {
            break;
        };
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
                let raw_attention: Vec<_> = handle
                    .inner
                    .lock()
                    .unwrap()
                    .state
                    .attention(filter)
                    .iter()
                    .map(wire::attention_to_wire)
                    .collect();
                let attention = wire::budget_attention_list(raw_attention, MAX_HUB_LIST_ITEMS);
                send_reply(
                    &session,
                    &mut writer,
                    request_id,
                    Body::HubAttentionList(HubAttentionList { attention }),
                )
                .await?;
            }
            Body::ListHubTerminals(query) => {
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
                let raw_terminals: Vec<_> = handle
                    .inner
                    .lock()
                    .unwrap()
                    .state
                    .terminals(filter)
                    .iter()
                    .map(wire::terminal_to_wire)
                    .collect();
                let terminals = wire::budget_terminal_list(raw_terminals, MAX_HUB_LIST_ITEMS);
                send_reply(
                    &session,
                    &mut writer,
                    request_id,
                    Body::HubTerminalList(HubTerminalList { terminals }),
                )
                .await?;
            }
            Body::HubFocusTerminal(req) => {
                let result = match wire::focus_terminal_from_wire(req) {
                    Ok(target) => match actions.focus_terminal(target) {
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
                    Err(_) => HubActionResult {
                        ok: false,
                        error_code: Some("InvalidArgument".to_owned()),
                        error_message: Some("invalid HubFocusTerminal target".to_owned()),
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
                let (sub_id, mut rx, initial) = handle.subscribe(&sub.topics, sub.replay_initial);
                let batches = wire::chunk_hub_event_batches(&initial, MAX_HUB_EVENTS_PER_BATCH);
                if batches.is_empty() {
                    if send_reply(
                        &session,
                        &mut writer,
                        request_id.clone(),
                        Body::HubEventBatch(HubEventBatch { events: Vec::new() }),
                    )
                    .await
                    .is_err()
                    {
                        handle.unsubscribe(sub_id);
                        return Ok(());
                    }
                } else {
                    for (idx, wire_batch) in batches.into_iter().enumerate() {
                        let chunk_req_id = if idx == 0 { request_id.clone() } else { None };
                        if send_reply(
                            &session,
                            &mut writer,
                            chunk_req_id,
                            Body::HubEventBatch(wire_batch),
                        )
                        .await
                        .is_err()
                        {
                            handle.unsubscribe(sub_id);
                            return Ok(());
                        }
                    }
                }
                let (eof_tx, eof_rx) = async_channel::bounded::<()>(1);
                #[cfg(windows)]
                let reader_cancel = CancelToken::new();
                #[cfg(windows)]
                let mut reader_task = {
                    let reader_task_cancel = reader_cancel.clone();
                    corvid_async::task::spawn(async move {
                        while matches!(
                            reader
                                .next_envelope()
                                .with_cancel(reader_task_cancel.clone())
                                .await,
                            Ok(Some(_))
                        ) {}
                        let _ = eof_tx.send(()).await;
                    })
                };
                #[cfg(not(windows))]
                let reader_task = corvid_async::task::spawn(async move {
                    while matches!(reader.next_envelope().await, Ok(Some(_))) {}
                    let _ = eof_tx.send(()).await;
                });
                'serve_sub: loop {
                    corvid_async::select! {
                        _ = cancel.clone().wait() => {
                            break;
                        }
                        _ = eof_rx.recv() => {
                            break;
                        }
                        event = rx.recv() => {
                            let Some(sub_event) = event else {
                                break;
                            };
                            match sub_event {
                                SubscriberEvent::Batch(batch) => {
                                    for wire_batch in wire::chunk_hub_event_batches(&batch, MAX_HUB_EVENTS_PER_BATCH) {
                                        if send_reply(&session, &mut writer, None, Body::HubEventBatch(wire_batch))
                                            .await
                                            .is_err()
                                        {
                                            break 'serve_sub;
                                        }
                                    }
                                }
                                SubscriberEvent::Overflowed => {
                                    let fault = ProtocolFault::new(
                                        "ResyncRequired",
                                        "hub subscriber queue overflowed",
                                    );
                                    let _ = send_reply(
                                        &session,
                                        &mut writer,
                                        None,
                                        Body::Error(fault.into_wire()),
                                    )
                                    .await;
                                    break;
                                }
                            }
                        }
                    }
                }
                #[cfg(windows)]
                {
                    reader_cancel.cancel();
                    if timeout(std::time::Duration::from_millis(200), &mut reader_task)
                        .await
                        .is_err()
                    {
                        reader_task.abort();
                        let _ = reader_task.await;
                    }
                }
                #[cfg(not(windows))]
                {
                    reader_task.abort();
                    let _ = reader_task.await;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscriber_overflow_delivers_overflowed_even_when_queue_is_full() {
        let handle = HubHandle::new();
        let (_sub_id, mut rx, _initial) = handle.subscribe(&[HubTopic::Hosts as i32], false);
        for i in 0..=SUBSCRIBER_QUEUE_LIMIT + 5 {
            let host_id = Uuid::new_v4();
            let mut inner = handle.inner.lock().unwrap();
            let events = vec![HubEvent::HostStateChanged(HostRecord {
                host_id,
                label: format!("h-{i}"),
                connection: HostConnectionState::Ready,
                epoch: Some(Uuid::new_v4()),
                sequence: i as u64,
            })];
            broadcast(&mut inner.subscribers, &events);
        }
        let received = compio::runtime::Runtime::new().unwrap().block_on(rx.recv());
        assert!(matches!(received, Some(SubscriberEvent::Overflowed)));
    }
}
