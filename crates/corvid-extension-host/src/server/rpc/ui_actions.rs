use std::sync::Arc;
use std::time::{Duration, Instant};

use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    ClearPaneResume, DismissPluginNotification, FocusDesktopTarget, LaunchPluginPane,
    PluginLaunchTarget as WirePluginLaunchTarget, Pong, RegisterPaneResume, RegisterPluginCommands,
    RequestSessionRestore, SendPluginNotification, SessionRestoreMode,
};
use corvid_protocol::{valid_launch_plugin_pane, valid_register_plugin_commands};
use uuid::Uuid;

use crate::host::CommandEntryState;
use crate::permissions::PluginPermission;
use crate::server::{
    ExtensionHostEvent, PluginLaunchTarget, PluginNotificationDismissRequest,
    PluginNotificationRequest, PluginPaneLaunchState, SessionRestoreRequest,
};

use super::workspace::resolve_effective_host;
use super::{RpcContext, err_body, fault_body, parse_focus_target, parse_optional_uuid};

pub(super) fn focus_desktop_target(
    ctx: &RpcContext<'_>,
    focus: FocusDesktopTarget,
) -> Option<Body> {
    if let Err(body) = ctx.require_permission(
        PluginPermission::ActionFocus,
        "session was not granted action.focus permission",
    ) {
        return Some(*body);
    }
    let parsed = match parse_focus_target(
        &focus.host_id,
        &focus.remote_epoch,
        focus.terminal_id.as_deref(),
        focus.pane_id.as_deref(),
    ) {
        Ok(target) => target,
        Err(body) => return Some(*body),
    };
    let pid = ctx.plugin_id.to_owned();
    let peer_pid = ctx.peer_pid;
    let err = ctx.handle.with_state(move |inner| {
        if let Err(fault) = inner.registry.authorize_target(
            &pid,
            PluginPermission::ActionFocus,
            Some(parsed.host_id),
            None,
        ) {
            return Some(Body::Error(fault.into_wire()));
        }
        let _ = inner
            .events_tx
            .try_send(ExtensionHostEvent::FocusRequested {
                plugin_id: pid,
                host_id: parsed.host_id,
                remote_epoch: parsed.remote_epoch,
                terminal_id: parsed.terminal_id,
                pane_id: parsed.pane_id,
                peer_pid,
            });
        None
    });
    err.or(Some(Body::Pong(Pong {})))
}

pub(super) fn register_plugin_commands(
    ctx: &RpcContext<'_>,
    req: RegisterPluginCommands,
) -> Option<Body> {
    if let Err(body) = ctx.require_permission(
        PluginPermission::UiCommands,
        "session was not granted ui.commands permission",
    ) {
        return Some(*body);
    }
    if req.plugin_id != ctx.plugin_id || !valid_register_plugin_commands(&req) {
        return Some(fault_body(
            "InvalidArgument",
            "invalid plugin commands payload",
        ));
    }
    let pid = ctx.plugin_id.to_owned();
    let generation = ctx.generation;
    let err = ctx.handle.with_state(move |inner| {
        if !inner
            .registry
            .has_permission(&pid, PluginPermission::UiCommands)
        {
            return Some(err_body(
                "PermissionDenied",
                "plugin lacks ui.commands permission",
            ));
        }
        let is_current_peer = inner
            .peers
            .get(&pid)
            .is_some_and(|peer| peer.generation == generation);
        if !is_current_peer {
            return Some(err_body(
                "Unauthorized",
                "plugin session is no longer active",
            ));
        }
        let plugin_name = inner
            .registry
            .plugins()
            .iter()
            .find(|p| p.manifest.id == pid)
            .map(|p| p.manifest.name.clone())
            .unwrap_or_else(|| pid.clone());
        let entries: Vec<CommandEntryState> = req
            .commands
            .into_iter()
            .map(|cmd| CommandEntryState {
                plugin_id: pid.clone(),
                plugin_name: plugin_name.clone(),
                action_id: cmd.action_id.unwrap_or_else(|| cmd.id.clone()),
                command_id: cmd.id,
                title: cmd.title,
            })
            .collect();
        inner
            .dynamic_commands
            .insert(pid.clone(), (generation, entries));
        let _ = inner
            .events_tx
            .try_send(ExtensionHostEvent::CommandsUpdated { plugin_id: pid });
        None
    });
    err.map(|b| *b).or(Some(Body::Pong(Pong {})))
}

