use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{Context, Result};
use compio::runtime::spawn;
use corvid_hub::{HubActionHandler, HubHandle};

use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    ServiceCallRequest, ServiceEventBatch, ServiceProviderChanged, ServiceResponse,
};
use corvid_protocol::{
    COMMAND_TIMEOUT, MAX_SERVICE_PAYLOAD_BYTES, MAX_SERVICE_TOPICS_PER_SUB, ProtocolFault,
    valid_service_id, valid_service_method, valid_service_topic,
};
use uuid::Uuid;

use super::ExtensionHostEvent;

use crate::host::{CommandEntryState, ExtensionRegistry};
use crate::permissions::PluginPermission;

use super::{
    ExtensionHostMediator, ExtensionServerHandle, ExternalServiceSubscription,
    MAX_PENDING_ACTIONS_PER_PLUGIN, MAX_PENDING_SERVICE_CALLS_PER_PEER,
    MAX_SUBSCRIBERS_PER_SERVICE, OutboundCommand, OutboundPair, PeerEntry, PendingServiceCall,
    ReplyCommand, ReplyPair, ServerInner, ServiceCallOrigin, ServiceEventReceiver,
    ServiceStreamItem,
};

impl ExtensionServerHandle {
    pub fn set_mediator(&self, mediator: Arc<dyn ExtensionHostMediator>) {
        self.send_state(move |inner| {
            inner.mediator = mediator;
        });
    }

    pub fn set_hub(&self, handle: HubHandle, actions: Arc<dyn HubActionHandler>) {
        self.send_state(move |inner| {
            inner.hub = Some((handle, actions));
        });
    }

    pub fn set_require_auth_token(&self, required: bool) {
        self.send_state(move |inner| {
            inner.require_auth_token = required;
        });
    }

    pub fn subscribe_service_stream(
        &self,
        service_id: &str,
        topics: Vec<String>,
    ) -> std::result::Result<ServiceEventReceiver, ProtocolFault> {
        if !valid_service_id(service_id)
            || topics.len() > MAX_SERVICE_TOPICS_PER_SUB
            || topics.iter().any(|t| !valid_service_topic(t))
        {
            return Err(ProtocolFault::new(
                "InvalidArgument",
                "invalid service stream subscription",
            ));
        }
        let service_id_owned = service_id.to_owned();
        let topic_set: std::collections::BTreeSet<String> = topics.into_iter().collect();
        let (tx, rx) = async_channel::bounded::<ServiceStreamItem>(64);
        let tx_sub = tx.clone();
        let (sub_id, initial) =
            self.with_state(move |inner| {
                let subs = inner
                    .external_service_subs
                    .entry(service_id_owned.clone())
                    .or_default();
                if subs.len() >= MAX_SUBSCRIBERS_PER_SERVICE {
                    return Err(ProtocolFault::new(
                        "ResourceExhausted",
                        "external service subscriber limit reached",
                    ));
                }
                let id = inner.next_external_sub_id;
                inner.next_external_sub_id = inner.next_external_sub_id.saturating_add(1);
                subs.push(ExternalServiceSubscription {
                    id,
                    topics: topic_set,
                    tx: tx_sub,
                });
                let active_provider = inner.service_providers.get(&service_id_owned).and_then(
                    |(prov_id, prov_gen)| {
                        inner
                            .peers
                            .get(prov_id)
                            .filter(|p| p.generation == *prov_gen && !p.tx.is_closed())
                            .map(|_| prov_id.clone())
                    },
                );
                Ok((id, active_provider))
            })?;
        if let Some(prov_id) = initial {
            let _ = tx.try_send(ServiceStreamItem::ProviderChanged(ServiceProviderChanged {
                service_id: service_id.to_owned(),
                available: true,
                provider_plugin_id: Some(prov_id),
                host_id: None,
            }));
        }
        Ok(ServiceEventReceiver {
            service_id: service_id.to_owned(),
            id: sub_id,
            rx,
            cmd_tx: self.cmd_tx.clone(),
        })
    }

