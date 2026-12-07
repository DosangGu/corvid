use std::path::{Path, PathBuf};

use uuid::Uuid;

use crate::error::SdkError;
use crate::types::{
    AgentInfo, AgentKey, AttentionInfo, AttentionKey, HostInfo, HubEvent, HubTopic,
};

type ReplyTx<T> = async_channel::Sender<Result<T, SdkError>>;

enum HubCommand {
    Ping {
        reply: ReplyTx<()>,
    },
    ListHosts {
        reply: ReplyTx<Vec<HostInfo>>,
    },
    ListAgents {
        host_id: Option<Uuid>,
        reply: ReplyTx<Vec<AgentInfo>>,
    },
    ListAttention {
        host_id: Option<Uuid>,
        reply: ReplyTx<Vec<AttentionInfo>>,
    },
    FocusAgent {
        key: AgentKey,
        reply: ReplyTx<()>,
    },
    AcknowledgeAttention {
        key: AttentionKey,
        reply: ReplyTx<()>,
    },
}

#[derive(Clone)]
pub struct HubClient {
    runtime_dir: PathBuf,
    client_name: String,
    tx: async_channel::Sender<HubCommand>,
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
        let (tx, rx) = async_channel::bounded::<HubCommand>(32);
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

                while let Ok(cmd) = rx.recv().await {
                    match cmd {
                        HubCommand::Ping { reply } => {
                            let res = client
                                .raw_call(corvid_protocol::wire::envelope::Body::Ping(
                                    corvid_protocol::wire::Ping {},
                                ))
                                .await
                                .map(|_| ())
                                .map_err(SdkError::from_anyhow);
                            let _ = reply.send(res).await;
                        }
                        HubCommand::ListHosts { reply } => {
                            let res = client
                                .list_hosts()
                                .await
                                .map(|hosts| hosts.into_iter().map(Into::into).collect())
                                .map_err(SdkError::from_anyhow);
                            let _ = reply.send(res).await;
                        }
                        HubCommand::ListAgents { host_id, reply } => {
                            let res = client
                                .list_agents(host_id)
                                .await
                                .map(|agents| agents.into_iter().map(Into::into).collect())
                                .map_err(SdkError::from_anyhow);
                            let _ = reply.send(res).await;
                        }
                        HubCommand::ListAttention { host_id, reply } => {
                            let res = client
                                .list_attention(host_id)
                                .await
                                .map(|att| att.into_iter().map(Into::into).collect())
                                .map_err(SdkError::from_anyhow);
                            let _ = reply.send(res).await;
                        }
                        HubCommand::FocusAgent { key, reply } => {
                            let res = client
                                .focus_agent(key.into())
                                .await
                                .map_err(SdkError::from_anyhow);
                            let _ = reply.send(res).await;
                        }
                        HubCommand::AcknowledgeAttention { key, reply } => {
                            let res = client
                                .acknowledge_attention(key.into())
                                .await
                                .map_err(SdkError::from_anyhow);
                            let _ = reply.send(res).await;
                        }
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

    fn call_sync<T>(&self, make: impl FnOnce(ReplyTx<T>) -> HubCommand) -> Result<T, SdkError> {
        let (reply_tx, reply_rx) = async_channel::bounded(1);
        self.tx
            .send_blocking(make(reply_tx))
            .map_err(|_| SdkError::Closed)?;
        reply_rx.recv_blocking().map_err(|_| SdkError::Closed)?
    }

    async fn call_async<T>(
        &self,
        make: impl FnOnce(ReplyTx<T>) -> HubCommand,
    ) -> Result<T, SdkError> {
        let (reply_tx, reply_rx) = async_channel::bounded(1);
        self.tx
            .send(make(reply_tx))
            .await
            .map_err(|_| SdkError::Closed)?;
        reply_rx.recv().await.map_err(|_| SdkError::Closed)?
    }

    pub fn ping(&self) -> Result<(), SdkError> {
        self.call_sync(|reply| HubCommand::Ping { reply })
    }

    pub async fn ping_async(&self) -> Result<(), SdkError> {
        self.call_async(|reply| HubCommand::Ping { reply }).await
    }

    pub fn list_hosts(&self) -> Result<Vec<HostInfo>, SdkError> {
        self.call_sync(|reply| HubCommand::ListHosts { reply })
    }

    pub async fn list_hosts_async(&self) -> Result<Vec<HostInfo>, SdkError> {
        self.call_async(|reply| HubCommand::ListHosts { reply })
            .await
    }

    pub fn list_agents(&self, host_id: Option<Uuid>) -> Result<Vec<AgentInfo>, SdkError> {
        self.call_sync(|reply| HubCommand::ListAgents { host_id, reply })
    }

    pub async fn list_agents_async(
        &self,
        host_id: Option<Uuid>,
    ) -> Result<Vec<AgentInfo>, SdkError> {
        self.call_async(|reply| HubCommand::ListAgents { host_id, reply })
            .await
    }

    pub fn list_attention(&self, host_id: Option<Uuid>) -> Result<Vec<AttentionInfo>, SdkError> {
        self.call_sync(|reply| HubCommand::ListAttention { host_id, reply })
    }

    pub async fn list_attention_async(
        &self,
        host_id: Option<Uuid>,
    ) -> Result<Vec<AttentionInfo>, SdkError> {
        self.call_async(|reply| HubCommand::ListAttention { host_id, reply })
            .await
    }

    pub fn focus_agent(&self, key: AgentKey) -> Result<(), SdkError> {
        self.call_sync(|reply| HubCommand::FocusAgent { key, reply })
    }

    pub async fn focus_agent_async(&self, key: AgentKey) -> Result<(), SdkError> {
        self.call_async(|reply| HubCommand::FocusAgent { key, reply })
            .await
    }

    pub fn acknowledge_attention(&self, key: AttentionKey) -> Result<(), SdkError> {
        self.call_sync(|reply| HubCommand::AcknowledgeAttention { key, reply })
    }

    pub async fn acknowledge_attention_async(&self, key: AttentionKey) -> Result<(), SdkError> {
        self.call_async(|reply| HubCommand::AcknowledgeAttention { key, reply })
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
                let initial_events = initial.into_iter().map(Into::into).collect();
                if ready_tx
                    .send(Ok(HubSubscription {
                        initial: initial_events,
                        rx: batch_rx,
                    }))
                    .await
                    .is_err()
                {
                    return;
                }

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
        })
        .map_err(|e| SdkError::Connection(e.to_string()))?;

        Ok(ready_rx)
    }
}

pub struct HubSubscription {
    initial: Vec<HubEvent>,
    rx: async_channel::Receiver<Result<Vec<HubEvent>, SdkError>>,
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
