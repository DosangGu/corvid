use std::collections::BTreeSet;
use std::sync::Arc;

use anyhow::{Context, Result};
use compio::runtime::CancelToken;
#[cfg(windows)]
use compio::runtime::FutureExt as _;
use compio::time::timeout;
use corvid_hub::HubHandle;
use corvid_protocol::local::{AcceptOptions, accept_session};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{InvokePluginAction, PluginRegistered, RetirePlugin};
use corvid_protocol::{
    COMMAND_TIMEOUT, DESKTOP_FOCUS_TARGET_CAPABILITY, EXTENSION_CONFIG_READ_CAPABILITY,
    EXTENSION_DECLARATIVE_UI_CAPABILITY, EXTENSION_HOST_CAPABILITY,
    EXTENSION_PLUGIN_PANES_CAPABILITY, EXTENSION_SERVICE_BUS_CAPABILITY, HUB_ACTIONS_CAPABILITY,
    HUB_EVENTS_CAPABILITY, PeerRole, ProtocolFault,
};
use uuid::Uuid;

use crate::permissions::PluginPermission;

use super::rpc::{handle_rpc, send_reply};
use super::service_bus::cleanup_peer_services;
use super::{
    ExtensionHostEvent, ExtensionServerHandle, ExtensionServerStream, OUTBOUND_QUEUE_LIMIT,
    OutboundCommand, OutboundPair, PeerEntry, ReplyCommand, ReplyPair,
};

