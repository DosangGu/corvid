//! Direct client for the local Corvid Hub (`hub.sock`), supporting multi-host
//! queries, event subscriptions, safe focus actions, and allowlisted
//! `hub.services.v1` calls/subscriptions.

use std::path::{Path, PathBuf};

use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{CallService, ListHubHosts, ListHubTerminals, Ping};
use serde::Serialize;
use serde::de::DeserializeOwned;
use uuid::Uuid;

use crate::error::SdkError;
use crate::host::{decode_hub_hosts, decode_hub_terminals, decode_unit};
use crate::types::{HostInfo, HubEvent, HubTopic, ServiceEvent, TerminalInfo, TerminalTarget};

type ReplyTx<T> = async_channel::Sender<Result<T, SdkError>>;

struct HubRequest {
    body: Body,
    reply: ReplyTx<Body>,
}

/// Cloneable client handle for querying and subscribing to the local Corvid Hub.
#[derive(Clone)]
pub struct HubClient {
    runtime_dir: PathBuf,
    client_name: String,
    tx: async_channel::Sender<HubRequest>,
}

impl HubClient {
    pub fn connect_default(client_name: &str) -> Result<Self, SdkError> {
        if let Ok(desktop_dir) = corvid_protocol::paths::desktop_hub_runtime(None)
            && let Ok(client) = Self::connect(desktop_dir.path(), client_name)
        {
            return Ok(client);
        }
        let runtime = corvid_protocol::paths::hub_runtime(None)
            .map_err(SdkError::from_anyhow)?
            .prepare()
            .map_err(SdkError::from_anyhow)?;
        Self::connect(&runtime, client_name)
    }

    pub fn connect(runtime_dir: &Path, client_name: &str) -> Result<Self, SdkError> {
        let runtime_dir = runtime_dir.to_path_buf();
        let client_name = client_name.to_owned();
        let (tx, rx) = async_channel::bounded::<HubRequest>(32);
        let (ready_tx, ready_rx) = async_channel::bounded::<Result<(), SdkError>>(1);

        let worker_dir = runtime_dir.clone();
        let worker_name = client_name.clone();
        corvid_async::task::worker("corvid-sdk-hub", move |runtime| {
            runtime.block_on(async move {
                let mut client =
                    match corvid_hub::HubClient::connect(&worker_dir, &worker_name).await {
                        Ok(client) => {
                            let _ = ready_tx.send(Ok(())).await;
                            client
                        }
                        Err(err) => {
                            let _ = ready_tx.send(Err(SdkError::from_anyhow(err))).await;
                            return;
                        }
                    };

                while let Ok(req) = rx.recv().await {
                    let raw = client.raw_call(req.body).await;
                    let is_fatal = matches!(
                        &raw,
                        Err(err) if !err.is::<corvid_protocol::ProtocolFault>()
                    );
                    let res = raw.map_err(SdkError::from_anyhow);
                    let _ = req.reply.try_send(res);
                    if is_fatal {
                        break;
                    }
                }
            });
        })
        .map_err(|e| SdkError::Connection(e.to_string()))?;

        ready_rx.recv_blocking().map_err(|_| SdkError::Closed)??;
        Ok(Self {
            runtime_dir,
            client_name,
            tx,
        })
    }

    fn call_sync<T>(
        &self,
        body: Body,
        decode: impl FnOnce(Body) -> Result<T, SdkError>,
    ) -> Result<T, SdkError> {
        let (reply_tx, reply_rx) = async_channel::bounded(1);
        self.tx
            .send_blocking(HubRequest {
                body,
                reply: reply_tx,
            })
            .map_err(|_| SdkError::Closed)?;
        let body = reply_rx.recv_blocking().map_err(|_| SdkError::Closed)??;
        decode(body)
    }

    async fn call_async<T>(
        &self,
        body: Body,
        decode: impl FnOnce(Body) -> Result<T, SdkError>,
    ) -> Result<T, SdkError> {
        let (reply_tx, reply_rx) = async_channel::bounded(1);
        self.tx
            .send(HubRequest {
                body,
                reply: reply_tx,
            })
            .await
            .map_err(|_| SdkError::Closed)?;
        let body = reply_rx.recv().await.map_err(|_| SdkError::Closed)??;
        decode(body)
    }

    pub fn ping(&self) -> Result<(), SdkError> {
        self.call_sync(Body::Ping(Ping {}), decode_unit)
    }

