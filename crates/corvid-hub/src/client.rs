use std::path::Path;

use anyhow::{Context, Result};
use compio::io::util::Splittable;
use compio::time::timeout;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    CallService, HubTopic, ListHubHosts, ListHubTerminals, ServiceResponse, SubscribeHubEvents,
    SubscribeService,
};
use corvid_protocol::{
    COMMAND_TIMEOUT, CompioFrameReader, CompioFrameWriter, FrameRole, HUB_ACTIONS_CAPABILITY,
    HUB_EVENTS_CAPABILITY, HUB_SERVICES_CAPABILITY, PeerRole, ProtocolFault, Session,
    check_hello_result, hello,
};
use uuid::Uuid;

use crate::service::HubServiceEvent;
use crate::state::{HostRecord, HubEvent, HubTerminalRecord, HubTerminalTarget};
use crate::transport::{self, ClientStream};
use crate::wire;

pub struct HubClient {
    session: Session,
    reader: CompioFrameReader<ClientStream>,
    writer: CompioFrameWriter<ClientStream>,
    next_id: u64,
}

impl HubClient {
    pub async fn connect(runtime_dir: &Path, client_name: &str) -> Result<Self> {
        let stream = transport::connect(runtime_dir).await?;
        let (read, write) = stream.split();
        let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly).await?;
        let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly).await?;
        let greeting = hello(
            "hub-hello".into(),
            Some(client_name.to_owned()),
            vec![HUB_EVENTS_CAPABILITY.into(), HUB_ACTIONS_CAPABILITY.into()],
        );
        timeout(COMMAND_TIMEOUT, writer.envelope(&greeting))
            .await
            .context("Hub Hello write timed out")??;
        let reply = timeout(COMMAND_TIMEOUT, reader.next_envelope())
            .await
            .context("Hub HelloResult read timed out")??
            .context("missing Hub HelloResult")?;
        let session = check_hello_result(&greeting, &reply, PeerRole::Hub)?;
        Ok(Self {
            session,
            reader,
            writer,
            next_id: 1,
        })
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    pub fn supports_services(&self) -> bool {
        self.session
            .capabilities
            .iter()
            .any(|cap| cap == HUB_SERVICES_CAPABILITY)
    }

    pub async fn list_hosts(&mut self) -> Result<Vec<HostRecord>> {
        match self.call(Body::ListHubHosts(ListHubHosts {})).await? {
            Body::HubHostList(list) => list.hosts.iter().map(wire::host_from_wire).collect(),
            other => anyhow::bail!("unexpected Hub reply: {other:?}"),
        }
    }

    pub async fn list_terminals(
        &mut self,
        host_id: Option<Uuid>,
    ) -> Result<Vec<HubTerminalRecord>> {
        match self
            .call(Body::ListHubTerminals(ListHubTerminals {
                host_id: host_id.map(|id| id.to_string()),
            }))
            .await?
        {
            Body::HubTerminalList(list) => list
                .terminals
                .iter()
                .map(wire::terminal_from_wire)
                .collect(),
            other => anyhow::bail!("unexpected Hub reply: {other:?}"),
        }
    }

    pub async fn focus_terminal(&mut self, target: HubTerminalTarget) -> Result<()> {
        match self
            .call(Body::HubFocusTerminal(wire::focus_terminal_to_wire(target)))
            .await?
        {
            Body::HubActionResult(res) if res.ok => Ok(()),
            Body::HubActionResult(res) => anyhow::bail!(
                "{}: {}",
                res.error_code.unwrap_or_else(|| "ActionFailed".into()),
                res.error_message.unwrap_or_default()
            ),
            other => anyhow::bail!("unexpected Hub reply: {other:?}"),
        }
    }

    pub async fn subscribe_events(
        mut self,
        topics: Vec<HubTopic>,
        replay_initial: bool,
    ) -> Result<(Vec<HubEvent>, HubEventStream)> {
        let body = Body::SubscribeHubEvents(SubscribeHubEvents {
            topics: topics.into_iter().map(|t| t as i32).collect(),
            replay_initial,
        });
        let initial = match self.call(body).await? {
            Body::HubEventBatch(batch) => batch
                .events
                .iter()
                .map(wire::event_from_wire)
                .collect::<Result<Vec<_>>>()?,
            other => anyhow::bail!("unexpected Hub subscribe reply: {other:?}"),
        };
        Ok((
            initial,
            HubEventStream {
                session: self.session,
                reader: self.reader,
            },
        ))
    }

    pub async fn call_service(
        &mut self,
        service_id: &str,
        method: &str,
        payload_json: Vec<u8>,
    ) -> Result<ServiceResponse> {
        let body = Body::CallService(CallService {
            service_id: service_id.to_owned(),
            method: method.to_owned(),
            payload_json,
            host_id: None,
        });
        match self.call(body).await? {
            Body::ServiceResponse(resp) => Ok(resp),
            other => anyhow::bail!("unexpected Hub service reply: {other:?}"),
        }
    }

    pub async fn subscribe_service(
        mut self,
        service_id: &str,
        topics: Vec<String>,
    ) -> Result<HubServiceEventStream> {
        let body = Body::SubscribeService(SubscribeService {
            service_id: service_id.to_owned(),
            topics,
            host_id: None,
            unsubscribe: false,
        });
        match self.call(body).await? {
            Body::ServiceEventBatch(_) => Ok(HubServiceEventStream {
                session: self.session,
                reader: self.reader,
            }),
            other => anyhow::bail!("unexpected Hub service subscribe reply: {other:?}"),
        }
    }

    pub async fn raw_call(&mut self, body: Body) -> Result<Body> {
        self.call(body).await
    }

    async fn call(&mut self, body: Body) -> Result<Body> {
        let id = format!("hub-req-{}", self.next_id);
        self.next_id += 1;
        let envelope = self.session.envelope(Some(id.clone()), body);
        timeout(COMMAND_TIMEOUT, self.writer.envelope(&envelope))
            .await
            .context("Hub request write timed out")??;
        let reply = timeout(COMMAND_TIMEOUT, self.reader.next_envelope())
            .await
            .context("Hub reply read timed out")??
            .context("Hub closed connection before replying")?;
        self.session.validate_scope(&reply)?;
        if reply.request_id.as_deref() != Some(id.as_str()) {
            anyhow::bail!("Hub reply request_id mismatch");
        }
        match reply.body.context("missing Hub reply body")? {
            Body::Error(err) => Err(ProtocolFault::from_wire(&err).into()),
            other => Ok(other),
        }
    }
}

