use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use compio::runtime::spawn;
use compio::time::timeout;
use corvid_hub::{
    HubActionHandler, HubHandle, MAX_HUB_EVENTS_PER_BATCH, SubscriberEvent, wire as hub_wire,
};

use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    HubActionResult, HubAttentionList, HubEventBatch, HubHostList, HubTerminalList, HubTopic,
    PluginLaunchTarget as WirePluginLaunchTarget, PluginStorageResult, Pong, ServiceCallRequest,
    ServiceEventBatch, ServiceEventItem, ServiceProviderChanged, ServiceRegistered,
    SessionRestoreMode,
};
use corvid_protocol::{
    COMMAND_TIMEOUT, CompioFrameWriter, MAX_SERVICE_PAYLOAD_BYTES, MAX_SERVICE_TOPICS_PER_SUB,
    MAX_SERVICES_PER_PLUGIN, ProtocolFault, Session, valid_launch_plugin_pane,
    valid_register_plugin_commands, valid_service_id, valid_service_method, valid_service_topic,
};
use uuid::Uuid;

use crate::host::CommandEntryState;
use crate::permissions::PluginPermission;
use crate::server::http_proxy::execute_http_proxy;

use super::{
    ExtensionHostEvent, ExtensionHostMediator, ExtensionServerHandle,
    MAX_PENDING_SERVICE_CALLS_PER_PEER, MAX_SUBSCRIBERS_PER_SERVICE, OutboundCommand,
    PendingServiceCall, PluginLaunchTarget, PluginNotificationDismissRequest,
    PluginNotificationFocus, PluginNotificationRequest, PluginPaneLaunchState, ReplyCommand,
    ServiceSubscription, SessionRestoreRequest,
};

