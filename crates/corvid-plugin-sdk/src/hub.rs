use std::path::{Path, PathBuf};

use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    HubAcknowledgeAttention, HubFocusAgent, ListHubAgents, ListHubAttention, ListHubHosts,
    ListHubTerminals, Ping,
};
use uuid::Uuid;

use crate::error::SdkError;
use crate::host::{
    decode_hub_agents, decode_hub_attention, decode_hub_hosts, decode_hub_terminals, decode_unit,
};
use crate::types::{
    AgentInfo, AgentKey, AttentionInfo, AttentionKey, HostInfo, HubEvent, HubTopic, TerminalInfo,
};

type ReplyTx<T> = async_channel::Sender<Result<T, SdkError>>;

struct HubRequest {
    body: Body,
    reply: ReplyTx<Body>,
}

#[derive(Clone)]
pub struct HubClient {
    runtime_dir: PathBuf,
    client_name: String,
    tx: async_channel::Sender<HubRequest>,
}

impl HubClient {
    pub fn connect_default(client_name: &str) -> Result<Self, SdkError> {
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

    pub fn list_agents(&self, host_id: Option<Uuid>) -> Result<Vec<AgentInfo>, SdkError> {
        self.call_sync(
            Body::ListHubAgents(ListHubAgents {
                host_id: host_id.map(|id| id.to_string()),
            }),
            decode_hub_agents,
        )
    }

    pub async fn list_agents_async(
        &self,
        host_id: Option<Uuid>,
    ) -> Result<Vec<AgentInfo>, SdkError> {
        self.call_async(
            Body::ListHubAgents(ListHubAgents {
                host_id: host_id.map(|id| id.to_string()),
            }),
            decode_hub_agents,
        )
        .await
    }

    pub fn list_attention(&self, host_id: Option<Uuid>) -> Result<Vec<AttentionInfo>, SdkError> {
        self.call_sync(
            Body::ListHubAttention(ListHubAttention {
                host_id: host_id.map(|id| id.to_string()),
            }),
            decode_hub_attention,
        )
    }

    pub async fn list_attention_async(
        &self,
        host_id: Option<Uuid>,
    ) -> Result<Vec<AttentionInfo>, SdkError> {
        self.call_async(
            Body::ListHubAttention(ListHubAttention {
                host_id: host_id.map(|id| id.to_string()),
            }),
            decode_hub_attention,
        )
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

    pub fn focus_agent(&self, key: AgentKey) -> Result<(), SdkError> {
        self.call_sync(
            Body::HubFocusAgent(HubFocusAgent {
                key: Some(corvid_hub::wire::agent_key_to_wire(key.into())),
            }),
            decode_unit,
        )
    }

    pub async fn focus_agent_async(&self, key: AgentKey) -> Result<(), SdkError> {
        self.call_async(
            Body::HubFocusAgent(HubFocusAgent {
                key: Some(corvid_hub::wire::agent_key_to_wire(key.into())),
            }),
            decode_unit,
        )
        .await
    }

    pub fn acknowledge_attention(&self, key: AttentionKey) -> Result<(), SdkError> {
        self.call_sync(
            Body::HubAcknowledgeAttention(HubAcknowledgeAttention {
                key: Some(corvid_hub::wire::attention_key_to_wire(&key.into())),
            }),
            decode_unit,
        )
    }

    pub async fn acknowledge_attention_async(&self, key: AttentionKey) -> Result<(), SdkError> {
        self.call_async(
            Body::HubAcknowledgeAttention(HubAcknowledgeAttention {
                key: Some(corvid_hub::wire::attention_key_to_wire(&key.into())),
            }),
            decode_unit,
        )
        .await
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