pub struct HubEventStream {
    session: Session,
    reader: CompioFrameReader<ClientStream>,
}

impl HubEventStream {
    pub async fn next_batch(&mut self) -> Result<Option<Vec<HubEvent>>> {
        let Some(envelope) = self.reader.next_envelope().await? else {
            return Ok(None);
        };
        self.session.validate_scope(&envelope)?;
        match envelope.body.context("missing HubEventBatch body")? {
            Body::HubEventBatch(batch) => batch
                .events
                .iter()
                .map(wire::event_from_wire)
                .collect::<Result<Vec<_>>>()
                .map(Some),
            Body::Error(err) => Err(ProtocolFault::from_wire(&err).into()),
            other => anyhow::bail!("unexpected Hub stream frame: {other:?}"),
        }
    }
}

pub struct HubServiceEventStream {
    session: Session,
    reader: CompioFrameReader<ClientStream>,
}

impl HubServiceEventStream {
    pub async fn next_event(&mut self) -> Result<Option<HubServiceEvent>> {
        let Some(envelope) = self.reader.next_envelope().await? else {
            return Ok(None);
        };
        self.session.validate_scope(&envelope)?;
        match envelope.body.context("missing Hub service event body")? {
            Body::ServiceEventBatch(batch) => Ok(Some(HubServiceEvent::Events(batch))),
            Body::ServiceProviderChanged(changed) => {
                Ok(Some(HubServiceEvent::ProviderChanged(changed)))
            }
            Body::Error(err) => Err(ProtocolFault::from_wire(&err).into()),
            other => anyhow::bail!("unexpected Hub service stream frame: {other:?}"),
        }
    }
}