    pub fn deliver_remote_service_events(&self, host_id: Uuid, mut batch: ServiceEventBatch) {
        let host_id_str = host_id.to_string();
        for ev in &mut batch.events {
            ev.host_id = Some(host_id_str.clone());
        }
        self.send_state(move |inner| {
            let mut by_peer: std::collections::HashMap<
                String,
                (
                    async_channel::Sender<OutboundCommand>,
                    Vec<corvid_protocol::wire::ServiceEventItem>,
                ),
            > = std::collections::HashMap::new();
            for ev in batch.events {
                let key = (host_id, ev.service_id.clone());
                let Some(subs) = inner.remote_service_subscriptions.get(&key) else {
                    continue;
                };
                for sub in subs {
                    if !sub.topics.is_empty() && !sub.topics.contains(&ev.topic) {
                        continue;
                    }
                    if let Some(peer) = inner.peers.get(&sub.plugin_id)
                        && peer.generation == sub.generation
                        && !peer.tx.is_closed()
                    {
                        by_peer
                            .entry(sub.plugin_id.clone())
                            .or_insert_with(|| (peer.tx.clone(), Vec::new()))
                            .1
                            .push(ev.clone());
                    }
                }
            }
            for (_, (tx, events)) in by_peer {
                if !events.is_empty() {
                    let _ =
                        tx.try_send(OutboundCommand::ServiceEvents(ServiceEventBatch { events }));
                }
            }
        });
    }

    pub fn deliver_remote_service_provider_changed(
        &self,
        host_id: Uuid,
        mut changed: ServiceProviderChanged,
    ) {
        changed.host_id = Some(host_id.to_string());
        self.send_state(move |inner| {
            let key = (host_id, changed.service_id.clone());
            let Some(subs) = inner.remote_service_subscriptions.get(&key) else {
                return;
            };
            for sub in subs {
                if let Some(peer) = inner.peers.get(&sub.plugin_id)
                    && peer.generation == sub.generation
                    && !peer.tx.is_closed()
                {
                    let _ = peer
                        .tx
                        .try_send(OutboundCommand::ServiceProviderChanged(changed.clone()));
                }
            }
        });
    }

    pub fn issue_plugin_token(&self, plugin_id: &str) -> String {
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let pid = plugin_id.to_owned();
        let tok = token.clone();
        self.with_state(move |inner| {
            inner.plugin_tokens.insert(pid, tok);
        });
        token
    }

    pub fn revoke_plugin_token(&self, plugin_id: &str) {
        let pid = plugin_id.to_owned();
        self.send_state(move |inner| {
            inner.plugin_tokens.remove(&pid);
        });
    }

    pub fn registry_clone(&self) -> ExtensionRegistry {
        self.with_state(|inner| inner.registry.clone())
    }

    pub fn command_entries(&self) -> Vec<CommandEntryState> {
        self.with_state(|inner| {
            let mut entries = inner.registry.command_entries().to_vec();
            let mut dynamic_plugins: Vec<(&String, &Vec<CommandEntryState>)> = inner
                .dynamic_commands
                .iter()
                .filter(|(plugin_id, _)| {
                    inner
                        .registry
                        .has_permission(plugin_id, PluginPermission::UiCommands)
                })
                .map(|(plugin_id, (_, cmds))| (plugin_id, cmds))
                .collect();
            dynamic_plugins.sort_by_key(|(a, _)| *a);
            for (_, cmds) in dynamic_plugins {
                for cmd in cmds {
                    if let Some(existing) = entries
                        .iter_mut()
                        .find(|e| e.plugin_id == cmd.plugin_id && e.command_id == cmd.command_id)
                    {
                        *existing = cmd.clone();
                    } else {
                        entries.push(cmd.clone());
                    }
                }
            }
            entries
        })
    }

