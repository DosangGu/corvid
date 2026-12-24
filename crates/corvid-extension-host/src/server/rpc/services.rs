use std::collections::BTreeSet;
use std::sync::Arc;

use compio::runtime::spawn;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    CallService, Pong, PublishServiceEvent, RegisterService, ServiceCallRequest, ServiceEventBatch,
    ServiceEventItem, ServiceProviderChanged, ServiceRegistered, SubscribeService,
};
use corvid_protocol::{
    COMMAND_TIMEOUT, MAX_SERVICE_PAYLOAD_BYTES, MAX_SERVICE_TOPICS_PER_SUB,
    MAX_SERVICES_PER_PLUGIN, valid_service_id, valid_service_method, valid_service_topic,
};
use uuid::Uuid;

use crate::permissions::PluginPermission;
use crate::server::{
    MAX_PENDING_SERVICE_CALLS_PER_PEER, MAX_SUBSCRIBERS_PER_SERVICE, OutboundCommand, OutboundPair,
    PendingServiceCall, ServiceCallOrigin, ServiceSubscription,
};

use super::{RpcContext, RpcResult, err_body, fault_body, parse_optional_uuid};

pub(super) fn register_service(ctx: &RpcContext<'_>, reg: RegisterService) -> Option<Body> {
    if let Err(body) = ctx.require_permission(
        PluginPermission::ServiceProvide,
        "session was not granted service.provide permission",
    ) {
        return Some(*body);
    }
    if reg.plugin_id != ctx.plugin_id
        || reg.service_ids.is_empty()
        || reg.service_ids.len() > MAX_SERVICES_PER_PLUGIN
    {
        return Some(fault_body(
            "InvalidArgument",
            "invalid service registration",
        ));
    }
    let mut unique_services = BTreeSet::new();
    for svc in &reg.service_ids {
        if !valid_service_id(svc) || !unique_services.insert(svc.clone()) {
            return Some(fault_body(
                "InvalidArgument",
                &format!("invalid or duplicate service_id '{svc}'"),
            ));
        }
    }
    let (registered, outbound) = match commit_register_services(ctx, unique_services) {
        Ok(res) => res,
        Err(body) => return Some(*body),
    };
    for (tx, cmd) in outbound {
        let _ = tx.try_send(cmd);
    }
    Some(Body::ServiceRegistered(ServiceRegistered {
        plugin_id: ctx.plugin_id.to_owned(),
        registered_service_ids: registered,
    }))
}

fn commit_register_services(
    ctx: &RpcContext<'_>,
    unique_services: BTreeSet<String>,
) -> RpcResult<(Vec<String>, Vec<OutboundPair>)> {
    let mut inner = ctx.handle.inner.lock().unwrap();
    for svc in &unique_services {
        if !inner.registry.can_provide_service(ctx.plugin_id, svc) {
            return Err(err_body(
                "PermissionDenied",
                &format!(
                    "plugin '{}' is not authorized to provide '{svc}'",
                    ctx.plugin_id
                ),
            ));
        }
        if let Some((owner_id, owner_gen)) = inner.service_providers.get(svc)
            && (*owner_id != ctx.plugin_id || *owner_gen != ctx.generation)
            && inner
                .peers
                .get(owner_id)
                .is_some_and(|p| p.generation == *owner_gen && !p.tx.is_closed())
        {
            return Err(err_body(
                "ServiceConflict",
                &format!("service '{svc}' is already provided by '{owner_id}'"),
            ));
        }
    }
    let mut registered = Vec::with_capacity(unique_services.len());
    let mut outbound = Vec::new();
    for svc in unique_services {
        inner
            .service_providers
            .insert(svc.clone(), (ctx.plugin_id.to_owned(), ctx.generation));
        registered.push(svc.clone());
        if let Some(subs) = inner.service_subscriptions.get(&svc) {
            for sub in subs {
                if sub.plugin_id == ctx.plugin_id && sub.generation == ctx.generation {
                    continue;
                }
                if let Some(peer) = inner.peers.get(&sub.plugin_id)
                    && peer.generation == sub.generation
                    && !peer.tx.is_closed()
                {
                    outbound.push((
                        peer.tx.clone(),
                        OutboundCommand::ServiceProviderChanged(ServiceProviderChanged {
                            service_id: svc.clone(),
                            available: true,
                            provider_plugin_id: Some(ctx.plugin_id.to_owned()),
                        }),
                    ));
                }
            }
        }
    }
    Ok((registered, outbound))
}

