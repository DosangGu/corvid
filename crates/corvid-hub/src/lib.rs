pub mod client;
pub mod extract;
pub mod service;
pub mod state;
mod transport;
pub mod wire;

pub use client::{HubClient, HubEventStream};
pub use corvid_protocol::wire::ProgramResumeInfo;
pub use extract::{HostSnapshot, extract_host_snapshot, extract_host_snapshot_from_entities};
pub use service::{
    HubActionHandler, HubHandle, HubServer, MAX_HUB_EVENTS_PER_BATCH, SubscriberEvent,
    UnavailableActions,
};
pub use state::{
    HostConnectionState, HostRecord, HubAgentKey, HubAgentRecord, HubAttentionKey,
    HubAttentionRecord, HubEvent, HubState, HubTerminalKey, HubTerminalRecord,
    MAX_ATTENTION_PER_HOST, MAX_HOSTS, MAX_RUNS_PER_HOST, MAX_TERMINALS_PER_HOST,
};