    pub fn replace_registry(&self, registry: ExtensionRegistry) -> HashSet<String> {
        type RetireSender = async_channel::Sender<bool>;
        let (retire_txs, service_outbound, service_replies, retired_connected): (
            Vec<RetireSender>,
            Vec<OutboundPair>,
            Vec<ReplyPair>,
            HashSet<String>,
        ) = self.with_state(move |inner| {
            let retired_ids: HashSet<String> = inner
                .peers
                .keys()
                .filter(|plugin_id| {
                    if !registry.is_enabled(plugin_id) {
                        return true;
                    }
                    let old_manifest = inner
                        .registry
                        .plugins()
                        .iter()
                        .find(|p| p.manifest.id == **plugin_id)
                        .map(|p| &p.manifest);
                    let new_manifest = registry
                        .plugins()
                        .iter()
                        .find(|p| p.manifest.id == **plugin_id)
                        .map(|p| &p.manifest);
                    let grant_changed =
                        inner.registry.grant_scope(plugin_id) != registry.grant_scope(plugin_id);
                    match (old_manifest, new_manifest) {
                        (Some(old_m), Some(new_m)) => {
                            grant_changed
                                || old_m.permissions != new_m.permissions
                                || old_m.provides != new_m.provides
                                || old_m.requires != new_m.requires
                                || old_m.sandbox != new_m.sandbox
                                || old_m.effective_sandbox_profile()
                                    != new_m.effective_sandbox_profile()
                        }
                        _ => true,
                    }
                })
                .cloned()
                .collect();
            inner
                .pending_actions
                .retain(|plugin_id, _| registry.is_enabled(plugin_id));
            let removed_dynamic_ids: Vec<String> = inner
                .dynamic_commands
                .keys()
                .filter(|plugin_id| {
                    !registry.has_permission(plugin_id, PluginPermission::UiCommands)
                })
                .cloned()
                .collect();
            for id in removed_dynamic_ids {
                inner.dynamic_commands.remove(&id);
                let _ = inner
                    .events_tx
                    .try_send(ExtensionHostEvent::CommandsUpdated { plugin_id: id });
            }
            inner.registry = registry;
            let mut retire_txs = Vec::new();
            let mut outbound = Vec::new();
            let mut replies = Vec::new();
            let mut retired_connected = HashSet::new();
            for id in retired_ids {
                if let Some(peer) = inner.peers.remove(&id) {
                    inner.plugin_tokens.remove(&id);
                    let (out, reps) = cleanup_peer_services(inner, &id, peer.generation);
                    outbound.extend(out);
                    replies.extend(reps);
                    retire_txs.push(peer.retire_tx);
                    retired_connected.insert(id.clone());
                    let _ = inner
                        .events_tx
                        .try_send(ExtensionHostEvent::PluginDisconnected { plugin_id: id });
                }
            }
            inner.bump_events();
            (retire_txs, outbound, replies, retired_connected)
        });
        for (tx, cmd) in service_outbound {
            let _ = tx.try_send(cmd);
        }
        for (tx, rep) in service_replies {
            let _ = tx.try_send(rep);
        }
        for tx in retire_txs {
            let _ = tx.try_send(true);
            tx.close();
        }
        retired_connected
    }

    pub fn invoke_or_queue_action(&self, plugin_id: &str, action_id: String) -> Result<bool> {
        let pid = plugin_id.to_owned();
        let dispatch = self.with_state(move |inner| {
            anyhow::ensure!(
                inner.registry.is_enabled(&pid),
                "plugin '{pid}' is not enabled"
            );
            if let Some(peer) = inner.peers.get(&pid).filter(|peer| !peer.tx.is_closed()) {
                Ok(Some((peer.tx.clone(), action_id)))
            } else {
                let queue = inner.pending_actions.entry(pid).or_default();
                if queue.len() >= MAX_PENDING_ACTIONS_PER_PLUGIN {
                    queue.remove(0);
                }
                queue.push(action_id);
                Ok(None)
            }
        })?;
        let Some((tx, action_id)) = dispatch else {
            return Ok(false);
        };
        tx.try_send(OutboundCommand::InvokeAction { action_id })
            .map_err(|_| anyhow::anyhow!("plugin '{plugin_id}' command queue is full or closed"))?;
        Ok(true)
    }

    pub fn is_connected(&self, plugin_id: &str) -> bool {
        let pid = plugin_id.to_owned();
        self.with_state(move |inner| {
            inner
                .peers
                .get(&pid)
                .is_some_and(|peer| !peer.tx.is_closed())
        })
    }

    pub fn retire_plugin(&self, plugin_id: &str) -> Result<()> {
        let pid = plugin_id.to_owned();
        let retire_tx = self
            .with_state(move |inner| inner.peers.get(&pid).map(|peer| peer.retire_tx.clone()))
            .with_context(|| format!("plugin '{plugin_id}' is not connected"))?;
        retire_tx
            .try_send(false)
            .map_err(|_| anyhow::anyhow!("plugin '{plugin_id}' retire queue is full or closed"))
    }