    pub async fn ping_async(&self) -> Result<(), SdkError> {
        self.call_async(Body::Ping(Ping {}), decode_unit).await
    }

    pub fn list_hosts(&self) -> Result<Vec<HostInfo>, SdkError> {
        self.call_sync(Body::ListHubHosts(ListHubHosts {}), decode_hub_hosts)
    }

    pub async fn list_hosts_async(&self) -> Result<Vec<HostInfo>, SdkError> {
        self.call_async(Body::ListHubHosts(ListHubHosts {}), decode_hub_hosts)
            .await
    }

    pub fn list_terminals(&self, host_id: Option<Uuid>) -> Result<Vec<TerminalInfo>, SdkError> {
        self.call_sync(
            Body::ListHubTerminals(ListHubTerminals {
                host_id: host_id.map(|id| id.to_string()),
            }),
            decode_hub_terminals,
        )
    }

    pub async fn list_terminals_async(
        &self,
        host_id: Option<Uuid>,
    ) -> Result<Vec<TerminalInfo>, SdkError> {
        self.call_async(
            Body::ListHubTerminals(ListHubTerminals {
                host_id: host_id.map(|id| id.to_string()),
            }),
            decode_hub_terminals,
        )
        .await
    }

    pub fn focus_terminal(&self, target: TerminalTarget) -> Result<(), SdkError> {
        self.call_sync(
            Body::HubFocusTerminal(corvid_hub::wire::focus_terminal_to_wire(target.into())),
            decode_unit,
        )
    }

    pub async fn focus_terminal_async(&self, target: TerminalTarget) -> Result<(), SdkError> {
        self.call_async(
            Body::HubFocusTerminal(corvid_hub::wire::focus_terminal_to_wire(target.into())),
            decode_unit,
        )
        .await
    }

    pub fn call_service(
        &self,
        service_id: &str,
        method: &str,
        payload_json: &[u8],
    ) -> Result<Vec<u8>, SdkError> {
        self.call_sync(
            Body::CallService(CallService {
                service_id: service_id.to_owned(),
                method: method.to_owned(),
                payload_json: payload_json.to_vec(),
                host_id: None,
            }),
            decode_service_response,
        )
    }

    pub async fn call_service_async(
        &self,
        service_id: &str,
        method: &str,
        payload_json: &[u8],
    ) -> Result<Vec<u8>, SdkError> {
        self.call_async(
            Body::CallService(CallService {
                service_id: service_id.to_owned(),
                method: method.to_owned(),
                payload_json: payload_json.to_vec(),
                host_id: None,
            }),
            decode_service_response,
        )
        .await
    }