pub(super) async fn serve_peer(
    stream: ExtensionServerStream,
    host_id: &str,
    epoch: &str,
    handle: ExtensionServerHandle,
    cancel: CancelToken,
) -> Result<()> {
    let peer_pid = corvid_protocol::local::server_peer_pid(&stream).ok();
    let accepted = match accept_session(
        stream,
        AcceptOptions::new(
            PeerRole::Extension,
            host_id,
            epoch,
            &[
                EXTENSION_HOST_CAPABILITY,
                EXTENSION_SERVICE_BUS_CAPABILITY,
                EXTENSION_PLUGIN_PANES_CAPABILITY,
                EXTENSION_DECLARATIVE_UI_CAPABILITY,
                EXTENSION_CONFIG_READ_CAPABILITY,
                DESKTOP_FOCUS_TARGET_CAPABILITY,
                HUB_EVENTS_CAPABILITY,
                HUB_ACTIONS_CAPABILITY,
            ],
        ),
    )
    .await
    {
        Ok(accepted) => accepted,
        Err(_) => return Ok(()),
    };
    let session = accepted.session;
    let mut reader = accepted.reader;
    let mut writer = accepted.writer;

    // First message must be RegisterPlugin.
    let reg_req = timeout(COMMAND_TIMEOUT, reader.next_envelope())
        .await
        .context("RegisterPlugin timed out")??
        .context("missing RegisterPlugin")?;
    let reg_req_id = reg_req.request_id.clone();
    let reg = match session.validate_request(&reg_req) {
        Ok(Body::RegisterPlugin(reg)) => reg,
        Ok(_) => {
            let fault = ProtocolFault::new("InvalidArgument", "first RPC must be RegisterPlugin");
            send_reply(
                &session,
                &mut writer,
                reg_req_id,
                Body::Error(fault.into_wire()),
            )
            .await?;
            return Ok(());
        }
        Err(fault) => {
            send_reply(
                &session,
                &mut writer,
                reg_req_id,
                Body::Error(fault.into_wire()),
            )
            .await?;
            return Ok(());
        }
    };

    fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
        if a.len() != b.len() {
            return false;
        }
        let mut diff = 0u8;
        for (&x, &y) in a.iter().zip(b.iter()) {
            diff |= x ^ y;
        }
        diff == 0
    }

    let plugin_id = reg.plugin_id.clone();
    let generation = Uuid::new_v4();
    let (cmd_tx, cmd_rx) = async_channel::bounded(OUTBOUND_QUEUE_LIMIT);
    let (retire_tx, retire_rx) = async_channel::bounded::<bool>(4);
    let (reply_tx, reply_rx) = async_channel::unbounded::<ReplyCommand>();
    enum RegistrationDecision {
        Accepted {
            granted: Vec<PluginPermission>,
            pending_actions: Vec<String>,
            cleanup_outbound: Vec<OutboundPair>,
            cleanup_replies: Vec<ReplyPair>,
            replaced_peer_retire_tx: Option<async_channel::Sender<bool>>,
        },
        Unauthorized,
        Disabled,
        Unknown,
    }
    let reg_plugin_id = plugin_id.clone();
    let reg_cmd_tx = cmd_tx.clone();
    let reg_reply_tx = reply_tx.clone();
    let requested_permissions = reg.requested_permissions.clone();
    let auth_token = reg.auth_token.clone();
    let decision = handle
        .with_state_async(move |inner| {
            let manifest_perms = inner
                .registry
                .plugins()
                .iter()
                .find(|p| p.manifest.id == reg_plugin_id)
                .map(|p| p.manifest.permissions.clone());
            match manifest_perms {
                None => RegistrationDecision::Unknown,
                Some(_) if !inner.registry.is_enabled(&reg_plugin_id) => {
                    RegistrationDecision::Disabled
                }
                Some(manifest_perms) => {
                    let expected_token = inner
                        .plugin_tokens
                        .get(&reg_plugin_id)
                        .map(String::as_bytes);
                    let token_ok = match (inner.require_auth_token, expected_token) {
                        (_, Some(expected)) => auth_token.as_deref().is_some_and(|provided| {
                            constant_time_eq(provided.as_bytes(), expected)
                        }),
                        (true, None) => false,
                        (false, None) => true,
                    };
                    if !token_ok {
                        RegistrationDecision::Unauthorized
                    } else {
                        let granted: Vec<PluginPermission> = if requested_permissions.is_empty() {
                            manifest_perms.iter().copied().collect()
                        } else {
                            manifest_perms
                                .iter()
                                .copied()
                                .filter(|perm| {
                                    requested_permissions.iter().any(|r| r == perm.as_str())
                                })
                                .collect()
                        };
                        let old_peer = inner.peers.insert(
                            reg_plugin_id.clone(),
                            PeerEntry {
                                generation,
                                tx: reg_cmd_tx,
                                retire_tx,
                                reply_tx: reg_reply_tx,
                            },
                        );
                        let (cleanup_outbound, cleanup_replies, replaced_peer_retire_tx) =
                            if let Some(old) = old_peer {
                                let (out, reps) =
                                    cleanup_peer_services(inner, &reg_plugin_id, old.generation);
                                (out, reps, Some(old.retire_tx))
                            } else {
                                (Vec::new(), Vec::new(), None)
                            };
                        let pending_actions = inner
                            .pending_actions
                            .remove(&reg_plugin_id)
                            .unwrap_or_default();
                        let _ = inner
                            .events_tx
                            .try_send(ExtensionHostEvent::PluginConnected {
                                plugin_id: reg_plugin_id,
                                granted_permissions: granted.clone(),
                            });
                        RegistrationDecision::Accepted {
                            granted,
                            pending_actions,
                            cleanup_outbound,
                            cleanup_replies,
                            replaced_peer_retire_tx,
                        }
                    }
                }
            }
        })
        .await;
    let (granted, pending_actions, cleanup_outbound, cleanup_replies, replaced_peer_retire_tx) =
        match decision {
            RegistrationDecision::Accepted {
                granted,
                pending_actions,
                cleanup_outbound,
                cleanup_replies,
                replaced_peer_retire_tx,
            } => (
                granted,
                pending_actions,
                cleanup_outbound,
                cleanup_replies,
                replaced_peer_retire_tx,
            ),
            RegistrationDecision::Unauthorized => {
                let fault = ProtocolFault::new(
                    "Unauthorized",
                    "invalid or missing plugin authentication token",
                );
                send_reply(
                    &session,
                    &mut writer,
                    reg_req_id,
                    Body::Error(fault.into_wire()),
                )
                .await?;
                return Ok(());
            }
            RegistrationDecision::Disabled => {
                let fault = ProtocolFault::new(
                    "PluginDisabled",
                    &format!("plugin '{plugin_id}' is disabled"),
                );
                send_reply(
                    &session,
                    &mut writer,
                    reg_req_id,
                    Body::Error(fault.into_wire()),
                )
                .await?;
                return Ok(());
            }
            RegistrationDecision::Unknown => {
                let fault =
                    ProtocolFault::new("UnknownPlugin", &format!("unknown plugin '{plugin_id}'"));
                send_reply(
                    &session,
                    &mut writer,
                    reg_req_id,
                    Body::Error(fault.into_wire()),
                )
                .await?;
                return Ok(());
            }
        };
    let granted_set: BTreeSet<PluginPermission> = granted.iter().copied().collect();

    for (tx, cmd) in cleanup_outbound {
        let _ = tx.try_send(cmd);
    }
    for (tx, rep) in cleanup_replies {
        let _ = tx.try_send(rep);
    }
    if let Some(old_retire_tx) = replaced_peer_retire_tx {
        let _ = old_retire_tx.try_send(true);
        old_retire_tx.close();
    }

    send_reply(
        &session,
        &mut writer,
        reg_req_id,
        Body::PluginRegistered(PluginRegistered {
            plugin_id: plugin_id.clone(),
            granted_permissions: granted.iter().map(|p| p.as_str().to_owned()).collect(),
        }),
    )
    .await?;

    for action_id in pending_actions {
        let _ = cmd_tx.try_send(OutboundCommand::InvokeAction { action_id });
    }

    let (in_tx, in_rx) = async_channel::bounded::<Option<corvid_protocol::wire::Envelope>>(8);
    #[cfg(windows)]
    let reader_cancel = CancelToken::new();
    #[cfg(windows)]
    let mut reader_task = {
        let reader_task_cancel = reader_cancel.clone();
        corvid_async::task::spawn(async move {
            while let Ok(Some(env)) = reader
                .next_envelope()
                .with_cancel(reader_task_cancel.clone())
                .await
            {
                if in_tx.send(Some(env)).await.is_err() {
                    return;
                }
            }
            let _ = in_tx.send(None).await;
        })
    };
    #[cfg(not(windows))]
    let reader_task = corvid_async::task::spawn(async move {
        while let Ok(Some(env)) = reader.next_envelope().await {
            if in_tx.send(Some(env)).await.is_err() {
                return;
            }
        }
        let _ = in_tx.send(None).await;
    });

    let mut hub_sub: Option<(
        HubHandle,
        Arc<std::sync::atomic::AtomicU64>,
        corvid_async::task::JoinHandle<()>,
    )> = None;
    let mut next_server_req: u64 = 1;
    loop {
        corvid_async::select! {
            biased;
            _ = cancel.clone().wait() => {
                break;
            }
            retire = retire_rx.recv() => {
                let close_session = retire.unwrap_or(true);
                let req_id = format!("ext-host-{next_server_req}");
                next_server_req += 1;
                let body = Body::RetirePlugin(RetirePlugin {
                    plugin_id: plugin_id.clone(),
                });
                let _ = send_reply(&session, &mut writer, Some(req_id), body).await;
                if close_session {
                    break;
                }
            }
            incoming = in_rx.recv() => {
                let Ok(Some(envelope)) = incoming else {
                    break;
                };
                if matches!(envelope.body, Some(Body::PluginRetired(_))) {
                    if session.validate_scope(&envelope).is_err() {
                        break;
                    }
                    continue;
                }
                if matches!(envelope.body, Some(Body::ServiceResponse(_))) {
                    if session.validate_scope(&envelope).is_err() {
                        break;
                    }
                    if let Some(Body::ServiceResponse(resp)) = envelope.body {
                        handle.complete_service_call(&plugin_id, generation, resp);
                    }
                    continue;
                }
                let request_id = envelope.request_id.clone();
                let body = match session.validate_request(&envelope) {
                    Ok(body) => body,
                    Err(fault) => {
                        if send_reply(&session, &mut writer, request_id, Body::Error(fault.into_wire()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        continue;
                    }
                };
                if let Some(reply_body) = handle_rpc(
                    &handle,
                    &cmd_tx,
                    &reply_tx,
                    &mut hub_sub,
                    &plugin_id,
                    generation,
                    peer_pid,
                    &granted_set,
                    request_id.clone(),
                    body.clone(),
                )
                .await
                    && send_reply(&session, &mut writer, request_id, reply_body)
                        .await
                        .is_err()
                {
                    break;
                }
            }
            reply = reply_rx.recv() => {
                let Ok(ReplyCommand { request_id, body }) = reply else {
                    break;
                };
                if send_reply(&session, &mut writer, request_id, *body).await.is_err() {
                    break;
                }
            }
            outbound = cmd_rx.recv() => {
                let Ok(cmd) = outbound else {
                    break;
                };
                let req_id = format!("ext-host-{next_server_req}");
                next_server_req += 1;
                let body = match cmd {
                    OutboundCommand::InvokeAction { action_id } => {
                        Body::InvokePluginAction(InvokePluginAction {
                            plugin_id: plugin_id.clone(),
                            action_id,
                        })
                    }
                    OutboundCommand::ServiceCall(req) => Body::ServiceCallRequest(req),
                    OutboundCommand::ServiceEvents(batch) => Body::ServiceEventBatch(batch),
                    OutboundCommand::HubEvents(batch) => Body::HubEventBatch(batch),
                    OutboundCommand::ServiceProviderChanged(changed) => {
                        Body::ServiceProviderChanged(changed)
                    }
                    OutboundCommand::AttachPluginPane(attach) => Body::AttachPluginPane(attach),
                    OutboundCommand::DetachPluginPane(detach) => Body::DetachPluginPane(detach),
                    OutboundCommand::ConfigurePaneSurface(cfg) => Body::ConfigurePaneSurface(cfg),
                    OutboundCommand::PaneFrameAck(ack) => Body::PaneFrameAck(ack),
                    OutboundCommand::PaneInputEvent(input) => Body::PaneInputEvent(input),
                    OutboundCommand::UiActionEvent(ev) => Body::UiActionEvent(ev),
                };
                if send_reply(&session, &mut writer, Some(req_id), body)
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    }
    if let Some((hub, sub_id, task)) = hub_sub.take() {
        hub.unsubscribe(sub_id.load(std::sync::atomic::Ordering::Acquire));
        task.abort();
        let _ = task.await;
    }
    drop(in_rx);
    #[cfg(windows)]
    {
        reader_cancel.cancel();
        if timeout(std::time::Duration::from_millis(200), &mut reader_task)
            .await
            .is_err()
        {
            reader_task.abort();
            let _ = reader_task.await;
        }
    }
    #[cfg(not(windows))]
    {
        reader_task.abort();
        let _ = reader_task.await;
    }
    drop(writer);

    let (disconnect_outbound, disconnect_replies) = handle
        .with_state_async(move |inner| {
            if inner
                .peers
                .get(&plugin_id)
                .is_some_and(|peer| peer.generation == generation)
            {
                inner.peers.remove(&plugin_id);
                inner.mounted_panes.retain(|_, state| {
                    !(state.plugin_id == plugin_id && state.peer_generation == generation)
                });
                let (outbound, replies) = cleanup_peer_services(inner, &plugin_id, generation);
                let _ = inner
                    .events_tx
                    .try_send(ExtensionHostEvent::PluginDisconnected { plugin_id });
                inner.bump_events();
                (outbound, replies)
            } else {
                (Vec::new(), Vec::new())
            }
        })
        .await;
    for (tx, cmd) in disconnect_outbound {
        let _ = tx.try_send(cmd);
    }
    for (tx, rep) in disconnect_replies {
        let _ = tx.try_send(rep);
    }
    Ok(())
}