    pub fn retire_all(&self) -> HashSet<String> {
        type PeerSenderList = Vec<(String, async_channel::Sender<bool>)>;
        let (peers, service_outbound, service_replies): (
            PeerSenderList,
            Vec<OutboundPair>,
            Vec<ReplyPair>,
        ) = self.with_state(|inner| {
            let drained: Vec<(String, PeerEntry)> = inner.peers.drain().collect();
            let mut outbound = Vec::new();
            let mut replies = Vec::new();
            let mut peers = Vec::with_capacity(drained.len());
            for (id, peer) in drained {
                inner.plugin_tokens.remove(&id);
                let (out, reps) = cleanup_peer_services(inner, &id, peer.generation);
                outbound.extend(out);
                replies.extend(reps);
                let _ = inner
                    .events_tx
                    .try_send(ExtensionHostEvent::PluginDisconnected {
                        plugin_id: id.clone(),
                    });
                peers.push((id, peer.retire_tx));
            }
            (peers, outbound, replies)
        });
        for (tx, cmd) in service_outbound {
            let _ = tx.try_send(cmd);
        }
        for (tx, rep) in service_replies {
            let _ = tx.try_send(rep);
        }
        let mut notified = HashSet::new();
        for (id, tx) in peers {
            if tx.try_send(true).is_ok() {
                notified.insert(id);
            }
            tx.close();
        }
        notified
    }

    /// Invokes a registered service provider on behalf of the host (or a relayed control client).
    pub async fn call_service_from_host(
        &self,
        caller_plugin_id: &str,
        service_id: &str,
        method: &str,
        payload_json: Vec<u8>,
    ) -> std::result::Result<ServiceResponse, ProtocolFault> {
        if !valid_service_id(service_id)
            || !valid_service_method(method)
            || payload_json.len() > MAX_SERVICE_PAYLOAD_BYTES
        {
            return Err(ProtocolFault::new(
                "InvalidArgument",
                "invalid service call arguments",
            ));
        }

        let call_id = Uuid::new_v4().to_string();
        let (reply_tx, reply_rx) = async_channel::bounded(1);
        let call_id_for_actor = call_id.clone();
        let caller_owned = caller_plugin_id.to_owned();
        let service_owned = service_id.to_owned();
        let method_owned = method.to_owned();
        let (provider_tx, req) = self
            .with_state_async(move |inner| {
                let in_flight = inner
                    .pending_service_calls
                    .values()
                    .filter(|c| matches!(c.origin, ServiceCallOrigin::Host { .. }))
                    .count();
                if in_flight >= MAX_PENDING_SERVICE_CALLS_PER_PEER {
                    return Err(ProtocolFault::new(
                        "ResourceExhausted",
                        "too many concurrent host service calls in flight",
                    ));
                }
                let Some((provider_id, provider_gen)) =
                    inner.service_providers.get(&service_owned).cloned()
                else {
                    return Err(ProtocolFault::new(
                        "ServiceUnavailable",
                        &format!("service '{service_owned}' has no active provider"),
                    ));
                };
                let Some(provider_tx) = inner
                    .peers
                    .get(&provider_id)
                    .filter(|p| p.generation == provider_gen && !p.tx.is_closed())
                    .map(|p| p.tx.clone())
                else {
                    return Err(ProtocolFault::new(
                        "ServiceUnavailable",
                        &format!("provider for '{service_owned}' is not connected"),
                    ));
                };
                inner.pending_service_calls.insert(
                    call_id_for_actor.clone(),
                    PendingServiceCall {
                        origin: ServiceCallOrigin::Host { reply_tx },
                        provider_plugin_id: provider_id,
                        provider_generation: provider_gen,
                    },
                );
                let req = ServiceCallRequest {
                    call_id: call_id_for_actor,
                    caller_plugin_id: caller_owned,
                    service_id: service_owned,
                    method: method_owned,
                    payload_json,
                };
                Ok((provider_tx, req))
            })
            .await?;

        if provider_tx
            .try_send(OutboundCommand::ServiceCall(req))
            .is_err()
        {
            let cid = call_id;
            self.send_state(move |inner| {
                inner.pending_service_calls.remove(&cid);
            });
            return Err(ProtocolFault::new(
                "ResourceExhausted",
                "service provider outbound queue is full",
            ));
        }

        let timeout_handle = self.clone();
        let timeout_call_id = call_id.clone();
        spawn(async move {
            compio::time::sleep(COMMAND_TIMEOUT).await;
            timeout_handle.expire_service_call(&timeout_call_id);
        })
        .detach();

        reply_rx.recv().await.unwrap_or_else(|_| {
            Err(ProtocolFault::new(
                "ServiceUnavailable",
                "service call channel closed",
            ))
        })
    }

