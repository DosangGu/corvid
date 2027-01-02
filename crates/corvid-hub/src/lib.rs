#[cfg(feature = "runtime")]
pub mod client;
pub mod dto;
pub mod extract;
#[cfg(feature = "runtime")]
pub mod service;
pub mod state;
#[cfg(feature = "runtime")]
mod transport;
pub mod wire;

#[cfg(feature = "runtime")]
pub use client::{HubClient, HubEventStream, HubServiceEventStream};
pub use corvid_protocol::wire::ProgramResumeInfo;
pub use extract::{HostSnapshot, extract_host_snapshot, extract_host_snapshot_from_entities};
#[cfg(feature = "runtime")]
pub use service::{
    HubActionHandler, HubHandle, HubServer, HubServiceBridge, HubServiceEvent, HubServiceFuture,
    HubServiceRecvFuture, HubServiceStream, MAX_HUB_EVENTS_PER_BATCH, SubscriberEvent,
    UnavailableActions,
};
pub use state::{
    HostConnectionState, HostRecord, HubEvent, HubState, HubTerminalKey, HubTerminalRecord,
    HubTerminalTarget, MAX_HOSTS, MAX_TERMINALS_PER_HOST,
};