pub(super) fn launch_plugin_pane(ctx: &RpcContext<'_>, req: LaunchPluginPane) -> Option<Body> {
    if let Err(body) = ctx.require_permission(
        PluginPermission::ActionLaunchPane,
        "session was not granted action.launch_pane permission",
    ) {
        return Some(*body);
    }
    if req.plugin_id != ctx.plugin_id || !valid_launch_plugin_pane(&req) {
        return Some(fault_body(
            "InvalidArgument",
            "invalid plugin pane launch payload",
        ));
    }
    let requested_host = match parse_optional_uuid(req.host_id.as_deref(), "host_id") {
        Ok(id) => id,
        Err(body) => return Some(*body),
    };
    let workspace_uuid = match parse_optional_uuid(req.workspace_id.as_deref(), "workspace_id") {
        Ok(id) => id,
        Err(body) => return Some(*body),
    };
    let effective_host =
        match resolve_effective_host(ctx.handle, requested_host, req.workspace_id.as_deref()) {
            Ok(host) => host,
            Err(fault) => return Some(Body::Error(fault.into_wire())),
        };
    let pid = ctx.plugin_id.to_owned();
    let err = ctx.handle.with_state(move |inner| {
        if let Err(fault) = inner.registry.authorize_target(
            &pid,
            PluginPermission::ActionLaunchPane,
            effective_host,
            workspace_uuid,
        ) {
            return Some(Body::Error(fault.into_wire()));
        }
        let target = match WirePluginLaunchTarget::try_from(req.target) {
            Ok(WirePluginLaunchTarget::SplitHorizontal) => PluginLaunchTarget::SplitHorizontal,
            Ok(WirePluginLaunchTarget::SplitVertical) => PluginLaunchTarget::SplitVertical,
            Ok(WirePluginLaunchTarget::SplitHorizontalBefore) => {
                PluginLaunchTarget::SplitHorizontalBefore
            }
            Ok(WirePluginLaunchTarget::SplitVerticalBefore) => {
                PluginLaunchTarget::SplitVerticalBefore
            }
            Ok(WirePluginLaunchTarget::NewTab | WirePluginLaunchTarget::Unspecified) | Err(_) => {
                PluginLaunchTarget::NewTab
            }
        };
        let state = PluginPaneLaunchState {
            plugin_id: req.plugin_id,
            label: req.label,
            argv: req.argv,
            target,
            host_id: effective_host.map(|id| id.to_string()),
            workspace_id: req.workspace_id,
        };
        let _ = inner
            .events_tx
            .try_send(ExtensionHostEvent::PaneLaunchRequested(state));
        None
    });
    err.or(Some(Body::Pong(Pong {})))
}

pub(super) fn request_session_restore(
    ctx: &RpcContext<'_>,
    req: RequestSessionRestore,
) -> Option<Body> {
    if let Err(body) = ctx.require_permission(
        PluginPermission::ActionRestoreSession,
        "session was not granted action.restore_session permission",
    ) {
        return Some(*body);
    }
    let valid_mode = matches!(
        SessionRestoreMode::try_from(req.mode),
        Ok(SessionRestoreMode::Inspect | SessionRestoreMode::Resume | SessionRestoreMode::Retry)
    );
    let workspace_uuid = Uuid::parse_str(&req.workspace_id).ok();
    let requested_host = req
        .host_id
        .as_deref()
        .map(Uuid::parse_str)
        .transpose()
        .ok()
        .flatten();
    let bad_host = req.host_id.is_some() && requested_host.is_none();
    let valid_pane = req
        .pane_id
        .as_deref()
        .is_none_or(|pane| Uuid::parse_str(pane).is_ok());
    if req.plugin_id != ctx.plugin_id
        || !valid_mode
        || workspace_uuid.is_none()
        || bad_host
        || !valid_pane
    {
        return Some(fault_body(
            "InvalidArgument",
            "invalid session restore request",
        ));
    }
    let effective_host =
        match resolve_effective_host(ctx.handle, requested_host, Some(&req.workspace_id)) {
            Ok(host) => host,
            Err(fault) => return Some(Body::Error(fault.into_wire())),
        };
    let pid = ctx.plugin_id.to_owned();
    let err = ctx.handle.with_state(move |inner| {
        if let Err(fault) = inner.registry.authorize_target(
            &pid,
            PluginPermission::ActionRestoreSession,
            effective_host,
            workspace_uuid,
        ) {
            return Some(Body::Error(fault.into_wire()));
        }
        let _ = inner
            .events_tx
            .try_send(ExtensionHostEvent::SessionRestoreRequested(
                SessionRestoreRequest {
                    plugin_id: req.plugin_id,
                    workspace_id: req.workspace_id,
                    pane_id: req.pane_id,
                    mode: req.mode,
                    host_id: effective_host.map(|id| id.to_string()),
                },
            ));
        None
    });
    err.or(Some(Body::Pong(Pong {})))
}