#[expect(clippy::too_many_arguments)]
pub(super) async fn handle_rpc(
    handle: &ExtensionServerHandle,
    cmd_tx: &async_channel::Sender<OutboundCommand>,
    reply_tx: &async_channel::Sender<ReplyCommand>,
    hub_sub: &mut Option<(
        HubHandle,
        Arc<std::sync::atomic::AtomicU64>,
        corvid_async::task::JoinHandle<()>,
    )>,
    plugin_id: &str,
    generation: Uuid,
    peer_pid: Option<u32>,
    granted: &BTreeSet<PluginPermission>,
    request_id: Option<String>,
    body: Body,
) -> Option<Body> {
    match body {
        Body::Ping(_) => Some(Body::Pong(Pong {})),
        Body::FocusDesktopTarget(focus) => {
            if !granted.contains(&PluginPermission::ActionFocus) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted action.focus permission",
                    )
                    .into_wire(),
                ));
            }
            let Ok(host_id) = Uuid::parse_str(&focus.host_id) else {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "invalid host_id").into_wire(),
                ));
            };
            let Ok(remote_epoch) = Uuid::parse_str(&focus.remote_epoch) else {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "invalid remote_epoch").into_wire(),
                ));
            };
            let terminal_id = match focus.terminal_id.as_deref() {
                Some(raw) => match Uuid::parse_str(raw) {
                    Ok(id) => Some(id),
                    Err(_) => {
                        return Some(Body::Error(
                            ProtocolFault::new("InvalidArgument", "invalid terminal_id")
                                .into_wire(),
                        ));
                    }
                },
                None => None,
            };
            let pane_id = match focus.pane_id.as_deref() {
                Some(raw) => match Uuid::parse_str(raw) {
                    Ok(id) => Some(id),
                    Err(_) => {
                        return Some(Body::Error(
                            ProtocolFault::new("InvalidArgument", "invalid pane_id").into_wire(),
                        ));
                    }
                },
                None => None,
            };
            if terminal_id.is_none() && pane_id.is_none() {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "missing terminal_id or pane_id")
                        .into_wire(),
                ));
            }
            let inner = handle.inner.lock().unwrap();
            if let Err(err) = inner.registry.authorize_focus(plugin_id) {
                return Some(Body::Error(
                    ProtocolFault::new("PermissionDenied", &err.to_string()).into_wire(),
                ));
            }
            let _ = inner
                .events_tx
                .try_send(ExtensionHostEvent::FocusRequested {
                    plugin_id: plugin_id.to_owned(),
                    host_id,
                    remote_epoch,
                    terminal_id,
                    pane_id,
                    peer_pid,
                });
            Some(Body::Pong(Pong {}))
        }
        Body::PluginStorageGet(req) => {
            if !granted.contains(&PluginPermission::StoragePrivate) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted storage.private permission",
                    )
                    .into_wire(),
                ));
            }
            if req.plugin_id != plugin_id {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "plugin_id mismatch").into_wire(),
                ));
            }
            let storage = {
                let inner = handle.inner.lock().unwrap();
                if !inner
                    .registry
                    .has_permission(plugin_id, PluginPermission::StoragePrivate)
                {
                    return Some(Body::Error(
                        ProtocolFault::new(
                            "PermissionDenied",
                            "plugin lacks storage.private permission",
                        )
                        .into_wire(),
                    ));
                }
                Arc::clone(&inner.storage)
            };
            let plugin_id_owned = plugin_id.to_owned();
            spawn_async_rpc(
                handle,
                plugin_id,
                reply_tx,
                request_id,
                "corvid-plugin-storage",
                move || match storage.get(&plugin_id_owned, &req.key) {
                    Ok(value) => Ok(Body::PluginStorageResult(PluginStorageResult {
                        found: value.is_some(),
                        value,
                    })),
                    Err(fault) => Err(fault),
                },
            )
        }
        Body::PluginStorageSet(req) => {
            if !granted.contains(&PluginPermission::StoragePrivate) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted storage.private permission",
                    )
                    .into_wire(),
                ));
            }
            if req.plugin_id != plugin_id {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "plugin_id mismatch").into_wire(),
                ));
            }
            let storage = {
                let inner = handle.inner.lock().unwrap();
                if !inner
                    .registry
                    .has_permission(plugin_id, PluginPermission::StoragePrivate)
                {
                    return Some(Body::Error(
                        ProtocolFault::new(
                            "PermissionDenied",
                            "plugin lacks storage.private permission",
                        )
                        .into_wire(),
                    ));
                }
                Arc::clone(&inner.storage)
            };
            let plugin_id_owned = plugin_id.to_owned();
            spawn_async_rpc(
                handle,
                plugin_id,
                reply_tx,
                request_id,
                "corvid-plugin-storage",
                move || {
                    storage.set(&plugin_id_owned, &req.key, &req.value)?;
                    Ok(Body::PluginStorageResult(PluginStorageResult {
                        found: true,
                        value: None,
                    }))
                },
            )
        }
        Body::PluginStorageDelete(req) => {
            if !granted.contains(&PluginPermission::StoragePrivate) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted storage.private permission",
                    )
                    .into_wire(),
                ));
            }
            if req.plugin_id != plugin_id {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "plugin_id mismatch").into_wire(),
                ));
            }
            let storage = {
                let inner = handle.inner.lock().unwrap();
                if !inner
                    .registry
                    .has_permission(plugin_id, PluginPermission::StoragePrivate)
                {
                    return Some(Body::Error(
                        ProtocolFault::new(
                            "PermissionDenied",
                            "plugin lacks storage.private permission",
                        )
                        .into_wire(),
                    ));
                }
                Arc::clone(&inner.storage)
            };
            let plugin_id_owned = plugin_id.to_owned();
            spawn_async_rpc(
                handle,
                plugin_id,
                reply_tx,
                request_id,
                "corvid-plugin-storage",
                move || {
                    let found = storage.delete(&plugin_id_owned, &req.key)?;
                    Ok(Body::PluginStorageResult(PluginStorageResult {
                        found,
                        value: None,
                    }))
                },
            )
        }
        Body::PluginHttpRequest(req) => {
            if !granted.contains(&PluginPermission::NetHttp) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted net.http permission",
                    )
                    .into_wire(),
                ));
            }
            if req.plugin_id != plugin_id {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "plugin_id mismatch").into_wire(),
                ));
            }
            let allowed_domains = {
                let inner = handle.inner.lock().unwrap();
                if !inner
                    .registry
                    .has_permission(plugin_id, PluginPermission::NetHttp)
                {
                    return Some(Body::Error(
                        ProtocolFault::new("PermissionDenied", "plugin lacks net.http permission")
                            .into_wire(),
                    ));
                }
                inner
                    .registry
                    .plugins()
                    .iter()
                    .find(|p| p.manifest.id == plugin_id)
                    .map(|p| p.manifest.sandbox.allow_http_domains.clone())
                    .unwrap_or_default()
            };
            spawn_async_rpc(
                handle,
                plugin_id,
                reply_tx,
                request_id,
                "corvid-http-proxy",
                move || execute_http_proxy(&req, &allowed_domains).map(Body::PluginHttpResponse),
            )
        }
        Body::WorkspaceReadFileRequest(req) => {
            let Some(mediator) = authorize_mediator(
                handle,
                plugin_id,
                granted,
                PluginPermission::ReadWorkspaceFiles,
                "read.workspace_files",
            ) else {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "plugin lacks read.workspace_files permission",
                    )
                    .into_wire(),
                ));
            };
            spawn_async_rpc(
                handle,
                plugin_id,
                reply_tx,
                request_id,
                "corvid-workspace-mediator",
                move || {
                    mediator
                        .workspace_read_file(req)
                        .map(Body::WorkspaceReadFileResponse)
                },
            )
        }
        Body::WorkspaceListDirRequest(req) => {
            let Some(mediator) = authorize_mediator(
                handle,
                plugin_id,
                granted,
                PluginPermission::ReadWorkspaceFiles,
                "read.workspace_files",
            ) else {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "plugin lacks read.workspace_files permission",
                    )
                    .into_wire(),
                ));
            };
            spawn_async_rpc(
                handle,
                plugin_id,
                reply_tx,
                request_id,
                "corvid-workspace-mediator",
                move || {
                    mediator
                        .workspace_list_dir(req)
                        .map(Body::WorkspaceListDirResponse)
                },
            )
        }
        Body::WorkspaceGitQueryRequest(req) => {
            let Some(mediator) = authorize_mediator(
                handle,
                plugin_id,
                granted,
                PluginPermission::ReadWorkspaceGit,
                "read.workspace_git",
            ) else {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "plugin lacks read.workspace_git permission",
                    )
                    .into_wire(),
                ));
            };
            spawn_async_rpc(
                handle,
                plugin_id,
                reply_tx,
                request_id,
                "corvid-workspace-mediator",
                move || {
                    mediator
                        .workspace_git_query(req)
                        .map(Body::WorkspaceGitQueryResponse)
                },
            )
        }
        Body::ScmPrQueryRequest(req) => {
            let is_write = req.op == "review_comment";
            // `scm.pr.write` is granted at plugin install/enable time; `req.confirmed`
            // is a plugin-side safety latch rather than an interactive host UI prompt.
            if is_write && !req.confirmed {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "scm.pr write operation requires explicit confirmation",
                    )
                    .into_wire(),
                ));
            }
            let (perm, perm_name) = if is_write {
                (PluginPermission::ScmPrWrite, "scm.pr.write")
            } else {
                (PluginPermission::ScmPrRead, "scm.pr.read")
            };
            let Some(mediator) = authorize_mediator(handle, plugin_id, granted, perm, perm_name)
            else {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        &format!("plugin lacks {perm_name} permission"),
                    )
                    .into_wire(),
                ));
            };
            spawn_async_rpc(
                handle,
                plugin_id,
                reply_tx,
                request_id,
                "corvid-workspace-mediator",
                move || mediator.scm_pr_query(req).map(Body::ScmPrQueryResponse),
            )
        }
        Body::RegisterService(reg) => {
            if !granted.contains(&PluginPermission::ServiceProvide) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted service.provide permission",
                    )
                    .into_wire(),
                ));
            }
            if reg.plugin_id != plugin_id
                || reg.service_ids.is_empty()
                || reg.service_ids.len() > MAX_SERVICES_PER_PLUGIN
            {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "invalid service registration")
                        .into_wire(),
                ));
            }
            let mut unique_services = BTreeSet::new();
            for svc in &reg.service_ids {
                if !valid_service_id(svc) || !unique_services.insert(svc.clone()) {
                    return Some(Body::Error(
                        ProtocolFault::new(
                            "InvalidArgument",
                            &format!("invalid or duplicate service_id '{svc}'"),
                        )
                        .into_wire(),
                    ));
                }
            }
            let (registered, outbound): (
                Vec<String>,
                Vec<(async_channel::Sender<OutboundCommand>, OutboundCommand)>,
            ) = {
                let mut inner = handle.inner.lock().unwrap();
                for svc in &unique_services {
                    if !inner.registry.can_provide_service(plugin_id, svc) {
                        return Some(Body::Error(
                            ProtocolFault::new(
                                "PermissionDenied",
                                &format!(
                                    "plugin '{plugin_id}' is not authorized to provide '{svc}'"
                                ),
                            )
                            .into_wire(),
                        ));
                    }
                    if let Some((owner_id, owner_gen)) = inner.service_providers.get(svc)
                        && (*owner_id != plugin_id || *owner_gen != generation)
                        && inner
                            .peers
                            .get(owner_id)
                            .is_some_and(|p| p.generation == *owner_gen && !p.tx.is_closed())
                    {
                        return Some(Body::Error(
                            ProtocolFault::new(
                                "ServiceConflict",
                                &format!("service '{svc}' is already provided by '{owner_id}'"),
                            )
                            .into_wire(),
                        ));
                    }
                }
                let mut registered = Vec::with_capacity(unique_services.len());
                let mut outbound = Vec::new();
                for svc in unique_services {
                    inner
                        .service_providers
                        .insert(svc.clone(), (plugin_id.to_owned(), generation));
                    registered.push(svc.clone());
                    if let Some(subs) = inner.service_subscriptions.get(&svc) {
                        for sub in subs {
                            if sub.plugin_id == plugin_id && sub.generation == generation {
                                continue;
                            }
                            if let Some(peer) = inner.peers.get(&sub.plugin_id)
                                && peer.generation == sub.generation
                                && !peer.tx.is_closed()
                            {
                                outbound.push((
                                    peer.tx.clone(),
                                    OutboundCommand::ServiceProviderChanged(
                                        ServiceProviderChanged {
                                            service_id: svc.clone(),
                                            available: true,
                                            provider_plugin_id: Some(plugin_id.to_owned()),
                                        },
                                    ),
                                ));
                            }
                        }
                    }
                }
                (registered, outbound)
            };
            for (tx, cmd) in outbound {
                let _ = tx.try_send(cmd);
            }
            Some(Body::ServiceRegistered(ServiceRegistered {
                plugin_id: plugin_id.to_owned(),
                registered_service_ids: registered,
            }))
        }
        Body::CallService(call) => {
            if !granted.contains(&PluginPermission::ServiceConsume) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted service.consume permission",
                    )
                    .into_wire(),
                ));
            }
            if !valid_service_id(&call.service_id)
                || !valid_service_method(&call.method)
                || call.payload_json.len() > MAX_SERVICE_PAYLOAD_BYTES
            {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "invalid service call arguments")
                        .into_wire(),
                ));
            }
            let call_id = Uuid::new_v4().to_string();
            let (provider_tx, req) = {
                let mut inner = handle.inner.lock().unwrap();
                if !inner
                    .registry
                    .can_consume_service(plugin_id, &call.service_id)
                {
                    return Some(Body::Error(
                        ProtocolFault::new(
                            "PermissionDenied",
                            &format!(
                                "plugin '{plugin_id}' is not authorized to consume '{}'",
                                call.service_id
                            ),
                        )
                        .into_wire(),
                    ));
                }
                let in_flight = inner
                    .pending_service_calls
                    .values()
                    .filter(|c| {
                        c.caller_plugin_id == plugin_id && c.caller_generation == generation
                    })
                    .count();
                if in_flight >= MAX_PENDING_SERVICE_CALLS_PER_PEER {
                    return Some(Body::Error(
                        ProtocolFault::new(
                            "ResourceExhausted",
                            "too many concurrent service calls in flight",
                        )
                        .into_wire(),
                    ));
                }
                let Some((provider_id, provider_gen)) =
                    inner.service_providers.get(&call.service_id).cloned()
                else {
                    return Some(Body::Error(
                        ProtocolFault::new(
                            "ServiceUnavailable",
                            &format!("service '{}' has no active provider", call.service_id),
                        )
                        .into_wire(),
                    ));
                };
                let Some(provider_tx) = inner
                    .peers
                    .get(&provider_id)
                    .filter(|p| p.generation == provider_gen && !p.tx.is_closed())
                    .map(|p| p.tx.clone())
                else {
                    return Some(Body::Error(
                        ProtocolFault::new(
                            "ServiceUnavailable",
                            &format!("provider for '{}' is not connected", call.service_id),
                        )
                        .into_wire(),
                    ));
                };
                inner.pending_service_calls.insert(
                    call_id.clone(),
                    PendingServiceCall {
                        caller_plugin_id: plugin_id.to_owned(),
                        caller_generation: generation,
                        caller_request_id: request_id,
                        provider_plugin_id: provider_id,
                        provider_generation: provider_gen,
                    },
                );
                let req = ServiceCallRequest {
                    call_id: call_id.clone(),
                    caller_plugin_id: plugin_id.to_owned(),
                    service_id: call.service_id,
                    method: call.method,
                    payload_json: call.payload_json,
                };
                (provider_tx, req)
            };
            if provider_tx
                .try_send(OutboundCommand::ServiceCall(req))
                .is_err()
            {
                let mut inner = handle.inner.lock().unwrap();
                inner.pending_service_calls.remove(&call_id);
                return Some(Body::Error(
                    ProtocolFault::new(
                        "ResourceExhausted",
                        "service provider outbound queue is full",
                    )
                    .into_wire(),
                ));
            }
            let timeout_handle = handle.clone();
            spawn(async move {
                compio::time::sleep(COMMAND_TIMEOUT).await;
                timeout_handle.expire_service_call(&call_id);
            })
            .detach();
            None
        }
        Body::SubscribeService(sub) => {
            if !granted.contains(&PluginPermission::ServiceConsume) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted service.consume permission",
                    )
                    .into_wire(),
                ));
            }
            if !valid_service_id(&sub.service_id)
                || sub.topics.len() > MAX_SERVICE_TOPICS_PER_SUB
                || sub.topics.iter().any(|t| !valid_service_topic(t))
            {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "invalid service subscription")
                        .into_wire(),
                ));
            }
            let outbound = {
                let mut inner = handle.inner.lock().unwrap();
                if !inner
                    .registry
                    .can_consume_service(plugin_id, &sub.service_id)
                {
                    return Some(Body::Error(
                        ProtocolFault::new(
                            "PermissionDenied",
                            &format!(
                                "plugin '{plugin_id}' is not authorized to subscribe to '{}'",
                                sub.service_id
                            ),
                        )
                        .into_wire(),
                    ));
                }
                let topics: BTreeSet<String> = sub.topics.into_iter().collect();
                let active_provider =
                    inner
                        .service_providers
                        .get(&sub.service_id)
                        .and_then(|(prov_id, prov_gen)| {
                            inner
                                .peers
                                .get(prov_id)
                                .filter(|p| p.generation == *prov_gen && !p.tx.is_closed())
                                .map(|_| prov_id.clone())
                        });
                let subs = inner
                    .service_subscriptions
                    .entry(sub.service_id.clone())
                    .or_default();
                if let Some(existing) = subs
                    .iter_mut()
                    .find(|s| s.plugin_id == plugin_id && s.generation == generation)
                {
                    existing.topics = topics;
                } else {
                    if subs.len() >= MAX_SUBSCRIBERS_PER_SERVICE {
                        return Some(Body::Error(
                            ProtocolFault::new(
                                "ResourceExhausted",
                                "service subscriber limit reached",
                            )
                            .into_wire(),
                        ));
                    }
                    subs.push(ServiceSubscription {
                        plugin_id: plugin_id.to_owned(),
                        generation,
                        topics,
                    });
                }
                active_provider.and_then(|prov_id| {
                    inner
                        .peers
                        .get(plugin_id)
                        .filter(|p| p.generation == generation && !p.tx.is_closed())
                        .map(|peer| {
                            (
                                peer.tx.clone(),
                                OutboundCommand::ServiceProviderChanged(ServiceProviderChanged {
                                    service_id: sub.service_id,
                                    available: true,
                                    provider_plugin_id: Some(prov_id),
                                }),
                            )
                        })
                })
            };
            if let Some((tx, cmd)) = outbound {
                let _ = tx.try_send(cmd);
            }
            Some(Body::Pong(Pong {}))
        }
        Body::PublishServiceEvent(ev) => {
            if !granted.contains(&PluginPermission::ServiceProvide) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted service.provide permission",
                    )
                    .into_wire(),
                ));
            }
            if !valid_service_id(&ev.service_id)
                || !valid_service_topic(&ev.topic)
                || ev.payload_json.len() > MAX_SERVICE_PAYLOAD_BYTES
            {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "invalid service event payload")
                        .into_wire(),
                ));
            }
            let (batch, targets): (
                ServiceEventBatch,
                Vec<async_channel::Sender<OutboundCommand>>,
            ) = {
                let mut inner = handle.inner.lock().unwrap();
                let is_owner = inner.service_providers.get(&ev.service_id).is_some_and(
                    |(owner_id, owner_gen)| owner_id == plugin_id && *owner_gen == generation,
                );
                if !is_owner {
                    return Some(Body::Error(
                        ProtocolFault::new(
                            "PermissionDenied",
                            &format!(
                                "plugin '{plugin_id}' is not the registered provider for '{}'",
                                ev.service_id
                            ),
                        )
                        .into_wire(),
                    ));
                }
                inner.service_event_seq = inner.service_event_seq.saturating_add(1);
                let seq = inner.service_event_seq;
                let batch = ServiceEventBatch {
                    events: vec![ServiceEventItem {
                        service_id: ev.service_id.clone(),
                        topic: ev.topic.clone(),
                        payload_json: ev.payload_json,
                        sequence: seq,
                    }],
                };
                let targets = inner
                    .service_subscriptions
                    .get(&ev.service_id)
                    .map(|subs| {
                        subs.iter()
                            .filter(|s| s.topics.is_empty() || s.topics.contains(&ev.topic))
                            .filter_map(|s| {
                                inner
                                    .peers
                                    .get(&s.plugin_id)
                                    .filter(|p| p.generation == s.generation && !p.tx.is_closed())
                                    .map(|p| p.tx.clone())
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                (batch, targets)
            };
            for tx in targets {
                let _ = tx.try_send(OutboundCommand::ServiceEvents(batch.clone()));
            }
            Some(Body::Pong(Pong {}))
        }
        Body::RegisterPluginCommands(req) => {
            if !granted.contains(&PluginPermission::UiCommands) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted ui.commands permission",
                    )
                    .into_wire(),
                ));
            }
            if req.plugin_id != plugin_id || !valid_register_plugin_commands(&req) {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "invalid plugin commands payload")
                        .into_wire(),
                ));
            }
            let mut inner = handle.inner.lock().unwrap();
            if !inner
                .registry
                .has_permission(plugin_id, PluginPermission::UiCommands)
            {
                return Some(Body::Error(
                    ProtocolFault::new("PermissionDenied", "plugin lacks ui.commands permission")
                        .into_wire(),
                ));
            }
            let is_current_peer = inner
                .peers
                .get(plugin_id)
                .is_some_and(|peer| peer.generation == generation);
            if !is_current_peer {
                return Some(Body::Error(
                    ProtocolFault::new("Unauthorized", "plugin session is no longer active")
                        .into_wire(),
                ));
            }
            let plugin_name = inner
                .registry
                .plugins()
                .iter()
                .find(|p| p.manifest.id == plugin_id)
                .map(|p| p.manifest.name.clone())
                .unwrap_or_else(|| plugin_id.to_owned());
            let entries: Vec<CommandEntryState> = req
                .commands
                .into_iter()
                .map(|cmd| CommandEntryState {
                    plugin_id: plugin_id.to_owned(),
                    plugin_name: plugin_name.clone(),
                    action_id: cmd.action_id.unwrap_or_else(|| cmd.id.clone()),
                    command_id: cmd.id,
                    title: cmd.title,
                })
                .collect();
            inner
                .dynamic_commands
                .insert(plugin_id.to_owned(), (generation, entries));
            let _ = inner
                .events_tx
                .try_send(ExtensionHostEvent::CommandsUpdated {
                    plugin_id: plugin_id.to_owned(),
                });
            Some(Body::Pong(Pong {}))
        }
        Body::LaunchPluginPane(req) => {
            if !granted.contains(&PluginPermission::ActionLaunchPane) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted action.launch_pane permission",
                    )
                    .into_wire(),
                ));
            }
            if req.plugin_id != plugin_id || !valid_launch_plugin_pane(&req) {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "invalid plugin pane launch payload")
                        .into_wire(),
                ));
            }
            let inner = handle.inner.lock().unwrap();
            if !inner
                .registry
                .has_permission(plugin_id, PluginPermission::ActionLaunchPane)
            {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "plugin lacks action.launch_pane permission",
                    )
                    .into_wire(),
                ));
            }
            let target = match WirePluginLaunchTarget::try_from(req.target) {
                Ok(WirePluginLaunchTarget::SplitHorizontal) => PluginLaunchTarget::SplitHorizontal,
                Ok(WirePluginLaunchTarget::SplitVertical) => PluginLaunchTarget::SplitVertical,
                Ok(WirePluginLaunchTarget::NewTab | WirePluginLaunchTarget::Unspecified)
                | Err(_) => PluginLaunchTarget::NewTab,
            };
            let state = PluginPaneLaunchState {
                plugin_id: req.plugin_id,
                label: req.label,
                argv: req.argv,
                target,
            };
            let _ = inner
                .events_tx
                .try_send(ExtensionHostEvent::PaneLaunchRequested(state));
            Some(Body::Pong(Pong {}))
        }
        Body::RequestSessionRestore(req) => {
            if !granted.contains(&PluginPermission::ActionRestoreSession) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted action.restore_session permission",
                    )
                    .into_wire(),
                ));
            }
            let valid_mode = matches!(
                SessionRestoreMode::try_from(req.mode),
                Ok(SessionRestoreMode::Inspect
                    | SessionRestoreMode::Resume
                    | SessionRestoreMode::Retry)
            );
            let valid_ids = Uuid::parse_str(&req.workspace_id).is_ok()
                && req
                    .pane_id
                    .as_deref()
                    .is_none_or(|pane| Uuid::parse_str(pane).is_ok());
            if req.plugin_id != plugin_id || !valid_mode || !valid_ids {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "invalid session restore request")
                        .into_wire(),
                ));
            }
            let inner = handle.inner.lock().unwrap();
            if !inner
                .registry
                .has_permission(plugin_id, PluginPermission::ActionRestoreSession)
            {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "plugin lacks action.restore_session permission",
                    )
                    .into_wire(),
                ));
            }
            let _ = inner
                .events_tx
                .try_send(ExtensionHostEvent::SessionRestoreRequested(
                    SessionRestoreRequest {
                        plugin_id: req.plugin_id,
                        workspace_id: req.workspace_id,
                        pane_id: req.pane_id,
                        mode: req.mode,
                    },
                ));
            Some(Body::Pong(Pong {}))
        }
        Body::SendPluginNotification(req) => {
            const MAX_TITLE_BYTES: usize = 256;
            const MAX_BODY_BYTES: usize = 1024;
            const MAX_ID_BYTES: usize = 128;
            const RATE_LIMIT_MAX: usize = 10;
            const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(10);

            if !granted.contains(&PluginPermission::UiNotifications) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted ui.notifications permission",
                    )
                    .into_wire(),
                ));
            }
            if req.plugin_id != plugin_id
                || req.title.len() > MAX_TITLE_BYTES
                || req.body.len() > MAX_BODY_BYTES
                || (req.title.trim().is_empty() && req.body.trim().is_empty())
                || (req.focus_target.is_some() && req.action_id.is_some())
            {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "invalid plugin notification request")
                        .into_wire(),
                ));
            }
            if let Some(id) = &req.notification_id
                && (id.is_empty() || id.len() > MAX_ID_BYTES || id.chars().any(char::is_control))
            {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "invalid plugin notification_id")
                        .into_wire(),
                ));
            }
            if let Some(action_id) = &req.action_id
                && (action_id.is_empty()
                    || action_id.len() > MAX_ID_BYTES
                    || action_id.chars().any(char::is_control))
            {
                return Some(Body::Error(
                    ProtocolFault::new("InvalidArgument", "invalid plugin action_id").into_wire(),
                ));
            }
            let focus_target = match req.focus_target {
                Some(focus) => {
                    if !granted.contains(&PluginPermission::ActionFocus) {
                        return Some(Body::Error(
                            ProtocolFault::new(
                                "PermissionDenied",
                                "session was not granted action.focus permission",
                            )
                            .into_wire(),
                        ));
                    }
                    let Ok(host_id) = Uuid::parse_str(&focus.host_id) else {
                        return Some(Body::Error(
                            ProtocolFault::new("InvalidArgument", "invalid host_id").into_wire(),
                        ));
                    };
                    let Ok(remote_epoch) = Uuid::parse_str(&focus.remote_epoch) else {
                        return Some(Body::Error(
                            ProtocolFault::new("InvalidArgument", "invalid remote_epoch")
                                .into_wire(),
                        ));
                    };
                    let terminal_id = match focus.terminal_id.as_deref() {
                        Some(raw) => match Uuid::parse_str(raw) {
                            Ok(id) => Some(id),
                            Err(_) => {
                                return Some(Body::Error(
                                    ProtocolFault::new("InvalidArgument", "invalid terminal_id")
                                        .into_wire(),
                                ));
                            }
                        },
                        None => None,
                    };
                    let pane_id = match focus.pane_id.as_deref() {
                        Some(raw) => match Uuid::parse_str(raw) {
                            Ok(id) => Some(id),
                            Err(_) => {
                                return Some(Body::Error(
                                    ProtocolFault::new("InvalidArgument", "invalid pane_id")
                                        .into_wire(),
                                ));
                            }
                        },
                        None => None,
                    };
                    if terminal_id.is_none() && pane_id.is_none() {
                        return Some(Body::Error(
                            ProtocolFault::new("InvalidArgument", "missing terminal_id or pane_id")
                                .into_wire(),
                        ));
                    }
                    Some(PluginNotificationFocus {
                        host_id,
                        remote_epoch,
                        terminal_id,
                        pane_id,
                    })
                }
                None => None,
            };

            let mut inner = handle.inner.lock().unwrap();
            if !inner
                .registry
                .has_permission(plugin_id, PluginPermission::UiNotifications)
            {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "plugin lacks ui.notifications permission",
                    )
                    .into_wire(),
                ));
            }
            if focus_target.is_some()
                && let Err(err) = inner.registry.authorize_focus(plugin_id)
            {
                return Some(Body::Error(
                    ProtocolFault::new("PermissionDenied", &err.to_string()).into_wire(),
                ));
            }
            let now = Instant::now();
            inner.notification_rates.retain(|_, times| {
                while times
                    .front()
                    .is_some_and(|t| now.saturating_duration_since(*t) >= RATE_LIMIT_WINDOW)
                {
                    times.pop_front();
                }
                !times.is_empty()
            });
            let history = inner
                .notification_rates
                .entry(plugin_id.to_owned())
                .or_default();
            if history.len() >= RATE_LIMIT_MAX {
                return Some(Body::Error(
                    ProtocolFault::new("RateLimited", "plugin notification rate limit exceeded")
                        .into_wire(),
                ));
            }
            history.push_back(now);
            let _ = inner
                .events_tx
                .try_send(ExtensionHostEvent::NotificationRequested(
                    PluginNotificationRequest {
                        plugin_id: req.plugin_id,
                        notification_id: req.notification_id,
                        title: req.title,
                        body: req.body,
                        sound: req.sound,
                        focus_target,
                        action_id: req.action_id,
                    },
                ));
            Some(Body::Pong(Pong {}))
        }
        Body::DismissPluginNotification(req) => {
            const MAX_ID_BYTES: usize = 128;

            if !granted.contains(&PluginPermission::UiNotifications) {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "session was not granted ui.notifications permission",
                    )
                    .into_wire(),
                ));
            }
            if req.plugin_id != plugin_id
                || req.notification_id.is_empty()
                || req.notification_id.len() > MAX_ID_BYTES
                || req.notification_id.chars().any(char::is_control)
            {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "InvalidArgument",
                        "invalid plugin notification dismissal request",
                    )
                    .into_wire(),
                ));
            }
            let inner = handle.inner.lock().unwrap();
            if !inner
                .registry
                .has_permission(plugin_id, PluginPermission::UiNotifications)
            {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "plugin lacks ui.notifications permission",
                    )
                    .into_wire(),
                ));
            }
            let _ = inner
                .events_tx
                .try_send(ExtensionHostEvent::NotificationDismissRequested(
                    PluginNotificationDismissRequest {
                        plugin_id: req.plugin_id,
                        notification_id: req.notification_id,
                    },
                ));
            Some(Body::Pong(Pong {}))
        }
        Body::ListHubHosts(_) => {
            let Some((hub, _)) =
                authorize_hub(handle, plugin_id, granted, PluginPermission::ReadHosts)
            else {
                return Some(Body::Error(
                    ProtocolFault::new("PermissionDenied", "plugin lacks read.hosts permission")
                        .into_wire(),
                ));
            };
            let hosts = hub.hosts().iter().map(hub_wire::host_to_wire).collect();
            Some(Body::HubHostList(HubHostList { hosts }))
        }
        Body::ListHubAttention(query) => {
            let Some((hub, _)) =
                authorize_hub(handle, plugin_id, granted, PluginPermission::ReadAttention)
            else {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "plugin lacks read.attention permission",
                    )
                    .into_wire(),
                ));
            };
            let filter = match query.host_id.as_deref() {
                Some(raw) => match Uuid::parse_str(raw) {
                    Ok(id) => Some(id),
                    Err(_) => {
                        return Some(Body::Error(
                            ProtocolFault::new("InvalidArgument", "invalid host_id").into_wire(),
                        ));
                    }
                },
                None => None,
            };
            let raw_attention: Vec<_> = hub
                .attention(filter)
                .iter()
                .map(hub_wire::attention_to_wire)
                .collect();
            let attention = hub_wire::budget_attention_list(raw_attention, 1024);
            Some(Body::HubAttentionList(HubAttentionList { attention }))
        }
        Body::ListHubTerminals(query) => {
            let Some((hub, _)) =
                authorize_hub(handle, plugin_id, granted, PluginPermission::ReadTerminals)
            else {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "plugin lacks read.terminals permission",
                    )
                    .into_wire(),
                ));
            };
            let filter = match query.host_id.as_deref() {
                Some(raw) => match Uuid::parse_str(raw) {
                    Ok(id) => Some(id),
                    Err(_) => {
                        return Some(Body::Error(
                            ProtocolFault::new("InvalidArgument", "invalid host_id").into_wire(),
                        ));
                    }
                },
                None => None,
            };
            let allow_user_vars =
                has_hub_perm(handle, plugin_id, granted, PluginPermission::ReadUserVars);
            let raw_terminals: Vec<_> = hub
                .terminals(filter)
                .into_iter()
                .map(|mut term| {
                    if !allow_user_vars {
                        term.user_vars.clear();
                    }
                    hub_wire::terminal_to_wire(&term)
                })
                .collect();
            let terminals = hub_wire::budget_terminal_list(raw_terminals, 1024);
            Some(Body::HubTerminalList(HubTerminalList { terminals }))
        }
        Body::HubFocusTerminal(req) => {
            let Some((_, actions)) =
                authorize_hub(handle, plugin_id, granted, PluginPermission::ActionFocus)
            else {
                return Some(Body::Error(
                    ProtocolFault::new("PermissionDenied", "plugin lacks action.focus permission")
                        .into_wire(),
                ));
            };
            let result = match hub_wire::focus_terminal_from_wire(&req) {
                Ok(target) => match actions.focus_terminal(target) {
                    Ok(()) => HubActionResult {
                        ok: true,
                        error_code: None,
                        error_message: None,
                    },
                    Err((code, msg)) => HubActionResult {
                        ok: false,
                        error_code: Some(code),
                        error_message: Some(msg),
                    },
                },
                Err(_) => HubActionResult {
                    ok: false,
                    error_code: Some("InvalidArgument".to_owned()),
                    error_message: Some("invalid HubFocusTerminal target".to_owned()),
                },
            };
            Some(Body::HubActionResult(result))
        }
        Body::HubAcknowledgeAttention(req) => {
            let Some((_, actions)) = authorize_hub(
                handle,
                plugin_id,
                granted,
                PluginPermission::ActionAckAttention,
            ) else {
                return Some(Body::Error(
                    ProtocolFault::new(
                        "PermissionDenied",
                        "plugin lacks action.ack_attention permission",
                    )
                    .into_wire(),
                ));
            };
            let result = match req
                .key
                .as_ref()
                .and_then(|k| hub_wire::attention_key_from_wire(k).ok())
            {
                Some(key) => match actions.acknowledge_attention(key) {
                    Ok(()) => HubActionResult {
                        ok: true,
                        error_code: None,
                        error_message: None,
                    },
                    Err((code, msg)) => HubActionResult {
                        ok: false,
                        error_code: Some(code),
                        error_message: Some(msg),
                    },
                },
                None => HubActionResult {
                    ok: false,
                    error_code: Some("InvalidArgument".to_owned()),
                    error_message: Some("invalid HubAttentionKey".to_owned()),
                },
            };
            Some(Body::HubActionResult(result))
        }
        Body::SubscribeHubEvents(sub) => {
            let hub = {
                let inner = handle.inner.lock().unwrap();
                inner.hub.as_ref().map(|(h, _)| h.clone())
            };
            let Some(hub) = hub else {
                return Some(Body::Error(
                    ProtocolFault::new("UnsupportedCapability", "hub is unavailable on this host")
                        .into_wire(),
                ));
            };
            let requested_topics: Vec<i32> = if sub.topics.is_empty() {
                let mut allowed = Vec::new();
                if has_hub_perm(handle, plugin_id, granted, PluginPermission::ReadHosts) {
                    allowed.push(HubTopic::Hosts as i32);
                }
                if has_hub_perm(handle, plugin_id, granted, PluginPermission::ReadAttention) {
                    allowed.push(HubTopic::Attention as i32);
                }
                if has_hub_perm(handle, plugin_id, granted, PluginPermission::ReadTerminals) {
                    allowed.push(HubTopic::Terminals as i32);
                }
                if allowed.is_empty() {
                    return Some(Body::Error(
                        ProtocolFault::new(
                            "PermissionDenied",
                            "plugin lacks read.hosts, read.attention, or read.terminals permission",
                        )
                        .into_wire(),
                    ));
                }
                allowed
            } else {
                for &topic in &sub.topics {
                    let required = match HubTopic::try_from(topic) {
                        Ok(HubTopic::Hosts) => PluginPermission::ReadHosts,
                        Ok(HubTopic::Attention) => PluginPermission::ReadAttention,
                        Ok(HubTopic::Terminals) => PluginPermission::ReadTerminals,
                        _ => {
                            return Some(Body::Error(
                                ProtocolFault::new("InvalidArgument", "invalid HubTopic")
                                    .into_wire(),
                            ));
                        }
                    };
                    if !has_hub_perm(handle, plugin_id, granted, required) {
                        return Some(Body::Error(
                            ProtocolFault::new(
                                "PermissionDenied",
                                &format!("plugin lacks {} permission", required.as_str()),
                            )
                            .into_wire(),
                        ));
                    }
                }
                sub.topics
            };
            let allow_user_vars =
                has_hub_perm(handle, plugin_id, granted, PluginPermission::ReadUserVars);

            if let Some((old_hub, old_id, old_task)) = hub_sub.take() {
                old_hub.unsubscribe(old_id.load(std::sync::atomic::Ordering::Acquire));
                old_task.abort();
            }

            let (sub_id, mut rx, initial) = hub.subscribe(&requested_topics, sub.replay_initial);
            let initial = redact_hub_events(initial, allow_user_vars);
            let sub_id_cell = Arc::new(std::sync::atomic::AtomicU64::new(sub_id));
            let mut initial_batches =
                hub_wire::chunk_hub_event_batches(&initial, MAX_HUB_EVENTS_PER_BATCH).into_iter();
            let first_batch = initial_batches.next().unwrap_or_default();
            let remaining_initial: Vec<HubEventBatch> = initial_batches.collect();
            let forward_tx = cmd_tx.clone();
            let forward_hub = hub.clone();
            let forward_topics = requested_topics.clone();
            let forward_sub_id = Arc::clone(&sub_id_cell);
            let forward_task = corvid_async::task::spawn(async move {
                for wire_batch in remaining_initial {
                    if forward_tx
                        .send(OutboundCommand::HubEvents(wire_batch))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                while let Some(ev) = rx.recv().await {
                    match ev {
                        SubscriberEvent::Batch(batch) => {
                            let batch = redact_hub_events(batch, allow_user_vars);
                            for wire_batch in
                                hub_wire::chunk_hub_event_batches(&batch, MAX_HUB_EVENTS_PER_BATCH)
                            {
                                if forward_tx
                                    .send(OutboundCommand::HubEvents(wire_batch))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        }
                        SubscriberEvent::Overflowed => {
                            let old_id = forward_sub_id.load(std::sync::atomic::Ordering::Acquire);
                            forward_hub.unsubscribe(old_id);
                            let (new_id, new_rx, resync_initial) =
                                forward_hub.subscribe(&forward_topics, true);
                            let resync_initial = redact_hub_events(resync_initial, allow_user_vars);
                            forward_sub_id.store(new_id, std::sync::atomic::Ordering::Release);
                            rx = new_rx;
                            for wire_batch in hub_wire::chunk_hub_event_batches(
                                &resync_initial,
                                MAX_HUB_EVENTS_PER_BATCH,
                            ) {
                                if forward_tx
                                    .send(OutboundCommand::HubEvents(wire_batch))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        }
                    }
                }
            });
            *hub_sub = Some((hub, sub_id_cell, forward_task));
            Some(Body::HubEventBatch(first_batch))
        }
        _ => Some(Body::Error(
            ProtocolFault::new("UnsupportedCapability", "unsupported ExtensionHost RPC")
                .into_wire(),
        )),
    }
}

fn redact_hub_events(
    events: Vec<corvid_hub::HubEvent>,
    allow_user_vars: bool,
) -> Vec<corvid_hub::HubEvent> {
    if allow_user_vars {
        return events;
    }
    events
        .into_iter()
        .map(|event| match event {
            corvid_hub::HubEvent::TerminalUpserted(mut term) => {
                term.user_vars.clear();
                corvid_hub::HubEvent::TerminalUpserted(term)
            }
            other => other,
        })
        .collect()
}

pub(super) async fn send_reply<W: compio::io::AsyncWrite>(
    session: &Session,
    writer: &mut CompioFrameWriter<W>,
    request_id: Option<String>,
    body: Body,
) -> Result<()> {
    let envelope = session.envelope(request_id, body);
    timeout(COMMAND_TIMEOUT, writer.envelope(&envelope))
        .await
        .context("ExtensionHost reply timed out")??;
    Ok(())
}

fn authorize_mediator(
    handle: &ExtensionServerHandle,
    plugin_id: &str,
    granted: &BTreeSet<PluginPermission>,
    permission: PluginPermission,
    _perm_name: &str,
) -> Option<Arc<dyn ExtensionHostMediator>> {
    if !granted.contains(&permission) {
        return None;
    }
    let inner = handle.inner.lock().unwrap();
    if !inner.registry.has_permission(plugin_id, permission) {
        return None;
    }
    Some(Arc::clone(&inner.mediator))
}

fn has_hub_perm(
    handle: &ExtensionServerHandle,
    plugin_id: &str,
    granted: &BTreeSet<PluginPermission>,
    permission: PluginPermission,
) -> bool {
    if !granted.contains(&permission) {
        return false;
    }
    handle
        .inner
        .lock()
        .unwrap()
        .registry
        .has_permission(plugin_id, permission)
}

fn authorize_hub(
    handle: &ExtensionServerHandle,
    plugin_id: &str,
    granted: &BTreeSet<PluginPermission>,
    permission: PluginPermission,
) -> Option<(HubHandle, Arc<dyn HubActionHandler>)> {
    if !granted.contains(&permission) {
        return None;
    }
    let inner = handle.inner.lock().unwrap();
    if !inner.registry.has_permission(plugin_id, permission) {
        return None;
    }
    inner.hub.as_ref().map(|(h, a)| (h.clone(), Arc::clone(a)))
}

const MAX_INFLIGHT_BACKGROUND_RPCS: usize = 16;
const MAX_INFLIGHT_BACKGROUND_RPCS_PER_PLUGIN: usize = 4;

struct InflightGuard {
    inner: Arc<Mutex<super::ServerInner>>,
    plugin_id: String,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        let mut inner = self.inner.lock().unwrap();
        inner.inflight_bg_rpcs_global = inner.inflight_bg_rpcs_global.saturating_sub(1);
        if let Some(count) = inner.inflight_bg_rpcs_by_plugin.get_mut(&self.plugin_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                inner.inflight_bg_rpcs_by_plugin.remove(&self.plugin_id);
            }
        }
    }
}

