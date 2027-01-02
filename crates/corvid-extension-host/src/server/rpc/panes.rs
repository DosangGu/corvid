use std::sync::Arc;

use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::pane_host_request::Action as PaneHostAction;
use corvid_protocol::wire::present_ui_tree::Update as UiTreeUpdate;
use corvid_protocol::wire::{
    AttachPluginPane, ConfigurePaneSurface, DetachPluginPane, OpenPluginPane, PaneCursorShape,
    PaneFrameAck, PaneHostRequest, PaneHostResponse, PaneInputEvent, PaneOpenTarget,
    PaneSurfaceAttached, PaneTabArrangeAction, Pong, PresentPaneFrame, PresentUiTree,
    UiActionEvent,
};
use corvid_protocol::{
    MAX_PLUGIN_PANE_DIRTY_RECTS, ProtocolFault, valid_clipboard_text, valid_pane_pixel_rect,
    valid_pane_shm_name, valid_pane_status_summary, valid_plugin_pane_state_json,
    valid_plugin_pane_title, valid_surface_dimensions, valid_view_kind,
};
use uuid::Uuid;

use crate::permissions::PluginPermission;
use crate::server::{ExtensionHostEvent, ExtensionServerHandle, MountedPaneState, OutboundCommand};

use super::{RpcContext, err_body, fault_body, parse_optional_uuid, parse_uuid};

impl ExtensionServerHandle {
    pub fn attach_plugin_pane(
        &self,
        plugin_id: &str,
        req: AttachPluginPane,
    ) -> Result<(), ProtocolFault> {
        let instance_id = Uuid::parse_str(&req.instance_id)
            .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid instance_id"))?;
        let _host_id = Uuid::parse_str(&req.host_id)
            .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid host_id"))?;
        let _workspace_id = Uuid::parse_str(&req.workspace_id)
            .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid workspace_id"))?;
        let _tab_id = Uuid::parse_str(&req.tab_id)
            .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid tab_id"))?;
        let _pane_id = Uuid::parse_str(&req.pane_id)
            .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid pane_id"))?;
        if !valid_view_kind(&req.view_kind)
            || !valid_surface_dimensions(req.width_px, req.height_px)
            || req
                .title
                .as_deref()
                .is_some_and(|t| !valid_plugin_pane_title(t))
            || req
                .state_json
                .as_deref()
                .is_some_and(|s| !valid_plugin_pane_state_json(s))
        {
            return Err(ProtocolFault::new(
                "InvalidArgument",
                "invalid AttachPluginPane fields",
            ));
        }
        let pid = plugin_id.to_owned();
        self.with_state(move |inner| {
            if !inner
                .registry
                .has_permission(&pid, PluginPermission::UiPane)
            {
                return Err(ProtocolFault::new(
                    "PermissionDenied",
                    "plugin lacks ui.pane permission",
                ));
            }
            if !plugin_allows_view_kind(&inner.registry, &pid, &req.view_kind) {
                return Err(ProtocolFault::new(
                    "InvalidArgument",
                    "view_kind is not contributed by this plugin",
                ));
            }
            let Some(peer) = inner.peers.get(&pid) else {
                return Err(ProtocolFault::new(
                    "PluginUnavailable",
                    "plugin peer is not connected",
                ));
            };
            let generation = peer.generation();
            let tx = peer.tx.clone();
            if inner.mounted_panes.contains_key(&instance_id) {
                return Err(ProtocolFault::new(
                    "InvalidArgument",
                    "pane instance_id is already attached",
                ));
            }
            let state = MountedPaneState {
                plugin_id: pid,
                peer_generation: generation,
                surface_generation: 0,
                width_px: req.width_px,
                height_px: req.height_px,
                in_flight_frame: None,
                last_ui_revision: 0,
            };
            tx.try_send(OutboundCommand::AttachPluginPane(req))
                .map_err(|_| ProtocolFault::new("Overloaded", "plugin outbound queue full"))?;
            inner.mounted_panes.insert(instance_id, state);
            Ok(())
        })
    }