pub(super) fn register_pane_resume(ctx: &RpcContext<'_>, req: RegisterPaneResume) -> Option<Body> {
    if let Err(body) = ctx.require_permission(
        PluginPermission::ActionRegisterResume,
        "session was not granted action.register_resume permission",
    ) {
        return Some(*body);
    }
    let host_uuid = match parse_optional_uuid(req.host_id.as_deref(), "host_id") {
        Ok(id) => id,
        Err(body) => return Some(*body),
    };
    let epoch_ok = Uuid::parse_str(&req.epoch).is_ok();
    let pane_ok = Uuid::parse_str(&req.pane_id).is_ok();
    if req.plugin_id != ctx.plugin_id || !epoch_ok || !pane_ok || req.argv.is_empty() {
        return Some(fault_body(
            "InvalidArgument",
            "invalid RegisterPaneResume payload",
        ));
    }
    let pid = ctx.plugin_id.to_owned();
    let mediator = match ctx.handle.with_state(move |inner| {
        inner.registry.authorize_target(
            &pid,
            PluginPermission::ActionRegisterResume,
            host_uuid,
            None,
        )?;
        Ok::<_, corvid_protocol::ProtocolFault>(Arc::clone(&inner.mediator))
    }) {
        Ok(mediator) => mediator,
        Err(fault) => return Some(Body::Error(fault.into_wire())),
    };
    let caller = ctx.plugin_id.to_owned();
    ctx.spawn_bg("corvid-ext-register-resume", move || {
        mediator
            .register_pane_resume(&caller, req)
            .map(|()| Body::Pong(Pong {}))
    })
}

pub(super) fn clear_pane_resume(ctx: &RpcContext<'_>, req: ClearPaneResume) -> Option<Body> {
    if let Err(body) = ctx.require_permission(
        PluginPermission::ActionRegisterResume,
        "session was not granted action.register_resume permission",
    ) {
        return Some(*body);
    }
    let host_uuid = match parse_optional_uuid(req.host_id.as_deref(), "host_id") {
        Ok(id) => id,
        Err(body) => return Some(*body),
    };
    let epoch_ok = Uuid::parse_str(&req.epoch).is_ok();
    let pane_ok = Uuid::parse_str(&req.pane_id).is_ok();
    if req.plugin_id != ctx.plugin_id || !epoch_ok || !pane_ok {
        return Some(fault_body(
            "InvalidArgument",
            "invalid ClearPaneResume payload",
        ));
    }
    let pid = ctx.plugin_id.to_owned();
    let mediator = match ctx.handle.with_state(move |inner| {
        inner.registry.authorize_target(
            &pid,
            PluginPermission::ActionRegisterResume,
            host_uuid,
            None,
        )?;
        Ok::<_, corvid_protocol::ProtocolFault>(Arc::clone(&inner.mediator))
    }) {
        Ok(mediator) => mediator,
        Err(fault) => return Some(Body::Error(fault.into_wire())),
    };
    let caller = ctx.plugin_id.to_owned();
    ctx.spawn_bg("corvid-ext-clear-resume", move || {
        mediator
            .clear_pane_resume(&caller, req)
            .map(|()| Body::Pong(Pong {}))
    })
}