fn spawn_async_rpc(
    handle: &ExtensionServerHandle,
    plugin_id: &str,
    reply_tx: &async_channel::Sender<ReplyCommand>,
    request_id: Option<String>,
    thread_name: &str,
    op: impl FnOnce() -> Result<Body, ProtocolFault> + Send + 'static,
) -> Option<Body> {
    {
        let mut inner = handle.inner.lock().unwrap();
        let per_plugin = inner
            .inflight_bg_rpcs_by_plugin
            .get(plugin_id)
            .copied()
            .unwrap_or(0);
        if inner.inflight_bg_rpcs_global >= MAX_INFLIGHT_BACKGROUND_RPCS
            || per_plugin >= MAX_INFLIGHT_BACKGROUND_RPCS_PER_PLUGIN
        {
            return Some(Body::Error(
                ProtocolFault::new(
                    "ResourceExhausted",
                    "too many concurrent background plugin RPCs",
                )
                .into_wire(),
            ));
        }
        inner.inflight_bg_rpcs_global += 1;
        *inner
            .inflight_bg_rpcs_by_plugin
            .entry(plugin_id.to_owned())
            .or_insert(0) += 1;
    }
    let guard = InflightGuard {
        inner: Arc::clone(&handle.inner),
        plugin_id: plugin_id.to_owned(),
    };
    let tx = reply_tx.clone();
    if std::thread::Builder::new()
        .name(thread_name.to_owned())
        .spawn(move || {
            let _guard = guard;
            let reply_body = match op() {
                Ok(body) => body,
                Err(fault) => Body::Error(fault.into_wire()),
            };
            let _ = tx.try_send(ReplyCommand {
                request_id,
                body: Box::new(reply_body),
            });
        })
        .is_err()
    {
        return Some(Body::Error(
            ProtocolFault::new("Internal", "failed to spawn background RPC worker").into_wire(),
        ));
    }
    None
}