    pub fn detach_plugin_pane(&self, plugin_id: &str, instance_id: Uuid) {
        let pid = plugin_id.to_owned();
        self.send_state(move |inner| {
            let owned = inner
                .mounted_panes
                .get(&instance_id)
                .is_some_and(|state| state.plugin_id == pid);
            if !owned {
                return;
            }
            inner.mounted_panes.remove(&instance_id);
            if let Some(peer) = inner.peers.get(&pid) {
                let _ = peer
                    .tx
                    .try_send(OutboundCommand::DetachPluginPane(DetachPluginPane {
                        instance_id: instance_id.to_string(),
                    }));
            }
        });
    }

    pub fn reattach_plugin_pane_state(
        &self,
        plugin_id: &str,
        req: AttachPluginPane,
    ) -> Result<(), ProtocolFault> {
        let instance_id = Uuid::parse_str(&req.instance_id)
            .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid instance_id"))?;
        let _host_id = Uuid::parse_str(&req.host_id)
            .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid host_id"))?;
        let _workspace_id = Uuid::parse_str(&req.workspace_id)
            .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid workspace_id"))?;
        let _tab_id = Uuid::parse_str(&req.tab_id)
            .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid tab_id"))?;
        let _pane_id = Uuid::parse_str(&req.pane_id)
            .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid pane_id"))?;
        if !valid_view_kind(&req.view_kind)
            || req
                .title
                .as_deref()
                .is_some_and(|t| !valid_plugin_pane_title(t))
            || req
                .state_json
                .as_deref()
                .is_some_and(|s| !valid_plugin_pane_state_json(s))
        {
            return Err(ProtocolFault::new(
                "InvalidArgument",
                "invalid AttachPluginPane metadata",
            ));
        }
        let pid = plugin_id.to_owned();
        self.with_state(move |inner| {
            let Some(peer) = inner.peers.get(&pid) else {
                return Err(ProtocolFault::new(
                    "PluginUnavailable",
                    "plugin peer is not connected",
                ));
            };
            let peer_gen = peer.generation();
            let tx = peer.tx.clone();
            let Some(state) = inner.mounted_panes.get(&instance_id) else {
                return Err(ProtocolFault::new(
                    "NotFound",
                    "pane instance is not mounted",
                ));
            };
            if state.plugin_id != pid || state.peer_generation != peer_gen {
                return Err(ProtocolFault::new(
                    "Unauthorized",
                    "pane instance belongs to another plugin session",
                ));
            }
            if !plugin_allows_view_kind(&inner.registry, &pid, &req.view_kind) {
                return Err(ProtocolFault::new(
                    "PermissionDenied",
                    "plugin is not authorized for view_kind",
                ));
            }
            tx.try_send(OutboundCommand::AttachPluginPane(req))
                .map_err(|_| ProtocolFault::new("Overloaded", "plugin outbound queue full"))
        })
    }

    pub fn configure_pane_surface(
        &self,
        plugin_id: &str,
        cfg: ConfigurePaneSurface,
    ) -> Result<(), ProtocolFault> {
        let instance_id = Uuid::parse_str(&cfg.instance_id)
            .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid instance_id"))?;
        if cfg.generation == 0
            || !valid_surface_dimensions(cfg.width_px, cfg.height_px)
            || !valid_pane_shm_name(&cfg.shm_name)
        {
            return Err(ProtocolFault::new(
                "InvalidArgument",
                "invalid ConfigurePaneSurface parameters",
            ));
        }
        let pid = plugin_id.to_owned();
        self.with_state(move |inner| {
            let Some(peer) = inner.peers.get(&pid) else {
                return Err(ProtocolFault::new(
                    "PluginUnavailable",
                    "plugin peer is not connected",
                ));
            };
            let peer_gen = peer.generation();
            let tx = peer.tx.clone();
            let Some(state) = inner.mounted_panes.get_mut(&instance_id) else {
                return Err(ProtocolFault::new(
                    "NotFound",
                    "pane instance is not mounted",
                ));
            };
            if state.plugin_id != pid || state.peer_generation != peer_gen {
                return Err(ProtocolFault::new(
                    "Unauthorized",
                    "pane instance belongs to another plugin session",
                ));
            }
            if cfg.generation <= state.surface_generation {
                return Err(ProtocolFault::new(
                    "InvalidArgument",
                    "surface generation must increase monotonically",
                ));
            }
            tx.try_send(OutboundCommand::ConfigurePaneSurface(cfg.clone()))
                .map_err(|_| ProtocolFault::new("Overloaded", "plugin outbound queue full"))?;
            state.surface_generation = cfg.generation;
            state.width_px = cfg.width_px;
            state.height_px = cfg.height_px;
            state.in_flight_frame = None;
            Ok(())
        })
    }

