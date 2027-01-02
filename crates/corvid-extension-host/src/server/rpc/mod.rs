use std::collections::BTreeSet;
use std::sync::Arc;

use anyhow::{Context, Result};
use compio::time::timeout;
use corvid_hub::HubHandle;
use corvid_protocol::wire::Pong;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::{COMMAND_TIMEOUT, CompioFrameWriter, ProtocolFault, Session};
use uuid::Uuid;

use crate::permissions::PluginPermission;

use super::actor::ActorOp;
use super::{ExtensionServerHandle, OutboundCommand, PluginNotificationFocus, ReplyCommand};

mod hub;
mod panes;
mod services;
mod storage;
mod ui_actions;
mod workspace;

pub(super) type HubSubSlot = Option<(
    HubHandle,
    Arc<std::sync::atomic::AtomicU64>,
    corvid_async::task::JoinHandle<()>,
)>;

pub(super) struct RpcContext<'a> {
    pub(super) handle: &'a ExtensionServerHandle,
    pub(super) cmd_tx: &'a async_channel::Sender<OutboundCommand>,
    pub(super) reply_tx: &'a async_channel::Sender<ReplyCommand>,
    pub(super) hub_sub: &'a mut HubSubSlot,
    pub(super) plugin_id: &'a str,
    pub(super) generation: Uuid,
    pub(super) peer_pid: Option<u32>,
    pub(super) granted: &'a BTreeSet<PluginPermission>,
    pub(super) request_id: Option<String>,
}

pub(super) type RpcResult<T> = std::result::Result<T, Box<Body>>;

impl<'a> RpcContext<'a> {
    pub(super) fn require_permission(
        &self,
        permission: PluginPermission,
        message: &str,
    ) -> RpcResult<()> {
        if self.granted.contains(&permission) {
            Ok(())
        } else {
            Err(err_body("PermissionDenied", message))
        }
    }

    pub(super) fn spawn_bg(
        &self,
        thread_name: &str,
        op: impl FnOnce() -> std::result::Result<Body, ProtocolFault> + Send + 'static,
    ) -> Option<Body> {
        spawn_async_rpc(
            self.handle,
            self.plugin_id,
            self.reply_tx,
            self.request_id.clone(),
            thread_name,
            op,
        )
    }
}

pub(super) fn fault_body(code: &str, message: &str) -> Body {
    Body::Error(ProtocolFault::new(code, message).into_wire())
}

pub(super) fn err_body(code: &str, message: &str) -> Box<Body> {
    Box::new(fault_body(code, message))
}

pub(super) fn parse_uuid(raw: &str, field: &str) -> RpcResult<Uuid> {
    Uuid::parse_str(raw).map_err(|_| err_body("InvalidArgument", &format!("invalid {field}")))
}

pub(super) fn parse_optional_uuid(raw: Option<&str>, field: &str) -> RpcResult<Option<Uuid>> {
    raw.map(|value| parse_uuid(value, field)).transpose()
}

pub(super) fn parse_focus_target(
    host_id: &str,
    remote_epoch: &str,
    terminal_id: Option<&str>,
    pane_id: Option<&str>,
) -> RpcResult<PluginNotificationFocus> {
    let host_id = parse_uuid(host_id, "host_id")?;
    let remote_epoch = parse_uuid(remote_epoch, "remote_epoch")?;
    let terminal_id = parse_optional_uuid(terminal_id, "terminal_id")?;
    let pane_id = parse_optional_uuid(pane_id, "pane_id")?;
    if terminal_id.is_none() && pane_id.is_none() {
        return Err(err_body(
            "InvalidArgument",
            "missing terminal_id or pane_id",
        ));
    }
    Ok(PluginNotificationFocus {
        host_id,
        remote_epoch,
        terminal_id,
        pane_id,
    })
}

