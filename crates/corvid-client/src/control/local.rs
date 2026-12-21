use std::path::Path;

use anyhow::{Result, bail};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    ClientList, ConnectionStatus, HostInfo, ListClients, ListWorkspaces, Ping, WorkspaceList,
};

use super::ControlEndpoint;

pub async fn host(runtime: &Path) -> Result<HostInfo> {
    ControlEndpoint::Local(runtime.to_owned()).host().await
}

pub async fn ping(runtime: &Path) -> Result<()> {
    match request(runtime, Body::Ping(Ping {}), "ping.v1").await? {
        Body::Pong(_) => Ok(()),
        _ => bail!("unexpected response to Ping"),
    }
}

pub async fn status(runtime: &Path) -> Result<ConnectionStatus> {
    ControlEndpoint::Local(runtime.to_owned()).status().await
}

pub async fn workspaces(runtime: &Path) -> Result<WorkspaceList> {
    match request(runtime, Body::ListWorkspaces(ListWorkspaces {}), "list.v1").await? {
        Body::WorkspaceList(workspaces) => Ok(workspaces),
        _ => bail!("unexpected response to ListWorkspaces"),
    }
}

pub async fn clients(runtime: &Path) -> Result<ClientList> {
    match request(
        runtime,
        Body::ListClients(ListClients {}),
        "list_clients.v1",
    )
    .await?
    {
        Body::ClientList(clients) => Ok(clients),
        _ => bail!("unexpected response to ListClients"),
    }
}

async fn request(runtime: &Path, request: Body, capability: &str) -> Result<Body> {
    ControlEndpoint::Local(runtime.to_owned())
        .request(request, capability)
        .await
}
