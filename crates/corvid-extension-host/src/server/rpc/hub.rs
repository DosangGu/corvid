use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use corvid_hub::{
    HubActionHandler, HubHandle, MAX_HUB_EVENTS_PER_BATCH, SubscriberEvent, wire as hub_wire,
};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    HubActionResult, HubEventBatch, HubFocusTerminal, HubHostList, HubTerminalList, HubTopic,
    ListHubTerminals, SubscribeHubEvents,
};
use uuid::Uuid;

use crate::permissions::PluginPermission;
use crate::server::{ExtensionServerHandle, OutboundCommand};

use super::{RpcContext, RpcResult, err_body, fault_body};

type ScopedHubHandle = (HubHandle, Arc<dyn HubActionHandler>, Option<BTreeSet<Uuid>>);

fn host_allowed(allowed_hosts: &Option<BTreeSet<Uuid>>, host_id: Uuid) -> bool {
    allowed_hosts
        .as_ref()
        .is_none_or(|allowed| allowed.contains(&host_id))
}

fn hub_event_host_id(event: &corvid_hub::HubEvent) -> Uuid {
    match event {
        corvid_hub::HubEvent::HostStateChanged(record) => record.host_id,
        corvid_hub::HubEvent::TerminalUpserted(record) => record.key.host_id,
        corvid_hub::HubEvent::TerminalRemoved(key) => key.host_id,
    }
}

fn redact_hub_events(
    events: Vec<corvid_hub::HubEvent>,
    allow_user_vars: bool,
    allow_terminal_process: bool,
    allowed_hosts: Option<&BTreeSet<Uuid>>,
) -> Vec<corvid_hub::HubEvent> {
    if allow_user_vars && allow_terminal_process && allowed_hosts.is_none() {
        return events;
    }
    events
        .into_iter()
        .filter(|event| {
            allowed_hosts.is_none_or(|allowed| allowed.contains(&hub_event_host_id(event)))
        })
        .map(|event| match event {
            corvid_hub::HubEvent::TerminalUpserted(mut term)
                if !allow_user_vars || !allow_terminal_process =>
            {
                if !allow_user_vars {
                    term.user_vars.clear();
                }
                if !allow_terminal_process {
                    term.process = None;
                }
                corvid_hub::HubEvent::TerminalUpserted(term)
            }
            other => other,
        })
        .collect()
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
    let pid = plugin_id.to_owned();
    handle.with_state(move |inner| inner.registry.has_permission(&pid, permission))
}

fn authorize_hub_scoped(
    handle: &ExtensionServerHandle,
    plugin_id: &str,
    granted: &BTreeSet<PluginPermission>,
    permission: PluginPermission,
) -> Option<ScopedHubHandle> {
    if !granted.contains(&permission) {
        return None;
    }
    let pid = plugin_id.to_owned();
    handle.with_state(move |inner| {
        if !inner.registry.has_permission(&pid, permission) {
            return None;
        }
        let allowed_hosts = inner
            .registry
            .effective_grant_scope(&pid)
            .allowed_host_uuids();
        inner
            .hub
            .as_ref()
            .map(|(h, a)| (h.clone(), Arc::clone(a), allowed_hosts))
    })
}

pub(super) fn list_hub_hosts(ctx: &RpcContext<'_>) -> Option<Body> {
    let Some((hub, _, allowed_hosts)) = authorize_hub_scoped(
        ctx.handle,
        ctx.plugin_id,
        ctx.granted,
        PluginPermission::ReadHosts,
    ) else {
        return Some(fault_body(
            "PermissionDenied",
            "plugin lacks read.hosts permission",
        ));
    };
    let hosts = hub
        .hosts()
        .iter()
        .filter(|host| host_allowed(&allowed_hosts, host.host_id))
        .map(hub_wire::host_to_wire)
        .collect();
    Some(Body::HubHostList(HubHostList { hosts }))
}

