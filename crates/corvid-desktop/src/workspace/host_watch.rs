use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use corvid_async::oneshot;
use corvid_client::{ControlEndpoint, daemon_missing, runtime_path};
use uuid::Uuid;

use crate::connection::inventory_runtime::{self, timeout};
use crate::terminal::session::Inventory;

use super::Destination;
use crate::connection::daemon_prompt::has_fault;

pub(super) struct DiscoveredHost {
    pub(super) host_id: Uuid,
    pub(super) epoch: Option<Uuid>,
    pub(super) endpoint: ControlEndpoint,
    pub(super) inventory: Arc<Inventory>,
}

pub(super) fn lookup(
    destination: Destination,
    known: Option<(ControlEndpoint, String)>,
) -> Result<oneshot::Receiver<Result<DiscoveredHost, &'static str>>> {
    let (mut send, receive) = oneshot::channel();
    inventory_runtime::start("corvid-desktop-host-lookup", move || async move {
        let lookup = timeout(Duration::from_secs(30), read_inventory(destination, known));
        corvid_async::select! {
            _ = send.closed() => {}
            result = lookup => {
                let result = match result {
                    Ok(result) => result.map_err(|error| lookup_status(&error)),
                    Err(_) => Err("Lookup timed out"),
                };
                let _ = send.send(result);
            }
        }
    })?;
    Ok(receive)
}

async fn read_inventory(
    destination: Destination,
    known: Option<(ControlEndpoint, String)>,
) -> Result<DiscoveredHost> {
    let (endpoint, host) = if let Some((endpoint, host)) = known {
        (endpoint, Some(host))
    } else if let Some(remote) = destination.remote() {
        let platform = remote.probe_platform().await?;
        let daemon = remote.probe_daemon(platform).await?.ok_or_else(|| {
            corvid_protocol::ProtocolFault::new("RelayUnavailable", DAEMON_NOT_INSTALLED)
        })?;
        (remote.with_daemon(platform, daemon).endpoint(), None)
    } else {
        (ControlEndpoint::Local(runtime_path(None)?), None)
    };
    let state = endpoint.current_snapshot(host.as_deref()).await?;
    let host_id = Uuid::parse_str(&state.session().host_id).context("invalid host_id")?;
    let epoch = Uuid::parse_str(&state.session().server_epoch).ok();
    Ok(DiscoveredHost {
        host_id,
        epoch,
        endpoint,
        inventory: Arc::new(Inventory::read(&state)),
    })
}

pub(super) const DAEMON_NOT_RUNNING: &str = "Corvid daemon is not running";
pub(super) const DAEMON_NOT_INSTALLED: &str = "Corvid is not installed";

fn lookup_status(error: &anyhow::Error) -> &'static str {
    if has_fault(error, "HostKeyRequired") || has_fault(error, "AuthenticationRequired") {
        "SSH authentication needs attention"
    } else if has_fault(error, "HostMismatch") {
        "Machine identity changed"
    } else if has_fault(error, "RelayUnavailable") {
        DAEMON_NOT_INSTALLED
    } else if has_fault(error, "DaemonUnavailable") || daemon_missing(error) {
        DAEMON_NOT_RUNNING
    } else {
        "Could not load workspaces"
    }
}