    pub(super) fn complete_service_call(
        &self,
        provider_plugin_id: &str,
        provider_generation: Uuid,
        mut resp: ServiceResponse,
    ) {
        if resp.payload_json.len() > MAX_SERVICE_PAYLOAD_BYTES {
            resp.ok = false;
            resp.payload_json.clear();
            resp.error_code = Some("InvalidArgument".to_owned());
            resp.error_message = Some(format!(
                "service response payload exceeds {MAX_SERVICE_PAYLOAD_BYTES} bytes"
            ));
        }
        enum CompletedDelivery {
            Plugin(async_channel::Sender<ReplyCommand>, ReplyCommand),
            Host(
                async_channel::Sender<std::result::Result<ServiceResponse, ProtocolFault>>,
                ServiceResponse,
            ),
        }
        let provider_id = provider_plugin_id.to_owned();
        let delivery = self.with_state(move |inner| {
            let existing = inner.pending_service_calls.get(&resp.call_id)?;
            if existing.provider_plugin_id != provider_id
                || existing.provider_generation != provider_generation
            {
                return None;
            }
            let call = inner
                .pending_service_calls
                .remove(&resp.call_id)
                .expect("checked above");
            match call.origin {
                ServiceCallOrigin::Plugin {
                    caller_plugin_id,
                    caller_generation,
                    caller_request_id,
                } => inner
                    .peers
                    .get(&caller_plugin_id)
                    .filter(|peer| {
                        peer.generation == caller_generation && !peer.reply_tx.is_closed()
                    })
                    .map(|peer| {
                        CompletedDelivery::Plugin(
                            peer.reply_tx.clone(),
                            ReplyCommand {
                                request_id: caller_request_id,
                                body: Box::new(Body::ServiceResponse(resp)),
                            },
                        )
                    }),
                ServiceCallOrigin::Host { reply_tx } => {
                    Some(CompletedDelivery::Host(reply_tx, resp))
                }
            }
        });
        match delivery {
            Some(CompletedDelivery::Plugin(tx, cmd)) => {
                let _ = tx.try_send(cmd);
            }
            Some(CompletedDelivery::Host(tx, resp)) => {
                let _ = tx.try_send(Ok(resp));
            }
            None => {}
        }
    }

    pub(super) fn expire_service_call(&self, call_id: &str) {
        enum ExpiredDelivery {
            Plugin(async_channel::Sender<ReplyCommand>, ReplyCommand),
            Host(
                async_channel::Sender<std::result::Result<ServiceResponse, ProtocolFault>>,
                ProtocolFault,
            ),
        }
        let cid = call_id.to_owned();
        let delivery = self.with_state(move |inner| {
            let call = inner.pending_service_calls.remove(&cid)?;
            let fault = ProtocolFault::new("Timeout", "service call timed out");
            match call.origin {
                ServiceCallOrigin::Plugin {
                    caller_plugin_id,
                    caller_generation,
                    caller_request_id,
                } => inner
                    .peers
                    .get(&caller_plugin_id)
                    .filter(|peer| {
                        peer.generation == caller_generation && !peer.reply_tx.is_closed()
                    })
                    .map(|peer| {
                        ExpiredDelivery::Plugin(
                            peer.reply_tx.clone(),
                            ReplyCommand {
                                request_id: caller_request_id,
                                body: Box::new(Body::Error(fault.into_wire())),
                            },
                        )
                    }),
                ServiceCallOrigin::Host { reply_tx } => {
                    Some(ExpiredDelivery::Host(reply_tx, fault))
                }
            }
        });
        match delivery {
            Some(ExpiredDelivery::Plugin(tx, cmd)) => {
                let _ = tx.try_send(cmd);
            }
            Some(ExpiredDelivery::Host(tx, fault)) => {
                let _ = tx.try_send(Err(fault));
            }
            None => {}
        }
    }
}