    pub fn ack_pane_frame(&self, plugin_id: &str, ack: PaneFrameAck) {
        let Ok(instance_id) = Uuid::parse_str(&ack.instance_id) else {
            return;
        };
        let pid = plugin_id.to_owned();
        self.send_state(move |inner| {
            let Some(peer) = inner.peers.get(&pid) else {
                return;
            };
            let peer_gen = peer.generation();
            let tx = peer.tx.clone();
            let Some(state) = inner.mounted_panes.get_mut(&instance_id) else {
                return;
            };
            if state.plugin_id == pid
                && state.peer_generation == peer_gen
                && state.surface_generation == ack.generation
                && state.in_flight_frame == Some(ack.frame_id)
            {
                state.in_flight_frame = None;
                let _ = tx.try_send(OutboundCommand::PaneFrameAck(ack));
            }
        });
    }

    pub fn send_pane_input(
        &self,
        plugin_id: &str,
        input: PaneInputEvent,
    ) -> Result<(), ProtocolFault> {
        let instance_id = Uuid::parse_str(&input.instance_id)
            .map_err(|_| ProtocolFault::new("InvalidArgument", "invalid instance_id"))?;
        let pid = plugin_id.to_owned();
        self.with_state(move |inner| {
            let Some(peer) = inner.peers.get(&pid) else {
                return Err(ProtocolFault::new(
                    "PluginUnavailable",
                    "plugin peer is not connected",
                ));
            };
            let peer_gen = peer.generation();
            let tx = peer.tx.clone();
            let Some(state) = inner.mounted_panes.get(&instance_id) else {
                return Err(ProtocolFault::new(
                    "NotFound",
                    "pane instance is not mounted",
                ));
            };
            if state.plugin_id != pid || state.peer_generation != peer_gen {
                return Err(ProtocolFault::new(
                    "Unauthorized",
                    "pane instance belongs to another plugin session",
                ));
            }
            tx.try_send(OutboundCommand::PaneInputEvent(input))
                .map_err(|_| ProtocolFault::new("Overloaded", "plugin outbound queue full"))
        })
    }

    pub fn mounted_pane_state(&self, instance_id: Uuid) -> Option<MountedPaneState> {
        self.with_state(move |inner| inner.mounted_panes.get(&instance_id).cloned())
    }
}

fn plugin_allows_view_kind(
    registry: &crate::host::ExtensionRegistry,
    plugin_id: &str,
    view_kind: &str,
) -> bool {
    registry
        .plugins()
        .iter()
        .find(|p| p.manifest.id == plugin_id)
        .is_some_and(|plugin| {
            !plugin.manifest.contributions.panes.is_empty()
                && plugin
                    .manifest
                    .contributions
                    .panes
                    .iter()
                    .any(|pane| pane.view_kind == view_kind)
        })
}

fn plugin_allows_companion_pane(
    registry: &crate::host::ExtensionRegistry,
    caller_plugin_id: &str,
    target_plugin_id: &str,
    view_kind: &str,
) -> bool {
    registry
        .plugins()
        .iter()
        .find(|p| p.manifest.id == caller_plugin_id)
        .is_some_and(|plugin| {
            plugin
                .manifest
                .contributions
                .companion_panes
                .iter()
                .any(|c| c.plugin_id == target_plugin_id && c.view_kind == view_kind)
        })
}

