use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{Context, Result};
use compio::runtime::spawn;
use corvid_hub::{HubActionHandler, HubHandle};

use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{ServiceCallRequest, ServiceProviderChanged, ServiceResponse};
use corvid_protocol::{
    COMMAND_TIMEOUT, MAX_SERVICE_PAYLOAD_BYTES, ProtocolFault, valid_service_id,
    valid_service_method,
};
use uuid::Uuid;

use super::ExtensionHostEvent;

use crate::host::{CommandEntryState, ExtensionRegistry};
use crate::permissions::PluginPermission;

use super::{
    ExtensionHostMediator, ExtensionServerHandle, MAX_PENDING_ACTIONS_PER_PLUGIN,
    MAX_PENDING_SERVICE_CALLS_PER_PEER, OutboundCommand, OutboundPair, PeerEntry,
    PendingServiceCall, ReplyCommand, ReplyPair, ServerInner, ServiceCallOrigin,
};

impl ExtensionServerHandle {
    pub fn set_mediator(&self, mediator: Arc<dyn ExtensionHostMediator>) {
        self.inner.lock().unwrap().mediator = mediator;
    }

    pub fn set_hub(&self, handle: HubHandle, actions: Arc<dyn HubActionHandler>) {
        self.inner.lock().unwrap().hub = Some((handle, actions));
    }

    pub fn set_require_auth_token(&self, required: bool) {
        self.inner.lock().unwrap().require_auth_token = required;
    }

    pub fn issue_plugin_token(&self, plugin_id: &str) -> String {
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        self.inner
            .lock()
            .unwrap()
            .plugin_tokens
            .insert(plugin_id.to_owned(), token.clone());
        token
    }

    pub fn revoke_plugin_token(&self, plugin_id: &str) {
        self.inner.lock().unwrap().plugin_tokens.remove(plugin_id);
    }

    pub fn registry_clone(&self) -> ExtensionRegistry {
        self.inner.lock().unwrap().registry.clone()
    }

    pub fn command_entries(&self) -> Vec<CommandEntryState> {
        let inner = self.inner.lock().unwrap();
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
    }

    pub fn replace_registry(&self, registry: ExtensionRegistry) -> HashSet<String> {
        type RetireSender = async_channel::Sender<bool>;
        let (retire_txs, service_outbound, service_replies, retired_connected): (
            Vec<RetireSender>,
            Vec<OutboundPair>,
            Vec<ReplyPair>,
            HashSet<String>,
        ) = {
            let mut inner = self.inner.lock().unwrap();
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
                    let (out, reps) = cleanup_peer_services(&mut inner, &id, peer.generation);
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
        };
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
        let tx = {
            let mut inner = self.inner.lock().unwrap();
            anyhow::ensure!(
                inner.registry.is_enabled(plugin_id),
                "plugin '{plugin_id}' is not enabled"
            );
            if let Some(peer) = inner
                .peers
                .get(plugin_id)
                .filter(|peer| !peer.tx.is_closed())
            {
                Some(peer.tx.clone())
            } else {
                let queue = inner
                    .pending_actions
                    .entry(plugin_id.to_owned())
                    .or_default();
                if queue.len() >= MAX_PENDING_ACTIONS_PER_PLUGIN {
                    queue.remove(0);
                }
                queue.push(action_id);
                return Ok(false);
            }
        };
        if let Some(tx) = tx {
            tx.try_send(OutboundCommand::InvokeAction { action_id })
                .map_err(|_| {
                    anyhow::anyhow!("plugin '{plugin_id}' command queue is full or closed")
                })?;
        }
        Ok(true)
    }

    pub fn is_connected(&self, plugin_id: &str) -> bool {
        let inner = self.inner.lock().unwrap();
        inner
            .peers
            .get(plugin_id)
            .is_some_and(|peer| !peer.tx.is_closed())
    }

    pub fn retire_plugin(&self, plugin_id: &str) -> Result<()> {
        let retire_tx = {
            let inner = self.inner.lock().unwrap();
            inner
                .peers
                .get(plugin_id)
                .map(|peer| peer.retire_tx.clone())
                .with_context(|| format!("plugin '{plugin_id}' is not connected"))?
        };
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
        ) = {
            let mut inner = self.inner.lock().unwrap();
            let drained: Vec<(String, PeerEntry)> = inner.peers.drain().collect();
            let mut outbound = Vec::new();
            let mut replies = Vec::new();
            let mut peers = Vec::with_capacity(drained.len());
            for (id, peer) in drained {
                inner.plugin_tokens.remove(&id);
                let (out, reps) = cleanup_peer_services(&mut inner, &id, peer.generation);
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
        };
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
        let (provider_tx, req) = {
            let mut inner = self.inner.lock().unwrap();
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
                inner.service_providers.get(service_id).cloned()
            else {
                return Err(ProtocolFault::new(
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
                return Err(ProtocolFault::new(
                    "ServiceUnavailable",
                    &format!("provider for '{service_id}' is not connected"),
                ));
            };
            inner.pending_service_calls.insert(
                call_id.clone(),
                PendingServiceCall {
                    origin: ServiceCallOrigin::Host { reply_tx },
                    provider_plugin_id: provider_id,
                    provider_generation: provider_gen,
                },
            );
            let req = ServiceCallRequest {
                call_id: call_id.clone(),
                caller_plugin_id: caller_plugin_id.to_owned(),
                service_id: service_id.to_owned(),
                method: method.to_owned(),
                payload_json,
            };
            (provider_tx, req)
        };

        if provider_tx
            .try_send(OutboundCommand::ServiceCall(req))
            .is_err()
        {
            self.inner
                .lock()
                .unwrap()
                .pending_service_calls
                .remove(&call_id);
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
        let delivery = {
            let mut inner = self.inner.lock().unwrap();
            let Some(existing) = inner.pending_service_calls.get(&resp.call_id) else {
                return;
            };
            if existing.provider_plugin_id != provider_plugin_id
                || existing.provider_generation != provider_generation
            {
                return;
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
        };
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
        let delivery = {
            let mut inner = self.inner.lock().unwrap();
            let Some(call) = inner.pending_service_calls.remove(call_id) else {
                return;
            };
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
        };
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
                        OutboundCommand::ServiceProviderChanged(ServiceProviderChanged {
                            service_id: svc.clone(),
                            available: false,
                            provider_plugin_id: None,
                        }),
                    ));
                }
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