    pub fn call_service_json<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        service_id: &str,
        method: &str,
        req: &Req,
    ) -> Result<Resp, SdkError> {
        let payload =
            serde_json::to_vec(req).map_err(|err| SdkError::InvalidArgument(err.to_string()))?;
        let bytes = self.call_service(service_id, method, &payload)?;
        serde_json::from_slice(&bytes).map_err(|err| SdkError::Protocol {
            code: "InvalidResponse".to_owned(),
            message: err.to_string(),
        })
    }

    pub async fn call_service_json_async<Req: Serialize, Resp: DeserializeOwned>(
        &self,
        service_id: &str,
        method: &str,
        req: &Req,
    ) -> Result<Resp, SdkError> {
        let payload =
            serde_json::to_vec(req).map_err(|err| SdkError::InvalidArgument(err.to_string()))?;
        let bytes = self
            .call_service_async(service_id, method, &payload)
            .await?;
        serde_json::from_slice(&bytes).map_err(|err| SdkError::Protocol {
            code: "InvalidResponse".to_owned(),
            message: err.to_string(),
        })
    }

    pub fn subscribe_service(
        &self,
        service_id: &str,
        topics: &[&str],
    ) -> Result<HubServiceSubscription, SdkError> {
        let ready_rx = self.spawn_service_subscription(service_id, topics)?;
        ready_rx.recv_blocking().map_err(|_| SdkError::Closed)?
    }

    pub async fn subscribe_service_async(
        &self,
        service_id: &str,
        topics: &[&str],
    ) -> Result<HubServiceSubscription, SdkError> {
        let ready_rx = self.spawn_service_subscription(service_id, topics)?;
        ready_rx.recv().await.map_err(|_| SdkError::Closed)?
    }

    fn spawn_service_subscription(
        &self,
        service_id: &str,
        topics: &[&str],
    ) -> Result<async_channel::Receiver<Result<HubServiceSubscription, SdkError>>, SdkError> {
        let runtime_dir = self.runtime_dir.clone();
        let client_name = self.client_name.clone();
        let service_id = service_id.to_owned();
        let topic_list: Vec<String> = topics.iter().map(|t| (*t).to_owned()).collect();
        let (ready_tx, ready_rx) = async_channel::bounded(1);

        corvid_async::task::worker("corvid-sdk-hub-svc-sub", move |runtime| {
            runtime.block_on(async move {
                let client = match corvid_hub::HubClient::connect(&runtime_dir, &client_name).await
                {
                    Ok(client) => client,
                    Err(err) => {
                        let _ = ready_tx.send(Err(SdkError::from_anyhow(err))).await;
                        return;
                    }
                };
                let mut stream = match client.subscribe_service(&service_id, topic_list).await {
                    Ok(stream) => stream,
                    Err(err) => {
                        let _ = ready_tx.send(Err(SdkError::from_anyhow(err))).await;
                        return;
                    }
                };

                let (event_tx, event_rx) = async_channel::bounded(64);
                let (cancel_tx, cancel_rx) = async_channel::bounded::<()>(1);
                if ready_tx
                    .send(Ok(HubServiceSubscription {
                        rx: event_rx,
                        _cancel_tx: cancel_tx,
                    }))
                    .await
                    .is_err()
                {
                    return;
                }

                let mut reader_task = corvid_async::task::spawn(async move {
                    loop {
                        match stream.next_event().await {
                            Ok(Some(event)) => {
                                let mapped = map_hub_service_event(event);
                                if event_tx.send(Ok(mapped)).await.is_err() {
                                    break;
                                }
                            }
                            Ok(None) => break,
                            Err(err) => {
                                let _ = event_tx.send(Err(SdkError::from_anyhow(err))).await;
                                break;
                            }
                        }
                    }
                });
                corvid_async::select! {
                    _ = cancel_rx.recv() => {
                        reader_task.abort();
                        let _ = reader_task.await;
                    }
                    _ = &mut reader_task => {}
                }
            });
        })
        .map_err(|e| SdkError::Connection(e.to_string()))?;

        Ok(ready_rx)
    }

    pub fn subscribe(
        &self,
        topics: &[HubTopic],
        replay_initial: bool,
    ) -> Result<HubSubscription, SdkError> {
        let ready_rx = self.spawn_subscription(topics, replay_initial)?;
        ready_rx.recv_blocking().map_err(|_| SdkError::Closed)?
    }

    pub async fn subscribe_async(
        &self,
        topics: &[HubTopic],
        replay_initial: bool,
    ) -> Result<HubSubscription, SdkError> {
        let ready_rx = self.spawn_subscription(topics, replay_initial)?;
        ready_rx.recv().await.map_err(|_| SdkError::Closed)?
    }

    fn spawn_subscription(
        &self,
        topics: &[HubTopic],
        replay_initial: bool,
    ) -> Result<async_channel::Receiver<Result<HubSubscription, SdkError>>, SdkError> {
        let runtime_dir = self.runtime_dir.clone();
        let client_name = self.client_name.clone();
        let wire_topics: Vec<corvid_protocol::wire::HubTopic> =
            topics.iter().copied().map(Into::into).collect();
        let (ready_tx, ready_rx) = async_channel::bounded(1);

        corvid_async::task::worker("corvid-sdk-hub-sub", move |runtime| {
            runtime.block_on(async move {
                let client = match corvid_hub::HubClient::connect(&runtime_dir, &client_name).await
                {
                    Ok(client) => client,
                    Err(err) => {
                        let _ = ready_tx.send(Err(SdkError::from_anyhow(err))).await;
                        return;
                    }
                };
                let (initial, mut stream) =
                    match client.subscribe_events(wire_topics, replay_initial).await {
                        Ok(pair) => pair,
                        Err(err) => {
                            let _ = ready_tx.send(Err(SdkError::from_anyhow(err))).await;
                            return;
                        }
                    };

                let (batch_tx, batch_rx) = async_channel::bounded(64);
                let (cancel_tx, cancel_rx) = async_channel::bounded::<()>(1);
                let initial_events = initial.into_iter().map(Into::into).collect();
                if ready_tx
                    .send(Ok(HubSubscription {
                        initial: initial_events,
                        rx: batch_rx,
                        _cancel_tx: cancel_tx,
                    }))
                    .await
                    .is_err()
                {
                    return;
                }

                let mut reader_task = corvid_async::task::spawn(async move {
                    loop {
                        match stream.next_batch().await {
                            Ok(Some(batch)) => {
                                let events = batch.into_iter().map(Into::into).collect();
                                if batch_tx.send(Ok(events)).await.is_err() {
                                    break;
                                }
                            }
                            Ok(None) => break,
                            Err(err) => {
                                let _ = batch_tx.send(Err(SdkError::from_anyhow(err))).await;
                                break;
                            }
                        }
                    }
                });
                corvid_async::select! {
                    _ = cancel_rx.recv() => {
                        reader_task.abort();
                        let _ = reader_task.await;
                    }
                    _ = &mut reader_task => {}
                }
            });
        })
        .map_err(|e| SdkError::Connection(e.to_string()))?;

        Ok(ready_rx)
    }
}