fn valid_notification_token(value: &str) -> bool {
    const MAX_ID_BYTES: usize = 128;
    !value.is_empty() && value.len() <= MAX_ID_BYTES && !value.chars().any(char::is_control)
}

pub(super) fn send_plugin_notification(
    ctx: &RpcContext<'_>,
    req: SendPluginNotification,
) -> Option<Body> {
    const MAX_TITLE_BYTES: usize = 256;
    const MAX_BODY_BYTES: usize = 1024;
    const RATE_LIMIT_MAX: usize = 10;
    const RATE_LIMIT_WINDOW: Duration = Duration::from_secs(10);

    if let Err(body) = ctx.require_permission(
        PluginPermission::UiNotifications,
        "session was not granted ui.notifications permission",
    ) {
        return Some(*body);
    }
    if req.plugin_id != ctx.plugin_id
        || req.title.len() > MAX_TITLE_BYTES
        || req.body.len() > MAX_BODY_BYTES
        || (req.title.trim().is_empty() && req.body.trim().is_empty())
        || (req.focus_target.is_some() && req.action_id.is_some())
    {
        return Some(fault_body(
            "InvalidArgument",
            "invalid plugin notification request",
        ));
    }
    if req
        .notification_id
        .as_deref()
        .is_some_and(|id| !valid_notification_token(id))
    {
        return Some(fault_body(
            "InvalidArgument",
            "invalid plugin notification_id",
        ));
    }
    if req
        .action_id
        .as_deref()
        .is_some_and(|id| !valid_notification_token(id))
    {
        return Some(fault_body("InvalidArgument", "invalid plugin action_id"));
    }
    let focus_target = match req.focus_target {
        Some(focus) => {
            if let Err(body) = ctx.require_permission(
                PluginPermission::ActionFocus,
                "session was not granted action.focus permission",
            ) {
                return Some(*body);
            }
            match parse_focus_target(
                &focus.host_id,
                &focus.remote_epoch,
                focus.terminal_id.as_deref(),
                focus.pane_id.as_deref(),
            ) {
                Ok(target) => Some(target),
                Err(body) => return Some(*body),
            }
        }
        None => None,
    };

    let pid = ctx.plugin_id.to_owned();
    let err = ctx.handle.with_state(move |inner| {
        if !inner
            .registry
            .has_permission(&pid, PluginPermission::UiNotifications)
        {
            return Some(err_body(
                "PermissionDenied",
                "plugin lacks ui.notifications permission",
            ));
        }
        if let Some(focus) = focus_target.as_ref()
            && let Err(fault) = inner.registry.authorize_target(
                &pid,
                PluginPermission::ActionFocus,
                Some(focus.host_id),
                None,
            )
        {
            return Some(Box::new(Body::Error(fault.into_wire())));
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
        let history = inner.notification_rates.entry(pid).or_default();
        if history.len() >= RATE_LIMIT_MAX {
            return Some(err_body(
                "RateLimited",
                "plugin notification rate limit exceeded",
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
        None
    });
    err.map(|b| *b).or(Some(Body::Pong(Pong {})))
}

pub(super) fn dismiss_plugin_notification(
    ctx: &RpcContext<'_>,
    req: DismissPluginNotification,
) -> Option<Body> {
    if let Err(body) = ctx.require_permission(
        PluginPermission::UiNotifications,
        "session was not granted ui.notifications permission",
    ) {
        return Some(*body);
    }
    if req.plugin_id != ctx.plugin_id || !valid_notification_token(&req.notification_id) {
        return Some(fault_body(
            "InvalidArgument",
            "invalid plugin notification dismissal request",
        ));
    }
    let pid = ctx.plugin_id.to_owned();
    let err = ctx.handle.with_state(move |inner| {
        if !inner
            .registry
            .has_permission(&pid, PluginPermission::UiNotifications)
        {
            return Some(err_body(
                "PermissionDenied",
                "plugin lacks ui.notifications permission",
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
        None
    });
    err.map(|b| *b).or(Some(Body::Pong(Pong {})))
}
