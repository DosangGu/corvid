pub mod client;
pub mod dto;
pub mod extract;
pub mod service;
pub mod state;
mod transport;
pub mod wire;

pub use client::{HubClient, HubEventStream, HubServiceEventStream};
pub use corvid_protocol::wire::ProgramResumeInfo;
pub use extract::{HostSnapshot, extract_host_snapshot, extract_host_snapshot_from_entities};
pub use service::{
    HubActionHandler, HubHandle, HubServer, HubServiceBridge, HubServiceEvent, HubServiceFuture,
    HubServiceRecvFuture, HubServiceStream, MAX_HUB_EVENTS_PER_BATCH, SubscriberEvent,
    UnavailableActions,
};
pub use state::{
    HostConnectionState, HostRecord, HubEvent, HubState, HubTerminalKey, HubTerminalRecord,
    HubTerminalTarget, MAX_HOSTS, MAX_TERMINALS_PER_HOST,
};