#[expect(clippy::too_many_arguments)]
pub(super) async fn handle_rpc(
    handle: &ExtensionServerHandle,
    cmd_tx: &async_channel::Sender<OutboundCommand>,
    reply_tx: &async_channel::Sender<ReplyCommand>,
    hub_sub: &mut HubSubSlot,
    plugin_id: &str,
    generation: Uuid,
    peer_pid: Option<u32>,
    granted: &BTreeSet<PluginPermission>,
    request_id: Option<String>,
    body: Body,
) -> Option<Body> {
    let mut ctx = RpcContext {
        handle,
        cmd_tx,
        reply_tx,
        hub_sub,
        plugin_id,
        generation,
        peer_pid,
        granted,
        request_id,
    };

    match body {
        Body::Ping(_) => Some(Body::Pong(Pong {})),
        Body::FocusDesktopTarget(focus) => ui_actions::focus_desktop_target(&ctx, focus),
        Body::PluginStorageGet(req) => storage::storage_get(&ctx, req),
        Body::PluginStorageSet(req) => storage::storage_set(&ctx, req),
        Body::PluginStorageDelete(req) => storage::storage_delete(&ctx, req),
        Body::PluginHttpRequest(req) => storage::http_request(&ctx, req),
        Body::ReadPluginConfigDirRequest(req) => storage::read_config_dir(&ctx, req),
        Body::WorkspaceReadFileRequest(req) => workspace::read_file(&ctx, req),
        Body::WorkspaceListDirRequest(req) => workspace::list_dir(&ctx, req),
        Body::WorkspaceGitQueryRequest(req) => workspace::git_query(&ctx, req),
        Body::WorkspaceScmQueryRequest(req) => workspace::scm_query(&ctx, req),
        Body::RegisterService(reg) => services::register_service(&ctx, reg),
        Body::CallService(call) => services::call_service(&ctx, call),
        Body::SubscribeService(sub) => services::subscribe_service(&ctx, sub),
        Body::PublishServiceEvent(ev) => services::publish_service_event(&ctx, ev),
        Body::RegisterPluginCommands(req) => ui_actions::register_plugin_commands(&ctx, req),
        Body::LaunchPluginPane(req) => ui_actions::launch_plugin_pane(&ctx, req),
        Body::RequestSessionRestore(req) => ui_actions::request_session_restore(&ctx, req),
        Body::RegisterPaneResume(req) => ui_actions::register_pane_resume(&ctx, req),
        Body::ClearPaneResume(req) => ui_actions::clear_pane_resume(&ctx, req),
        Body::SendPluginNotification(req) => ui_actions::send_plugin_notification(&ctx, req),
        Body::DismissPluginNotification(req) => ui_actions::dismiss_plugin_notification(&ctx, req),
        Body::ListHubHosts(_) => hub::list_hub_hosts(&ctx),
        Body::ListHubTerminals(query) => hub::list_hub_terminals(&ctx, query),
        Body::HubFocusTerminal(req) => hub::hub_focus_terminal(&ctx, req),
        Body::SubscribeHubEvents(sub) => hub::subscribe_hub_events(&mut ctx, sub),
        Body::OpenPluginPane(req) => panes::open_plugin_pane(&ctx, req),
        Body::PaneSurfaceAttached(req) => panes::pane_surface_attached(&ctx, req),
        Body::PresentPaneFrame(frame) => panes::present_pane_frame(&ctx, frame),
        Body::PresentUiTree(tree) => panes::present_ui_tree(&ctx, tree),
        Body::PaneHostRequest(req) => panes::pane_host_request(&ctx, req),
        _ => Some(fault_body(
            "UnsupportedCapability",
            "unsupported ExtensionHost RPC",
        )),
    }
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

const MAX_INFLIGHT_BACKGROUND_RPCS: usize = 16;
const MAX_INFLIGHT_BACKGROUND_RPCS_PER_PLUGIN: usize = 4;

struct InflightGuard {
    cmd_tx: async_channel::Sender<ActorOp>,
    plugin_id: String,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        let plugin_id = std::mem::take(&mut self.plugin_id);
        let _ = self.cmd_tx.try_send(Box::new(move |inner| {
            inner.inflight_bg_rpcs_global = inner.inflight_bg_rpcs_global.saturating_sub(1);
            if let Some(count) = inner.inflight_bg_rpcs_by_plugin.get_mut(&plugin_id) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    inner.inflight_bg_rpcs_by_plugin.remove(&plugin_id);
                }
            }
        }));
    }
}

fn spawn_async_rpc(
    handle: &ExtensionServerHandle,
    plugin_id: &str,
    reply_tx: &async_channel::Sender<ReplyCommand>,
    request_id: Option<String>,
    thread_name: &str,
    op: impl FnOnce() -> std::result::Result<Body, ProtocolFault> + Send + 'static,
) -> Option<Body> {
    let pid_owned = plugin_id.to_owned();
    let acquired = handle.with_state(move |inner| {
        let per_plugin = inner
            .inflight_bg_rpcs_by_plugin
            .get(&pid_owned)
            .copied()
            .unwrap_or(0);
        if inner.inflight_bg_rpcs_global >= MAX_INFLIGHT_BACKGROUND_RPCS
            || per_plugin >= MAX_INFLIGHT_BACKGROUND_RPCS_PER_PLUGIN
        {
            return false;
        }
        inner.inflight_bg_rpcs_global += 1;
        *inner
            .inflight_bg_rpcs_by_plugin
            .entry(pid_owned)
            .or_insert(0) += 1;
        true
    });
    if !acquired {
        return Some(fault_body(
            "ResourceExhausted",
            "too many concurrent background plugin RPCs",
        ));
    }
    let guard = InflightGuard {
        cmd_tx: handle.cmd_tx.clone(),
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
        return Some(fault_body(
            "Internal",
            "failed to spawn background RPC worker",
        ));
    }
    None
}