pub(super) fn cleanup_peer_services(
    inner: &mut ServerInner,
    plugin_id: &str,
    generation: Uuid,
) -> (Vec<OutboundPair>, Vec<ReplyPair>) {
    let mut outbound = Vec::new();
    let mut replies = Vec::new();
    let owned_services: Vec<String> = inner
        .service_providers
        .iter()
        .filter(|(_, (owner_id, owner_gen))| owner_id == plugin_id && *owner_gen == generation)
        .map(|(svc, _)| svc.clone())
        .collect();
    for svc in owned_services {
        inner.service_providers.remove(&svc);
        let changed = ServiceProviderChanged {
            service_id: svc.clone(),
            available: false,
            provider_plugin_id: None,
            host_id: None,
        };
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

    let failed_call_ids: Vec<String> = inner
        .pending_service_calls
        .iter()
        .filter(|(_, call)| {
            call.provider_plugin_id == plugin_id && call.provider_generation == generation
        })
        .map(|(call_id, _)| call_id.clone())
        .collect();
    for call_id in failed_call_ids {
        if let Some(call) = inner.pending_service_calls.remove(&call_id) {
            let fault = ProtocolFault::new("ServiceUnavailable", "service provider disconnected");
            match call.origin {
                ServiceCallOrigin::Plugin {
                    caller_plugin_id,
                    caller_generation,
                    caller_request_id,
                } => {
                    if let Some(peer) = inner.peers.get(&caller_plugin_id)
                        && peer.generation == caller_generation
                        && !peer.reply_tx.is_closed()
                    {
                        replies.push((
                            peer.reply_tx.clone(),
                            ReplyCommand {
                                request_id: caller_request_id,
                                body: Box::new(Body::Error(fault.into_wire())),
                            },
                        ));
                    }
                }
                ServiceCallOrigin::Host { reply_tx } => {
                    let _ = reply_tx.try_send(Err(fault));
                }
            }
        }
    }

    inner.pending_service_calls.retain(|_, call| {
        !matches!(
            &call.origin,
            ServiceCallOrigin::Plugin {
                caller_plugin_id,
                caller_generation,
                ..
            } if caller_plugin_id == plugin_id && *caller_generation == generation
        )
    });

    for subs in inner.service_subscriptions.values_mut() {
        subs.retain(|sub| !(sub.plugin_id == plugin_id && sub.generation == generation));
    }
    inner
        .service_subscriptions
        .retain(|_, subs| !subs.is_empty());

    let mut dropped_remote = Vec::new();
    for ((host_id, service_id), subs) in &mut inner.remote_service_subscriptions {
        let before = subs.len();
        subs.retain(|sub| !(sub.plugin_id == plugin_id && sub.generation == generation));
        if before != subs.len() && subs.is_empty() {
            dropped_remote.push((*host_id, service_id.clone()));
        }
    }
    inner
        .remote_service_subscriptions
        .retain(|_, subs| !subs.is_empty());
    if !dropped_remote.is_empty() {
        let mediator = Arc::clone(&inner.mediator);
        let caller = plugin_id.to_owned();
        let _ = std::thread::Builder::new()
            .name("corvid-remote-unsub".into())
            .spawn(move || {
                for (host_id, service_id) in dropped_remote {
                    let _ = mediator.unsubscribe_remote_service(&caller, host_id, &service_id);
                }
            });
    }

    let removed_commands = inner
        .dynamic_commands
        .get(plugin_id)
        .is_some_and(|(cmd_gen, _)| *cmd_gen == generation);
    if removed_commands {
        inner.dynamic_commands.remove(plugin_id);
        let _ = inner
            .events_tx
            .try_send(ExtensionHostEvent::CommandsUpdated {
                plugin_id: plugin_id.to_owned(),
            });
    }

    (outbound, replies)
}