pub(super) fn open_plugin_pane(ctx: &RpcContext<'_>, req: OpenPluginPane) -> Option<Body> {
    if let Err(body) = ctx.require_permission(
        PluginPermission::UiPane,
        "session was not granted ui.pane permission",
    ) {
        return Some(*body);
    }
    if !valid_view_kind(&req.view_kind)
        || req
            .title
            .as_deref()
            .is_some_and(|t| !valid_plugin_pane_title(t))
        || req
            .state_json
            .as_deref()
            .is_some_and(|s| !valid_plugin_pane_state_json(s))
        || PaneOpenTarget::try_from(req.target).is_err()
    {
        return Some(fault_body(
            "InvalidArgument",
            "invalid OpenPluginPane payload",
        ));
    }
    if let Err(body) = parse_optional_uuid(req.host_id.as_deref(), "host_id") {
        return Some(*body);
    }
    if let Err(body) = parse_optional_uuid(req.workspace_id.as_deref(), "workspace_id") {
        return Some(*body);
    }
    if let Err(body) = parse_optional_uuid(req.source_pane_id.as_deref(), "source_pane_id") {
        return Some(*body);
    }

    let pid = ctx.plugin_id.to_owned();
    let view_kind = req.view_kind.clone();
    let target_plugin_id = req.target_plugin_id.clone();
    let resolved_or_err = ctx.handle.with_state(move |inner| {
        if !inner
            .registry
            .has_permission(&pid, PluginPermission::UiPane)
        {
            return Err(err_body(
                "PermissionDenied",
                "plugin lacks ui.pane permission",
            ));
        }
        let target_pid = match target_plugin_id.as_deref() {
            Some(target) if target != pid => {
                if !plugin_allows_companion_pane(&inner.registry, &pid, target, &view_kind) {
                    return Err(err_body(
                        "PermissionDenied",
                        "plugin is not authorized to open companion pane",
                    ));
                }
                target.to_owned()
            }
            _ => {
                if !plugin_allows_view_kind(&inner.registry, &pid, &view_kind) {
                    return Err(err_body(
                        "InvalidArgument",
                        "view_kind is not contributed by this plugin",
                    ));
                }
                pid
            }
        };
        Ok((target_pid, Arc::clone(&inner.mediator)))
    });
    let (target_pid, mediator) = match resolved_or_err {
        Ok(res) => res,
        Err(body) => return Some(*body),
    };
    ctx.spawn_bg("corvid-ext-open-pane", move || {
        mediator
            .open_plugin_pane(&target_pid, req)
            .map(Body::PluginPaneOpened)
    })
}

pub(super) fn pane_surface_attached(
    ctx: &RpcContext<'_>,
    req: PaneSurfaceAttached,
) -> Option<Body> {
    if let Err(body) = ctx.require_permission(
        PluginPermission::UiPane,
        "session was not granted ui.pane permission",
    ) {
        return Some(*body);
    }
    let instance_id = match parse_uuid(&req.instance_id, "instance_id") {
        Ok(id) => id,
        Err(body) => return Some(*body),
    };
    if req.generation == 0 {
        return Some(fault_body("InvalidArgument", "invalid surface generation"));
    }
    let pid = ctx.plugin_id.to_owned();
    let peer_gen = ctx.generation;
    let err = ctx.handle.with_state(move |inner| {
        let Some(state) = inner.mounted_panes.get(&instance_id) else {
            return Some(err_body("NotFound", "pane instance is not mounted"));
        };
        if state.plugin_id != pid || state.peer_generation != peer_gen {
            return Some(err_body(
                "Unauthorized",
                "pane instance does not belong to this session",
            ));
        }
        if state.surface_generation != req.generation {
            return Some(err_body(
                "StaleRoute",
                "surface generation does not match latest configuration",
            ));
        }
        let _ = inner
            .events_tx
            .try_send(ExtensionHostEvent::PaneSurfaceAttached {
                plugin_id: pid,
                instance_id,
                generation: req.generation,
            });
        inner.bump_events();
        None
    });
    err.map(|b| *b).or(Some(Body::Pong(Pong {})))
}

