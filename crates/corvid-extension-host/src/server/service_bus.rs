use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{Context, Result};
use corvid_hub::{HubActionHandler, HubHandle};

use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{ServiceProviderChanged, ServiceResponse};
use corvid_protocol::{MAX_SERVICE_PAYLOAD_BYTES, ProtocolFault};
use uuid::Uuid;

use super::ExtensionHostEvent;

use crate::host::{ExtensionRegistry, ToolbarItemState};

use super::{
    ExtensionHostMediator, ExtensionServerHandle, MAX_PENDING_ACTIONS_PER_PLUGIN, OutboundCommand,
    OutboundPair, PeerEntry, ReplyCommand, ReplyPair, ServerInner,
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

    pub fn get_or_issue_plugin_token(&self, plugin_id: &str) -> String {
        let mut inner = self.inner.lock().unwrap();
        if let Some(existing) = inner.plugin_tokens.get(plugin_id) {
            return existing.clone();
        }
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        inner
            .plugin_tokens
            .insert(plugin_id.to_owned(), token.clone());
        token
    }

    pub fn revoke_plugin_token(&self, plugin_id: &str) {
        self.inner.lock().unwrap().plugin_tokens.remove(plugin_id);
    }

    pub fn with_registry<R>(&self, f: impl FnOnce(&mut ExtensionRegistry) -> R) -> R {
        let mut inner = self.inner.lock().unwrap();
        f(&mut inner.registry)
    }

    pub fn registry_clone(&self) -> ExtensionRegistry {
        self.inner.lock().unwrap().registry.clone()
    }

    pub fn replace_registry(&self, mut registry: ExtensionRegistry) -> HashSet<String> {
        type RetireSender = async_channel::Sender<(Option<String>, bool)>;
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
                    match (old_manifest, new_manifest) {
                        (Some(old_m), Some(new_m)) => {
                            old_m.permissions != new_m.permissions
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
            let connected: HashSet<String> = inner
                .peers
                .iter()
                .filter(|(id, peer)| !peer.tx.is_closed() && !retired_ids.contains(*id))
                .map(|(id, _)| id.clone())
                .collect();
            registry.preserve_live_toolbar_items_from(&inner.registry, &connected);
            inner
                .pending_actions
                .retain(|plugin_id, _| registry.is_enabled(plugin_id));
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
            (retire_txs, outbound, replies, retired_connected)
        };
        for (tx, cmd) in service_outbound {
            let _ = tx.try_send(cmd);
        }
        for (tx, rep) in service_replies {
            let _ = tx.try_send(rep);
        }
        for tx in retire_txs {
            let _ = tx.try_send((None, true));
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

    pub fn registry_snapshot(&self) -> Vec<ToolbarItemState> {
        self.inner.lock().unwrap().registry.toolbar_items().to_vec()
    }

    pub fn is_connected(&self, plugin_id: &str) -> bool {
        let inner = self.inner.lock().unwrap();
        inner
            .peers
            .get(plugin_id)
            .is_some_and(|peer| !peer.tx.is_closed())
    }

    pub fn invoke_action(&self, plugin_id: &str, action_id: String) -> Result<()> {
        self.send_to(plugin_id, OutboundCommand::InvokeAction { action_id })
    }

    pub fn open_surface(
        &self,
        plugin_id: &str,
        host_id: Option<String>,
        controller_id: Option<String>,
        register_desktop: bool,
    ) -> Result<()> {
        self.send_to(
            plugin_id,
            OutboundCommand::OpenSurface {
                host_id,
                controller_id,
                register_desktop,
            },
        )
    }

    pub fn retire_plugin(&self, plugin_id: &str, controller_id: Option<String>) -> Result<()> {
        let retire_tx = {
            let inner = self.inner.lock().unwrap();
            inner
                .peers
                .get(plugin_id)
                .map(|peer| peer.retire_tx.clone())
                .with_context(|| format!("plugin '{plugin_id}' is not connected"))?
        };
        retire_tx
            .try_send((controller_id, false))
            .map_err(|_| anyhow::anyhow!("plugin '{plugin_id}' retire queue is full or closed"))
    }

    pub fn retire_all(&self) -> HashSet<String> {
        type PeerSenderList = Vec<(String, async_channel::Sender<(Option<String>, bool)>)>;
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
            if tx.try_send((None, true)).is_ok() {
                notified.insert(id);
            }
            tx.close();
        }
        notified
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
        let outbound = {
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
            inner
                .peers
                .get(&call.caller_plugin_id)
                .filter(|peer| {
                    peer.generation == call.caller_generation && !peer.reply_tx.is_closed()
                })
                .map(|peer| {
                    (
                        peer.reply_tx.clone(),
                        ReplyCommand {
                            request_id: call.caller_request_id,
                            body: Box::new(Body::ServiceResponse(resp)),
                        },
                    )
                })
        };
        if let Some((tx, cmd)) = outbound {
            let _ = tx.try_send(cmd);
        }
    }

    pub(super) fn expire_service_call(&self, call_id: &str) {
        let outbound = {
            let mut inner = self.inner.lock().unwrap();
            let Some(call) = inner.pending_service_calls.remove(call_id) else {
                return;
            };
            inner
                .peers
                .get(&call.caller_plugin_id)
                .filter(|peer| {
                    peer.generation == call.caller_generation && !peer.reply_tx.is_closed()
                })
                .map(|peer| {
                    (
                        peer.reply_tx.clone(),
                        ReplyCommand {
                            request_id: call.caller_request_id,
                            body: Box::new(Body::Error(
                                ProtocolFault::new("Timeout", "service call timed out").into_wire(),
                            )),
                        },
                    )
                })
        };
        if let Some((tx, cmd)) = outbound {
            let _ = tx.try_send(cmd);
        }
    }

    pub(super) fn send_to(&self, plugin_id: &str, cmd: OutboundCommand) -> Result<()> {
        let tx = {
            let inner = self.inner.lock().unwrap();
            inner
                .peers
                .get(plugin_id)
                .map(|peer| peer.tx.clone())
                .with_context(|| format!("plugin '{plugin_id}' is not connected"))?
        };
        tx.try_send(cmd)
            .map_err(|_| anyhow::anyhow!("plugin '{plugin_id}' command queue is full or closed"))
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
        if let Some(call) = inner.pending_service_calls.remove(&call_id)
            && let Some(peer) = inner.peers.get(&call.caller_plugin_id)
            && peer.generation == call.caller_generation
            && !peer.reply_tx.is_closed()
        {
            replies.push((
                peer.reply_tx.clone(),
                ReplyCommand {
                    request_id: call.caller_request_id,
                    body: Box::new(Body::Error(
                        ProtocolFault::new("ServiceUnavailable", "service provider disconnected")
                            .into_wire(),
                    )),
                },
            ));
        }
    }

    inner.pending_service_calls.retain(|_, call| {
        !(call.caller_plugin_id == plugin_id && call.caller_generation == generation)
    });

    for subs in inner.service_subscriptions.values_mut() {
        subs.retain(|sub| !(sub.plugin_id == plugin_id && sub.generation == generation));
    }
    inner
        .service_subscriptions
        .retain(|_, subs| !subs.is_empty());

    (outbound, replies)
}
