use std::sync::Arc;

use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    PluginHttpRequest, PluginStorageDelete, PluginStorageGet, PluginStorageResult, PluginStorageSet,
};

use crate::permissions::PluginPermission;
use crate::server::http_proxy::execute_http_proxy;
use crate::storage::PluginStorageStore;

use super::{RpcContext, RpcResult, err_body, fault_body};

fn authorize_storage(
    ctx: &RpcContext<'_>,
    req_plugin_id: &str,
) -> RpcResult<Arc<PluginStorageStore>> {
    ctx.require_permission(
        PluginPermission::StoragePrivate,
        "session was not granted storage.private permission",
    )?;
    if req_plugin_id != ctx.plugin_id {
        return Err(err_body("InvalidArgument", "plugin_id mismatch"));
    }
    let pid = ctx.plugin_id.to_owned();
    let allowed = ctx.handle.with_state(move |inner| {
        inner
            .registry
            .has_permission(&pid, PluginPermission::StoragePrivate)
    });
    if !allowed {
        return Err(err_body(
            "PermissionDenied",
            "plugin lacks storage.private permission",
        ));
    }
    Ok(Arc::clone(&ctx.handle.storage))
}

pub(super) fn storage_get(ctx: &RpcContext<'_>, req: PluginStorageGet) -> Option<Body> {
    let storage = match authorize_storage(ctx, &req.plugin_id) {
        Ok(storage) => storage,
        Err(body) => return Some(*body),
    };
    let plugin_id_owned = ctx.plugin_id.to_owned();
    ctx.spawn_bg("corvid-plugin-storage", move || {
        match storage.get(&plugin_id_owned, &req.key) {
            Ok(value) => Ok(Body::PluginStorageResult(PluginStorageResult {
                found: value.is_some(),
                value,
            })),
            Err(fault) => Err(fault),
        }
    })
}

pub(super) fn storage_set(ctx: &RpcContext<'_>, req: PluginStorageSet) -> Option<Body> {
    let storage = match authorize_storage(ctx, &req.plugin_id) {
        Ok(storage) => storage,
        Err(body) => return Some(*body),
    };
    let plugin_id_owned = ctx.plugin_id.to_owned();
    ctx.spawn_bg("corvid-plugin-storage", move || {
        storage.set(&plugin_id_owned, &req.key, &req.value)?;
        Ok(Body::PluginStorageResult(PluginStorageResult {
            found: true,
            value: None,
        }))
    })
}

pub(super) fn storage_delete(ctx: &RpcContext<'_>, req: PluginStorageDelete) -> Option<Body> {
    let storage = match authorize_storage(ctx, &req.plugin_id) {
        Ok(storage) => storage,
        Err(body) => return Some(*body),
    };
    let plugin_id_owned = ctx.plugin_id.to_owned();
    ctx.spawn_bg("corvid-plugin-storage", move || {
        let found = storage.delete(&plugin_id_owned, &req.key)?;
        Ok(Body::PluginStorageResult(PluginStorageResult {
            found,
            value: None,
        }))
    })
}

pub(super) fn http_request(ctx: &RpcContext<'_>, req: PluginHttpRequest) -> Option<Body> {
    if let Err(body) = ctx.require_permission(
        PluginPermission::NetHttp,
        "session was not granted net.http permission",
    ) {
        return Some(*body);
    }
    if req.plugin_id != ctx.plugin_id {
        return Some(fault_body("InvalidArgument", "plugin_id mismatch"));
    }
    let pid = ctx.plugin_id.to_owned();
    let allowed_domains = ctx.handle.with_state(move |inner| {
        if !inner
            .registry
            .has_permission(&pid, PluginPermission::NetHttp)
        {
            return None;
        }
        Some(
            inner
                .registry
                .plugins()
                .iter()
                .find(|p| p.manifest.id == pid)
                .map(|p| p.manifest.sandbox.allow_http_domains.clone())
                .unwrap_or_default(),
        )
    });
    let Some(allowed_domains) = allowed_domains else {
        return Some(fault_body(
            "PermissionDenied",
            "plugin lacks net.http permission",
        ));
    };
    ctx.spawn_bg("corvid-http-proxy", move || {
        execute_http_proxy(&req, &allowed_domains).map(Body::PluginHttpResponse)
    })
}