pub(super) fn present_pane_frame(ctx: &RpcContext<'_>, frame: PresentPaneFrame) -> Option<Body> {
    if let Err(body) = ctx.require_permission(
        PluginPermission::UiPane,
        "session was not granted ui.pane permission",
    ) {
        return Some(*body);
    }
    let instance_id = match parse_uuid(&frame.instance_id, "instance_id") {
        Ok(id) => id,
        Err(body) => return Some(*body),
    };
    if frame.generation == 0
        || frame.slot > 1
        || frame.frame_id == 0
        || frame.dirty_rects.len() > MAX_PLUGIN_PANE_DIRTY_RECTS
        || frame
            .status_summary
            .as_deref()
            .is_some_and(|s| !valid_pane_status_summary(s))
        || PaneCursorShape::try_from(frame.cursor_shape).is_err()
    {
        return Some(fault_body(
            "InvalidArgument",
            "invalid PresentPaneFrame payload",
        ));
    }

    let pid = ctx.plugin_id.to_owned();
    let peer_gen = ctx.generation;
    let err = ctx.handle.with_state(move |inner| {
        let Some(state) = inner.mounted_panes.get_mut(&instance_id) else {
            return Some(err_body("NotFound", "pane instance is not mounted"));
        };
        if state.plugin_id != pid || state.peer_generation != peer_gen {
            return Some(err_body(
                "Unauthorized",
                "pane instance does not belong to this session",
            ));
        }
        if state.surface_generation != frame.generation {
            return Some(err_body(
                "StaleRoute",
                "frame generation does not match latest configured surface",
            ));
        }
        if state.in_flight_frame.is_some() {
            return Some(err_body(
                "ResourceExhausted",
                "previous pane frame has not been acknowledged yet",
            ));
        }
        for rect in &frame.dirty_rects {
            if !valid_pane_pixel_rect(rect, state.width_px, state.height_px) {
                return Some(err_body(
                    "InvalidArgument",
                    "dirty_rect exceeds configured surface bounds",
                ));
            }
        }
        if let Some(ime_rect) = &frame.ime_cursor_rect
            && (ime_rect
                .x
                .checked_add(ime_rect.width)
                .is_none_or(|end_x| end_x > state.width_px)
                || ime_rect
                    .y
                    .checked_add(ime_rect.height)
                    .is_none_or(|end_y| end_y > state.height_px))
        {
            return Some(err_body(
                "InvalidArgument",
                "ime_cursor_rect exceeds configured surface bounds",
            ));
        }
        state.in_flight_frame = Some(frame.frame_id);
        let _ = inner
            .events_tx
            .try_send(ExtensionHostEvent::PaneFramePresented {
                plugin_id: pid,
                frame,
            });
        inner.bump_events();
        None
    });
    err.map(|b| *b).or(Some(Body::Pong(Pong {})))
}

impl ExtensionServerHandle {
    pub fn send_ui_action(
        &self,
        plugin_id: &str,
        instance_id: Uuid,
        action: &corvid_ui_schema::UiAction,
    ) -> Result<(), ProtocolFault> {
        let action_json = action
            .to_validated_json()
            .map_err(|err| ProtocolFault::new("InvalidArgument", &err.to_string()))?;
        let pid = plugin_id.to_owned();
        let ev = UiActionEvent {
            instance_id: instance_id.to_string(),
            action_json,
        };
        self.with_state(move |inner| {
            let Some(peer) = inner.peers.get(&pid) else {
                return Err(ProtocolFault::new(
                    "PluginUnavailable",
                    "plugin peer is not connected",
                ));
            };
            let peer_gen = peer.generation();
            let tx = peer.tx.clone();
            let Some(state) = inner.mounted_panes.get(&instance_id) else {
                return Err(ProtocolFault::new(
                    "NotFound",
                    "pane instance is not mounted",
                ));
            };
            if state.plugin_id != pid || state.peer_generation != peer_gen {
                return Err(ProtocolFault::new(
                    "Unauthorized",
                    "pane instance belongs to another plugin session",
                ));
            }
            tx.try_send(OutboundCommand::UiActionEvent(ev))
                .map_err(|_| ProtocolFault::new("Overloaded", "plugin outbound queue full"))
        })
    }
}