pub struct HubSubscription {
    initial: Vec<HubEvent>,
    rx: async_channel::Receiver<Result<Vec<HubEvent>, SdkError>>,
    _cancel_tx: async_channel::Sender<()>,
}

impl HubSubscription {
    pub fn initial_events(&self) -> &[HubEvent] {
        &self.initial
    }

    pub fn next_batch(&mut self) -> Result<Option<Vec<HubEvent>>, SdkError> {
        match self.rx.recv_blocking() {
            Ok(Ok(batch)) => Ok(Some(batch)),
            Ok(Err(err)) => Err(err),
            Err(_) => Ok(None),
        }
    }

    pub async fn next_batch_async(&mut self) -> Result<Option<Vec<HubEvent>>, SdkError> {
        match self.rx.recv().await {
            Ok(Ok(batch)) => Ok(Some(batch)),
            Ok(Err(err)) => Err(err),
            Err(_) => Ok(None),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HubServiceEvent {
    Events(Vec<ServiceEvent>),
    ProviderChanged {
        service_id: String,
        available: bool,
        provider_plugin_id: Option<String>,
    },
}

pub struct HubServiceSubscription {
    rx: async_channel::Receiver<Result<HubServiceEvent, SdkError>>,
    _cancel_tx: async_channel::Sender<()>,
}

impl HubServiceSubscription {
    pub fn next_event(&mut self) -> Result<Option<HubServiceEvent>, SdkError> {
        match self.rx.recv_blocking() {
            Ok(Ok(event)) => Ok(Some(event)),
            Ok(Err(err)) => Err(err),
            Err(_) => Ok(None),
        }
    }

    pub async fn next_event_async(&mut self) -> Result<Option<HubServiceEvent>, SdkError> {
        match self.rx.recv().await {
            Ok(Ok(event)) => Ok(Some(event)),
            Ok(Err(err)) => Err(err),
            Err(_) => Ok(None),
        }
    }
}

fn decode_service_response(body: Body) -> Result<Vec<u8>, SdkError> {
    match body {
        Body::ServiceResponse(resp) if resp.ok => Ok(resp.payload_json),
        Body::ServiceResponse(resp) => Err(SdkError::Protocol {
            code: resp.error_code.unwrap_or_else(|| "ServiceError".to_owned()),
            message: resp.error_message.unwrap_or_default(),
        }),
        other => Err(SdkError::Protocol {
            code: "UnexpectedResponse".to_owned(),
            message: format!("unexpected Hub service response: {other:?}"),
        }),
    }
}

fn map_hub_service_event(event: corvid_hub::HubServiceEvent) -> HubServiceEvent {
    match event {
        corvid_hub::HubServiceEvent::Events(batch) => {
            let events: Vec<ServiceEvent> = batch
                .events
                .into_iter()
                .map(|ev| {
                    let host_id = ev
                        .host_id
                        .as_deref()
                        .and_then(|raw| Uuid::parse_str(raw).ok());
                    ServiceEvent {
                        service_id: ev.service_id,
                        topic: ev.topic,
                        payload_json: ev.payload_json,
                        sequence: ev.sequence,
                        host_id,
                    }
                })
                .collect();
            HubServiceEvent::Events(events)
        }
        corvid_hub::HubServiceEvent::ProviderChanged(changed) => HubServiceEvent::ProviderChanged {
            service_id: changed.service_id,
            available: changed.available,
            provider_plugin_id: changed.provider_plugin_id,
        },
    }
}
