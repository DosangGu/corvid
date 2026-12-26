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
    PendingServiceCall, ServiceCallOrigin, ServiceStreamItem, ServiceSubscription,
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
    let pid = ctx.plugin_id.to_owned();
    let generation = ctx.generation;
    ctx.handle.with_state(move |inner| {
        for svc in &unique_services {
            if !inner.registry.can_provide_service(&pid, svc) {
                return Err(err_body(
                    "PermissionDenied",
                    &format!("plugin '{pid}' is not authorized to provide '{svc}'"),
                ));
            }
            if let Some((owner_id, owner_gen)) = inner.service_providers.get(svc)
                && (*owner_id != pid || *owner_gen != generation)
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
                .insert(svc.clone(), (pid.clone(), generation));
            registered.push(svc.clone());
            let changed = ServiceProviderChanged {
                service_id: svc.clone(),
                available: true,
                provider_plugin_id: Some(pid.clone()),
                host_id: None,
            };
            if let Some(subs) = inner.service_subscriptions.get(&svc) {
                for sub in subs {
                    if sub.plugin_id == pid && sub.generation == generation {
                        continue;
                    }
                    if let Some(peer) = inner.peers.get(&sub.plugin_id)
                        && peer.generation == sub.generation
                        && !peer.tx.is_closed()
                    {
                        outbound.push((
                            peer.tx.clone(),
                            OutboundCommand::ServiceProviderChanged(changed.clone()),
                        ));
                    }
                }
            }
            if let Some(ext_subs) = inner.external_service_subs.get(&svc) {
                for sub in ext_subs {
                    let _ = sub
                        .tx
                        .try_send(ServiceStreamItem::ProviderChanged(changed.clone()));
                }
            }
        }
        Ok((registered, outbound))
    })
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
                let cid = call_id;
                ctx.handle.send_state(move |inner| {
                    inner.pending_service_calls.remove(&cid);
                });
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
    let pid = ctx.plugin_id.to_owned();
    let generation = ctx.generation;
    let request_id = ctx.request_id.clone();
    let service_id = call.service_id.clone();
    let method = call.method.clone();
    let payload_json = call.payload_json.clone();
    let call_id_owned = call_id.to_owned();
    ctx.handle.with_state(move |inner| {
        if !inner.registry.can_consume_service(&pid, &service_id) {
            return Err(err_body(
                "PermissionDenied",
                &format!("plugin '{pid}' is not authorized to consume '{service_id}'"),
            ));
        }
        if let Some(target_host) = target_host_id
            && target_host != inner.host_id
        {
            if !inner
                .registry
                .effective_grant_scope(&pid)
                .allows_host(target_host)
            {
                return Err(err_body(
                    "PermissionDenied",
                    &format!("plugin '{pid}' is not authorized for host '{target_host}'"),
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
                    } if caller_plugin_id == &pid && *caller_generation == generation
                )
            })
            .count();
        if in_flight >= MAX_PENDING_SERVICE_CALLS_PER_PEER {
            return Err(err_body(
                "ResourceExhausted",
                "too many concurrent service calls in flight",
            ));
        }
        let Some((provider_id, provider_gen)) = inner.service_providers.get(&service_id).cloned()
        else {
            return Err(err_body(
                "ServiceUnavailable",
                &format!("service '{service_id}' has no active provider"),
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
                &format!("provider for '{service_id}' is not connected"),
            ));
        };
        inner.pending_service_calls.insert(
            call_id_owned.clone(),
            PendingServiceCall {
                origin: ServiceCallOrigin::Plugin {
                    caller_plugin_id: pid.clone(),
                    caller_generation: generation,
                    caller_request_id: request_id,
                },
                provider_plugin_id: provider_id,
                provider_generation: provider_gen,
            },
        );
        let req = ServiceCallRequest {
            call_id: call_id_owned,
            caller_plugin_id: pid,
            service_id,
            method,
            payload_json,
        };
        Ok(PreparedCall::Local(provider_tx, req))
    })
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
    let target_host_id = match parse_optional_uuid(sub.host_id.as_deref(), "host_id") {
        Ok(id) => id,
        Err(body) => return Some(*body),
    };
    match commit_subscribe_service(ctx, sub, target_host_id) {
        Ok(SubscribeOutcome::Local(outbound)) => {
            if let Some((tx, cmd)) = outbound {
                let _ = tx.try_send(cmd);
            }
            Some(Body::Pong(Pong {}))
        }
        Ok(SubscribeOutcome::RemoteSubscribe {
            host_id,
            service_id,
            topics,
            mediator,
        }) => {
            let caller = ctx.plugin_id.to_owned();
            let generation = ctx.generation;
            let handle = ctx.handle.clone();
            ctx.spawn_bg("corvid-remote-service-sub", move || {
                let res = mediator.subscribe_remote_service(&caller, host_id, &service_id, topics);
                if res.is_err() {
                    let caller_rm = caller.clone();
                    let service_rm = service_id.clone();
                    handle.send_state(move |inner| {
                        let key = (host_id, service_rm);
                        if let Some(subs) = inner.remote_service_subscriptions.get_mut(&key) {
                            subs.retain(|s| {
                                !(s.plugin_id == caller_rm && s.generation == generation)
                            });
                            if subs.is_empty() {
                                inner.remote_service_subscriptions.remove(&key);
                            }
                        }
                    });
                }
                res.map(|()| Body::Pong(Pong {}))
            })
        }
        Ok(SubscribeOutcome::RemoteUnsubscribe {
            host_id,
            service_id,
            remaining_topics,
            mediator,
        }) => {
            let caller = ctx.plugin_id.to_owned();
            ctx.spawn_bg("corvid-remote-service-unsub", move || {
                let res = match remaining_topics {
                    Some(topics) => {
                        mediator.subscribe_remote_service(&caller, host_id, &service_id, topics)
                    }
                    None => mediator.unsubscribe_remote_service(&caller, host_id, &service_id),
                };
                res.map(|()| Body::Pong(Pong {}))
            })
        }
        Err(body) => Some(*body),
    }
}