pub(super) fn present_ui_tree(ctx: &RpcContext<'_>, req: PresentUiTree) -> Option<Body> {
    if let Err(body) = ctx.require_permission(
        PluginPermission::UiPane,
        "session was not granted ui.pane permission",
    ) {
        return Some(*body);
    }
    let instance_id = match parse_uuid(&req.instance_id, "instance_id") {
        Ok(id) => id,
        Err(body) => return Some(*body),
    };
    if req.revision == 0
        || req
            .status_summary
            .as_deref()
            .is_some_and(|s| !valid_pane_status_summary(s))
    {
        return Some(fault_body(
            "InvalidArgument",
            "invalid PresentUiTree payload",
        ));
    }
    let Some(UiTreeUpdate::FullTreeJson(tree_bytes)) = req.update else {
        return Some(fault_body(
            "InvalidArgument",
            "PresentUiTree missing full_tree_json payload",
        ));
    };
    let tree = match corvid_ui_schema::UiTree::from_validated_json(&tree_bytes) {
        Ok(tree) => tree,
        Err(err) => return Some(fault_body("InvalidArgument", &err.to_string())),
    };

    let pid = ctx.plugin_id.to_owned();
    let peer_gen = ctx.generation;
    let status_summary = req.status_summary;
    let err = ctx.handle.with_state(move |inner| {
        let Some(state) = inner.mounted_panes.get_mut(&instance_id) else {
            return Some(err_body("NotFound", "pane instance is not mounted"));
        };
        if state.plugin_id != pid || state.peer_generation != peer_gen {
            return Some(err_body(
                "Unauthorized",
                "pane instance does not belong to this session",
            ));
        }
        if req.revision <= state.last_ui_revision {
            return Some(err_body(
                "StaleRoute",
                "UI tree revision must increase monotonically",
            ));
        }
        state.last_ui_revision = req.revision;
        let _ = inner
            .events_tx
            .try_send(ExtensionHostEvent::PaneUiTreePresented {
                plugin_id: pid,
                instance_id,
                revision: req.revision,
                tree,
                status_summary,
            });
        inner.bump_events();
        None
    });
    err.map(|b| *b).or(Some(Body::Pong(Pong {})))
}

