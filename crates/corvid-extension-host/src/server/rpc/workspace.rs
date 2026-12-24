use std::collections::BTreeSet;
use std::sync::Arc;

use corvid_protocol::ProtocolFault;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    WorkspaceGitQueryRequest, WorkspaceListDirRequest, WorkspaceReadFileRequest,
};
use uuid::Uuid;

use crate::permissions::PluginPermission;
use crate::server::{ExtensionHostMediator, ExtensionServerHandle};

use super::RpcContext;

pub(super) fn resolve_effective_host(
    handle: &ExtensionServerHandle,
    requested_host: Option<Uuid>,
    workspace_id: Option<&str>,
) -> Result<Option<Uuid>, ProtocolFault> {
    let known_host = match workspace_id {
        Some(ws) => {
            let mediator = {
                let inner = handle.inner.lock().unwrap();
                Arc::clone(&inner.mediator)
            };
            mediator.workspace_host(ws)
        }
        None => None,
    };
    if let (Some(requested), Some(known)) = (requested_host, known_host)
        && requested != known
    {
        return Err(ProtocolFault::new(
            "HostMismatch",
            &format!(
                "workspace '{}' belongs to host '{}', not '{}'",
                workspace_id.unwrap_or_default(),
                known,
                requested
            ),
        ));
    }
    Ok(requested_host.or(known_host))
}

fn resolve_workspace_mediator(
    handle: &ExtensionServerHandle,
    plugin_id: &str,
    granted: &BTreeSet<PluginPermission>,
    permission: PluginPermission,
    workspace_id: &str,
    requested_host_id: Option<&str>,
) -> Result<Arc<dyn ExtensionHostMediator>, ProtocolFault> {
    if !granted.contains(&permission) {
        return Err(ProtocolFault::new(
            "PermissionDenied",
            &format!("session was not granted {} permission", permission.as_str()),
        ));
    }
    let workspace_uuid = Uuid::parse_str(workspace_id)
        .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid workspace_id"))?;
    let requested_host = requested_host_id
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid host_id"))?;
    let mediator = {
        let inner = handle.inner.lock().unwrap();
        Arc::clone(&inner.mediator)
    };
    let known_host = mediator.workspace_host(workspace_id);
    if let (Some(requested), Some(known)) = (requested_host, known_host)
        && requested != known
    {
        return Err(ProtocolFault::new(
            "HostMismatch",
            &format!("workspace '{workspace_id}' belongs to host '{known}', not '{requested}'"),
        ));
    }
    let effective_host = requested_host.or(known_host);
    let inner = handle.inner.lock().unwrap();
    inner
        .registry
        .authorize_target(plugin_id, permission, effective_host, Some(workspace_uuid))?;
    Ok(mediator)
}

pub(super) fn read_file(ctx: &RpcContext<'_>, req: WorkspaceReadFileRequest) -> Option<Body> {
    let mediator = match resolve_workspace_mediator(
        ctx.handle,
        ctx.plugin_id,
        ctx.granted,
        PluginPermission::ReadWorkspaceFiles,
        &req.workspace_id,
        req.host_id.as_deref(),
    ) {
        Ok(mediator) => mediator,
        Err(fault) => return Some(Body::Error(fault.into_wire())),
    };
    ctx.spawn_bg("corvid-workspace-mediator", move || {
        mediator
            .workspace_read_file(req)
            .map(Body::WorkspaceReadFileResponse)
    })
}

pub(super) fn list_dir(ctx: &RpcContext<'_>, req: WorkspaceListDirRequest) -> Option<Body> {
    let mediator = match resolve_workspace_mediator(
        ctx.handle,
        ctx.plugin_id,
        ctx.granted,
        PluginPermission::ReadWorkspaceFiles,
        &req.workspace_id,
        req.host_id.as_deref(),
    ) {
        Ok(mediator) => mediator,
        Err(fault) => return Some(Body::Error(fault.into_wire())),
    };
    ctx.spawn_bg("corvid-workspace-mediator", move || {
        mediator
            .workspace_list_dir(req)
            .map(Body::WorkspaceListDirResponse)
    })
}

pub(super) fn git_query(ctx: &RpcContext<'_>, req: WorkspaceGitQueryRequest) -> Option<Body> {
    let mediator = match resolve_workspace_mediator(
        ctx.handle,
        ctx.plugin_id,
        ctx.granted,
        PluginPermission::ReadWorkspaceGit,
        &req.workspace_id,
        req.host_id.as_deref(),
    ) {
        Ok(mediator) => mediator,
        Err(fault) => return Some(Body::Error(fault.into_wire())),
    };
    ctx.spawn_bg("corvid-workspace-mediator", move || {
        mediator
            .workspace_git_query(req)
            .map(Body::WorkspaceGitQueryResponse)
    })
}