enum SubscribeOutcome {
    Local(Option<OutboundPair>),
    RemoteSubscribe {
        host_id: Uuid,
        service_id: String,
        topics: Vec<String>,
        mediator: Arc<dyn crate::server::ExtensionHostMediator>,
    },
    RemoteUnsubscribe {
        host_id: Uuid,
        service_id: String,
        remaining_topics: Option<Vec<String>>,
        mediator: Arc<dyn crate::server::ExtensionHostMediator>,
    },
}

fn union_topics(subs: &[ServiceSubscription]) -> Vec<String> {
    if subs.iter().any(|s| s.topics.is_empty()) {
        return Vec::new();
    }
    let mut union = BTreeSet::new();
    for sub in subs {
        union.extend(sub.topics.iter().cloned());
    }
    union.into_iter().collect()
}

fn commit_subscribe_service(
    ctx: &RpcContext<'_>,
    sub: SubscribeService,
    target_host_id: Option<Uuid>,
) -> RpcResult<SubscribeOutcome> {
    let pid = ctx.plugin_id.to_owned();
    let generation = ctx.generation;
    ctx.handle.with_state(move |inner| {
        if let Some(target_host) = target_host_id
            && target_host != inner.host_id
        {
            if !sub.unsubscribe && !inner.registry.can_consume_service(&pid, &sub.service_id) {
                return Err(err_body(
                    "PermissionDenied",
                    &format!(
                        "plugin '{pid}' is not authorized to subscribe to '{}'",
                        sub.service_id
                    ),
                ));
            }
            if !inner
                .registry
                .effective_grant_scope(&pid)
                .allows_host(target_host)
            {
                return Err(err_body(
                    "PermissionDenied",
                    &format!("plugin '{pid}' is not authorized for host '{target_host}'"),
                ));
            }
            let key = (target_host, sub.service_id.clone());
            if sub.unsubscribe {
                let remaining_topics =
                    if let Some(subs) = inner.remote_service_subscriptions.get_mut(&key) {
                        subs.retain(|s| !(s.plugin_id == pid && s.generation == generation));
                        if subs.is_empty() {
                            inner.remote_service_subscriptions.remove(&key);
                            None
                        } else {
                            Some(union_topics(subs))
                        }
                    } else {
                        None
                    };
                return Ok(SubscribeOutcome::RemoteUnsubscribe {
                    host_id: target_host,
                    service_id: sub.service_id,
                    remaining_topics,
                    mediator: Arc::clone(&inner.mediator),
                });
            }
            let topics: BTreeSet<String> = sub.topics.into_iter().collect();
            let subs = inner.remote_service_subscriptions.entry(key).or_default();
            if let Some(existing) = subs
                .iter_mut()
                .find(|s| s.plugin_id == pid && s.generation == generation)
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
                    plugin_id: pid,
                    generation,
                    topics,
                });
            }
            let merged_topics = union_topics(subs);
            return Ok(SubscribeOutcome::RemoteSubscribe {
                host_id: target_host,
                service_id: sub.service_id,
                topics: merged_topics,
                mediator: Arc::clone(&inner.mediator),
            });
        }

        if sub.unsubscribe {
            if let Some(subs) = inner.service_subscriptions.get_mut(&sub.service_id) {
                subs.retain(|s| !(s.plugin_id == pid && s.generation == generation));
                if subs.is_empty() {
                    inner.service_subscriptions.remove(&sub.service_id);
                }
            }
            return Ok(SubscribeOutcome::Local(None));
        }

        if !inner.registry.can_consume_service(&pid, &sub.service_id) {
            return Err(err_body(
                "PermissionDenied",
                &format!(
                    "plugin '{pid}' is not authorized to subscribe to '{}'",
                    sub.service_id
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
            .find(|s| s.plugin_id == pid && s.generation == generation)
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
                plugin_id: pid.clone(),
                generation,
                topics,
            });
        }
        Ok(SubscribeOutcome::Local(active_provider.and_then(
            |prov_id| {
                inner
                    .peers
                    .get(&pid)
                    .filter(|p| p.generation == generation && !p.tx.is_closed())
                    .map(|peer| {
                        (
                            peer.tx.clone(),
                            OutboundCommand::ServiceProviderChanged(ServiceProviderChanged {
                                service_id: sub.service_id,
                                available: true,
                                provider_plugin_id: Some(prov_id),
                                host_id: None,
                            }),
                        )
                    })
            },
        )))
    })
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
    let pid = ctx.plugin_id.to_owned();
    let generation = ctx.generation;
    ctx.handle.with_state(move |inner| {
        let is_owner = inner
            .service_providers
            .get(&ev.service_id)
            .is_some_and(|(owner_id, owner_gen)| owner_id == &pid && *owner_gen == generation);
        if !is_owner {
            return Err(err_body(
                "PermissionDenied",
                &format!(
                    "plugin '{pid}' is not the registered provider for '{}'",
                    ev.service_id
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
                host_id: None,
            }],
        };
        if let Some(ext_subs) = inner.external_service_subs.get(&ev.service_id) {
            for sub in ext_subs {
                if sub.topics.is_empty() || sub.topics.contains(&ev.topic) {
                    let _ = sub.tx.try_send(ServiceStreamItem::Events(batch.clone()));
                }
            }
        }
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
    })
}