pub(super) fn pane_host_request(ctx: &RpcContext<'_>, req: PaneHostRequest) -> Option<Body> {
    if let Err(body) = ctx.require_permission(
        PluginPermission::UiPane,
        "session was not granted ui.pane permission",
    ) {
        return Some(*body);
    }
    let instance_id = match parse_uuid(&req.instance_id, "instance_id") {
        Ok(id) => id,
        Err(body) => return Some(*body),
    };
    match &req.action {
        Some(PaneHostAction::SetClipboard(clip)) => {
            if !valid_clipboard_text(&clip.text) {
                return Some(fault_body("InvalidArgument", "invalid clipboard payload"));
            }
        }
        Some(PaneHostAction::UpdateMeta(meta)) => {
            if meta
                .title
                .as_deref()
                .is_some_and(|t| !valid_plugin_pane_title(t))
                || meta
                    .state_json
                    .as_deref()
                    .is_some_and(|s| !valid_plugin_pane_state_json(s))
                || meta
                    .status_summary
                    .as_deref()
                    .is_some_and(|s| !valid_pane_status_summary(s))
            {
                return Some(fault_body(
                    "InvalidArgument",
                    "invalid PaneUpdateMeta payload",
                ));
            }
        }
        Some(PaneHostAction::SetTabAutoTitle(auto_title)) => {
            if !auto_title.clear
                && auto_title
                    .title
                    .as_deref()
                    .is_none_or(|t| !valid_plugin_pane_title(t))
            {
                return Some(fault_body(
                    "InvalidArgument",
                    "invalid PaneSetTabAutoTitle payload",
                ));
            }
        }
        Some(PaneHostAction::ArrangeTab(arrange)) => {
            if !matches!(
                PaneTabArrangeAction::try_from(arrange.action),
                Ok(PaneTabArrangeAction::FlipAxis | PaneTabArrangeAction::SwapPanes)
            ) {
                return Some(fault_body(
                    "InvalidArgument",
                    "invalid PaneArrangeTab action",
                ));
            }
        }
        None => {
            return Some(fault_body(
                "InvalidArgument",
                "missing PaneHostRequest action",
            ));
        }
    }

    let pid = ctx.plugin_id.to_owned();
    let peer_gen = ctx.generation;
    let err = ctx.handle.with_state(move |inner| {
        let Some(state) = inner.mounted_panes.get(&instance_id) else {
            return Some(err_body("NotFound", "pane instance is not mounted"));
        };
        if state.plugin_id != pid || state.peer_generation != peer_gen {
            return Some(err_body(
                "Unauthorized",
                "pane instance does not belong to this session",
            ));
        }
        let _ = inner
            .events_tx
            .try_send(ExtensionHostEvent::PaneHostActionRequested {
                plugin_id: pid,
                request: req,
            });
        inner.bump_events();
        None
    });
    err.map(|b| *b)
        .or(Some(Body::PaneHostResponse(PaneHostResponse {})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::DiscoveredPlugin;
    use crate::host::ExtensionRegistry;
    use crate::manifest::{PluginManifest, PluginTrust};

    fn load_test_plugin(dir: &std::path::Path, trust: PluginTrust, json: &str) -> DiscoveredPlugin {
        std::fs::create_dir_all(dir).unwrap();
        let manifest_path = dir.join("plugin.json");
        std::fs::write(&manifest_path, json).unwrap();
        let manifest = PluginManifest::load_from_file(&manifest_path, trust).unwrap();
        DiscoveredPlugin {
            manifest,
            root_dir: dir.to_path_buf(),
            executable: None,
            wasm_module: None,
        }
    }

    #[test]
    fn companion_pane_authorization_requires_declared_target_regardless_of_trust() {
        let dir = tempfile::tempdir().unwrap();
        let bundled_guide = load_test_plugin(
            &dir.path().join("guide"),
            PluginTrust::Bundled,
            r#"{
                "schema_version": 1,
                "id": "corvid.code-guide",
                "name": "Code Guide",
                "version": "0.1.0",
                "publisher": "corvid",
                "kind": ["background-service"],
                "scope": ["local", "remote"],
                "min_corvid_version": "0.23.0",
                "entrypoint": { "unix": "corvid-code-guide" },
                "permissions": ["service.provide"],
                "contributions": {
                    "companion_panes": [
                        { "plugin_id": "corvid.code-reader", "view_kind": "code_reader" }
                    ]
                }
            }"#,
        );
        let user_guide = load_test_plugin(
            &dir.path().join("user-guide"),
            PluginTrust::User,
            r#"{
                "schema_version": 1,
                "id": "community.code-guide",
                "name": "Community Guide",
                "version": "0.1.0",
                "publisher": "community",
                "kind": ["background-service"],
                "scope": ["local", "remote"],
                "min_corvid_version": "0.23.0",
                "entrypoint": { "unix": "community-code-guide" },
                "permissions": [],
                "contributions": {
                    "companion_panes": [
                        { "plugin_id": "corvid.code-reader", "view_kind": "code_reader" }
                    ]
                }
            }"#,
        );
        let user_plugin = load_test_plugin(
            &dir.path().join("user"),
            PluginTrust::User,
            r#"{
                "schema_version": 1,
                "id": "community.helper",
                "name": "Helper",
                "version": "0.1.0",
                "publisher": "community",
                "kind": ["pane"],
                "scope": ["local"],
                "min_corvid_version": "0.23.0",
                "entrypoint": { "unix": "helper" },
                "permissions": [],
                "contributions": {
                    "panes": [
                        { "view_kind": "helper_view", "title": "Helper" }
                    ]
                }
            }"#,
        );
        let registry =
            ExtensionRegistry::from_discovered(vec![bundled_guide, user_guide, user_plugin]);

        assert!(plugin_allows_companion_pane(
            &registry,
            "corvid.code-guide",
            "corvid.code-reader",
            "code_reader",
        ));
        assert!(plugin_allows_companion_pane(
            &registry,
            "community.code-guide",
            "corvid.code-reader",
            "code_reader",
        ));
        assert!(!plugin_allows_companion_pane(
            &registry,
            "corvid.code-guide",
            "corvid.code-reader",
            "other_view",
        ));
        assert!(!plugin_allows_companion_pane(
            &registry,
            "community.helper",
            "corvid.code-reader",
            "code_reader",
        ));
    }
}