pub(super) fn list_hub_terminals(ctx: &RpcContext<'_>, query: ListHubTerminals) -> Option<Body> {
    let Some((hub, _, allowed_hosts)) = authorize_hub_scoped(
        ctx.handle,
        ctx.plugin_id,
        ctx.granted,
        PluginPermission::ReadTerminals,
    ) else {
        return Some(fault_body(
            "PermissionDenied",
            "plugin lacks read.terminals permission",
        ));
    };
    let filter = match query.host_id.as_deref() {
        Some(raw) => match Uuid::parse_str(raw) {
            Ok(id) => {
                if !host_allowed(&allowed_hosts, id) {
                    return Some(fault_body(
                        "PermissionDenied",
                        &format!(
                            "plugin '{}' is not authorized for host '{id}'",
                            ctx.plugin_id
                        ),
                    ));
                }
                Some(id)
            }
            Err(_) => return Some(fault_body("InvalidArgument", "invalid host_id")),
        },
        None => None,
    };
    let allow_user_vars = has_hub_perm(
        ctx.handle,
        ctx.plugin_id,
        ctx.granted,
        PluginPermission::ReadUserVars,
    );
    let allow_terminal_process = has_hub_perm(
        ctx.handle,
        ctx.plugin_id,
        ctx.granted,
        PluginPermission::ReadTerminalProcess,
    );
    let raw_terminals: Vec<_> = hub
        .terminals(filter)
        .into_iter()
        .filter(|term| host_allowed(&allowed_hosts, term.key.host_id))
        .map(|mut term| {
            if !allow_user_vars {
                term.user_vars.clear();
            }
            if !allow_terminal_process {
                term.process = None;
            }
            hub_wire::terminal_to_wire(&term)
        })
        .collect();
    let terminals = hub_wire::budget_terminal_list(raw_terminals, 1024);
    Some(Body::HubTerminalList(HubTerminalList { terminals }))
}

pub(super) fn hub_focus_terminal(ctx: &RpcContext<'_>, req: HubFocusTerminal) -> Option<Body> {
    let Some((_, actions, allowed_hosts)) = authorize_hub_scoped(
        ctx.handle,
        ctx.plugin_id,
        ctx.granted,
        PluginPermission::ActionFocus,
    ) else {
        return Some(fault_body(
            "PermissionDenied",
            "plugin lacks action.focus permission",
        ));
    };
    let target = match hub_wire::focus_terminal_from_wire(&req) {
        Ok(target) => target,
        Err(_) => {
            return Some(Body::HubActionResult(HubActionResult {
                ok: false,
                error_code: Some("InvalidArgument".to_owned()),
                error_message: Some("invalid HubFocusTerminal target".to_owned()),
            }));
        }
    };
    if !host_allowed(&allowed_hosts, target.host_id) {
        return Some(fault_body(
            "PermissionDenied",
            &format!(
                "plugin '{}' is not authorized for host '{}'",
                ctx.plugin_id, target.host_id
            ),
        ));
    }
    let result = match actions.focus_terminal(target) {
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
    };
    Some(Body::HubActionResult(result))
}

fn validate_hub_topics(ctx: &RpcContext<'_>, topics: Vec<i32>) -> RpcResult<Vec<i32>> {
    if topics.is_empty() {
        let mut allowed = Vec::new();
        if has_hub_perm(
            ctx.handle,
            ctx.plugin_id,
            ctx.granted,
            PluginPermission::ReadHosts,
        ) {
            allowed.push(HubTopic::Hosts as i32);
        }
        if has_hub_perm(
            ctx.handle,
            ctx.plugin_id,
            ctx.granted,
            PluginPermission::ReadTerminals,
        ) {
            allowed.push(HubTopic::Terminals as i32);
        }
        if allowed.is_empty() {
            return Err(err_body(
                "PermissionDenied",
                "plugin lacks read.hosts or read.terminals permission",
            ));
        }
        return Ok(allowed);
    }
    for &topic in &topics {
        let required = match HubTopic::try_from(topic) {
            Ok(HubTopic::Hosts) => PluginPermission::ReadHosts,
            Ok(HubTopic::Terminals) => PluginPermission::ReadTerminals,
            _ => return Err(err_body("InvalidArgument", "invalid HubTopic")),
        };
        if !has_hub_perm(ctx.handle, ctx.plugin_id, ctx.granted, required) {
            return Err(err_body(
                "PermissionDenied",
                &format!("plugin lacks {} permission", required.as_str()),
            ));
        }
    }
    Ok(topics)
}