pub(super) fn call_service(ctx: &RpcContext<'_>, call: CallService) -> Option<Body> {
    if let Err(body) = ctx.require_permission(
        PluginPermission::ServiceConsume,
        "session was not granted service.consume permission",
    ) {
        return Some(*body);
    }
    if !valid_service_id(&call.service_id)
        || !valid_service_method(&call.method)
        || call.payload_json.len() > MAX_SERVICE_PAYLOAD_BYTES
    {
        return Some(fault_body(
            "InvalidArgument",
            "invalid service call arguments",
        ));
    }
    let target_host_id = match parse_optional_uuid(call.host_id.as_deref(), "host_id") {
        Ok(id) => id,
        Err(body) => return Some(*body),
    };
    let call_id = Uuid::new_v4().to_string();
    let prepared = match prepare_service_call(ctx, &call, target_host_id, &call_id) {
        Ok(res) => res,
        Err(body) => return Some(*body),
    };
    match prepared {
        PreparedCall::Remote(target_host, mediator) => {
            let caller = ctx.plugin_id.to_owned();
            let service_id = call.service_id;
            let method = call.method;
            let payload_json = call.payload_json;
            ctx.spawn_bg("corvid-remote-service-call", move || {
                mediator
                    .call_remote_service(&caller, target_host, &service_id, &method, payload_json)
                    .map(Body::ServiceResponse)
            })
        }
        PreparedCall::Local(provider_tx, req) => {
            if provider_tx
                .try_send(OutboundCommand::ServiceCall(req))
                .is_err()
            {
                let mut inner = ctx.handle.inner.lock().unwrap();
                inner.pending_service_calls.remove(&call_id);
                return Some(fault_body(
                    "ResourceExhausted",
                    "service provider outbound queue is full",
                ));
            }
            let timeout_handle = ctx.handle.clone();
            spawn(async move {
                compio::time::sleep(COMMAND_TIMEOUT).await;
                timeout_handle.expire_service_call(&call_id);
            })
            .detach();
            None
        }
    }
}

enum PreparedCall {
    Remote(Uuid, Arc<dyn crate::server::ExtensionHostMediator>),
    Local(async_channel::Sender<OutboundCommand>, ServiceCallRequest),
}

fn prepare_service_call(
    ctx: &RpcContext<'_>,
    call: &CallService,
    target_host_id: Option<Uuid>,
    call_id: &str,
) -> RpcResult<PreparedCall> {
    let mut inner = ctx.handle.inner.lock().unwrap();
    if !inner
        .registry
        .can_consume_service(ctx.plugin_id, &call.service_id)
    {
        return Err(err_body(
            "PermissionDenied",
            &format!(
                "plugin '{}' is not authorized to consume '{}'",
                ctx.plugin_id, call.service_id
            ),
        ));
    }
    if let Some(target_host) = target_host_id
        && target_host != inner.host_id
    {
        if !inner
            .registry
            .effective_grant_scope(ctx.plugin_id)
            .allows_host(target_host)
        {
            return Err(err_body(
                "PermissionDenied",
                &format!(
                    "plugin '{}' is not authorized for host '{target_host}'",
                    ctx.plugin_id
                ),
            ));
        }
        return Ok(PreparedCall::Remote(
            target_host,
            Arc::clone(&inner.mediator),
        ));
    }
    let in_flight = inner
        .pending_service_calls
        .values()
        .filter(|c| {
            matches!(
                &c.origin,
                ServiceCallOrigin::Plugin {
                    caller_plugin_id,
                    caller_generation,
                    ..
                } if caller_plugin_id == ctx.plugin_id && *caller_generation == ctx.generation
            )
        })
        .count();
    if in_flight >= MAX_PENDING_SERVICE_CALLS_PER_PEER {
        return Err(err_body(
            "ResourceExhausted",
            "too many concurrent service calls in flight",
        ));
    }
    let Some((provider_id, provider_gen)) = inner.service_providers.get(&call.service_id).cloned()
    else {
        return Err(err_body(
            "ServiceUnavailable",
            &format!("service '{}' has no active provider", call.service_id),
        ));
    };
    let Some(provider_tx) = inner
        .peers
        .get(&provider_id)
        .filter(|p| p.generation == provider_gen && !p.tx.is_closed())
        .map(|p| p.tx.clone())
    else {
        return Err(err_body(
            "ServiceUnavailable",
            &format!("provider for '{}' is not connected", call.service_id),
        ));
    };
    inner.pending_service_calls.insert(
        call_id.to_owned(),
        PendingServiceCall {
            origin: ServiceCallOrigin::Plugin {
                caller_plugin_id: ctx.plugin_id.to_owned(),
                caller_generation: ctx.generation,
                caller_request_id: ctx.request_id.clone(),
            },
            provider_plugin_id: provider_id,
            provider_generation: provider_gen,
        },
    );
    let req = ServiceCallRequest {
        call_id: call_id.to_owned(),
        caller_plugin_id: ctx.plugin_id.to_owned(),
        service_id: call.service_id.clone(),
        method: call.method.clone(),
        payload_json: call.payload_json.clone(),
    };
    Ok(PreparedCall::Local(provider_tx, req))
}