pub(super) fn subscribe_hub_events(
    ctx: &mut RpcContext<'_>,
    sub: SubscribeHubEvents,
) -> Option<Body> {
    let hub = ctx
        .handle
        .with_state(|inner| inner.hub.as_ref().map(|(h, _)| h.clone()));
    let Some(hub) = hub else {
        return Some(fault_body(
            "UnsupportedCapability",
            "hub is unavailable on this host",
        ));
    };
    let requested_topics = match validate_hub_topics(ctx, sub.topics) {
        Ok(topics) => topics,
        Err(body) => return Some(*body),
    };
    let allow_user_vars = has_hub_perm(
        ctx.handle,
        ctx.plugin_id,
        ctx.granted,
        PluginPermission::ReadUserVars,
    );
    let allow_terminal_process = has_hub_perm(
        ctx.handle,
        ctx.plugin_id,
        ctx.granted,
        PluginPermission::ReadTerminalProcess,
    );
    let pid = ctx.plugin_id.to_owned();
    let allowed_hosts = ctx.handle.with_state(move |inner| {
        inner
            .registry
            .effective_grant_scope(&pid)
            .allowed_host_uuids()
    });

    if let Some((old_hub, old_id, old_task)) = ctx.hub_sub.take() {
        old_hub.unsubscribe(old_id.load(Ordering::Acquire));
        old_task.abort();
    }

    let (sub_id, rx, initial) = hub.subscribe(&requested_topics, sub.replay_initial);
    let initial = redact_hub_events(
        initial,
        allow_user_vars,
        allow_terminal_process,
        allowed_hosts.as_ref(),
    );
    let sub_id_cell = Arc::new(AtomicU64::new(sub_id));
    let mut initial_batches =
        hub_wire::chunk_hub_event_batches(&initial, MAX_HUB_EVENTS_PER_BATCH).into_iter();
    let first_batch = initial_batches.next().unwrap_or_default();
    let remaining_initial: Vec<HubEventBatch> = initial_batches.collect();
    let forward_task = spawn_hub_forwarder(
        ctx.cmd_tx.clone(),
        hub.clone(),
        requested_topics,
        Arc::clone(&sub_id_cell),
        rx,
        remaining_initial,
        allow_user_vars,
        allow_terminal_process,
        allowed_hosts,
    );
    *ctx.hub_sub = Some((hub, sub_id_cell, forward_task));
    Some(Body::HubEventBatch(first_batch))
}

#[expect(clippy::too_many_arguments)]
fn spawn_hub_forwarder(
    forward_tx: async_channel::Sender<OutboundCommand>,
    forward_hub: HubHandle,
    forward_topics: Vec<i32>,
    forward_sub_id: Arc<AtomicU64>,
    mut rx: corvid_hub::service::HubEventReceiver,
    remaining_initial: Vec<HubEventBatch>,
    allow_user_vars: bool,
    allow_terminal_process: bool,
    allowed_hosts: Option<BTreeSet<Uuid>>,
) -> corvid_async::task::JoinHandle<()> {
    corvid_async::task::spawn(async move {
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
                    let batch = redact_hub_events(
                        batch,
                        allow_user_vars,
                        allow_terminal_process,
                        allowed_hosts.as_ref(),
                    );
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
                    let old_id = forward_sub_id.load(Ordering::Acquire);
                    forward_hub.unsubscribe(old_id);
                    let (new_id, new_rx, resync_initial) =
                        forward_hub.subscribe(&forward_topics, true);
                    let resync_initial = redact_hub_events(
                        resync_initial,
                        allow_user_vars,
                        allow_terminal_process,
                        allowed_hosts.as_ref(),
                    );
                    forward_sub_id.store(new_id, Ordering::Release);
                    rx = new_rx;
                    for wire_batch in
                        hub_wire::chunk_hub_event_batches(&resync_initial, MAX_HUB_EVENTS_PER_BATCH)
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
            }
        }
    })
}