pub(super) fn subscribe_service(ctx: &RpcContext<'_>, sub: SubscribeService) -> Option<Body> {
    if let Err(body) = ctx.require_permission(
        PluginPermission::ServiceConsume,
        "session was not granted service.consume permission",
    ) {
        return Some(*body);
    }
    if !valid_service_id(&sub.service_id)
        || sub.topics.len() > MAX_SERVICE_TOPICS_PER_SUB
        || sub.topics.iter().any(|t| !valid_service_topic(t))
    {
        return Some(fault_body(
            "InvalidArgument",
            "invalid service subscription",
        ));
    }
    let outbound = match commit_subscribe_service(ctx, sub) {
        Ok(res) => res,
        Err(body) => return Some(*body),
    };
    if let Some((tx, cmd)) = outbound {
        let _ = tx.try_send(cmd);
    }
    Some(Body::Pong(Pong {}))
}

fn commit_subscribe_service(
    ctx: &RpcContext<'_>,
    sub: SubscribeService,
) -> RpcResult<Option<OutboundPair>> {
    let mut inner = ctx.handle.inner.lock().unwrap();
    if !inner
        .registry
        .can_consume_service(ctx.plugin_id, &sub.service_id)
    {
        return Err(err_body(
            "PermissionDenied",
            &format!(
                "plugin '{}' is not authorized to subscribe to '{}'",
                ctx.plugin_id, sub.service_id
            ),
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
        .find(|s| s.plugin_id == ctx.plugin_id && s.generation == ctx.generation)
    {
        existing.topics = topics;
    } else {
        if subs.len() >= MAX_SUBSCRIBERS_PER_SERVICE {
            return Err(err_body(
                "ResourceExhausted",
                "service subscriber limit reached",
            ));
        }
        subs.push(ServiceSubscription {
            plugin_id: ctx.plugin_id.to_owned(),
            generation: ctx.generation,
            topics,
        });
    }
    Ok(active_provider.and_then(|prov_id| {
        inner
            .peers
            .get(ctx.plugin_id)
            .filter(|p| p.generation == ctx.generation && !p.tx.is_closed())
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
    }))
}

pub(super) fn publish_service_event(ctx: &RpcContext<'_>, ev: PublishServiceEvent) -> Option<Body> {
    if let Err(body) = ctx.require_permission(
        PluginPermission::ServiceProvide,
        "session was not granted service.provide permission",
    ) {
        return Some(*body);
    }
    if !valid_service_id(&ev.service_id)
        || !valid_service_topic(&ev.topic)
        || ev.payload_json.len() > MAX_SERVICE_PAYLOAD_BYTES
    {
        return Some(fault_body(
            "InvalidArgument",
            "invalid service event payload",
        ));
    }
    let (batch, targets) = match commit_publish_service_event(ctx, ev) {
        Ok(res) => res,
        Err(body) => return Some(*body),
    };
    for tx in targets {
        let _ = tx.try_send(OutboundCommand::ServiceEvents(batch.clone()));
    }
    Some(Body::Pong(Pong {}))
}

fn commit_publish_service_event(
    ctx: &RpcContext<'_>,
    ev: PublishServiceEvent,
) -> RpcResult<(
    ServiceEventBatch,
    Vec<async_channel::Sender<OutboundCommand>>,
)> {
    let mut inner = ctx.handle.inner.lock().unwrap();
    let is_owner =
        inner
            .service_providers
            .get(&ev.service_id)
            .is_some_and(|(owner_id, owner_gen)| {
                owner_id == ctx.plugin_id && *owner_gen == ctx.generation
            });
    if !is_owner {
        return Err(err_body(
            "PermissionDenied",
            &format!(
                "plugin '{}' is not the registered provider for '{}'",
                ctx.plugin_id, ev.service_id
            ),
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
    Ok((batch, targets))
}
