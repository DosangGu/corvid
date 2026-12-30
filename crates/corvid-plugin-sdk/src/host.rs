use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use compio::io::util::Splittable;
use compio::time::timeout;
use corvid_extension_host::{ENV_PLUGIN_AUTH_TOKEN, PluginPermission};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    CallService, DismissPluginNotification, FocusDesktopTarget, LaunchPluginPane, ListHubHosts,
    ListHubTerminals, PluginCommandContribution, PluginHttpHeader, PluginHttpRequest,
    PluginLaunchTarget as WireLaunchTarget, PluginRetired, PluginStorageDelete, PluginStorageGet,
    PluginStorageSet, PublishServiceEvent, RegisterPlugin, RegisterPluginCommands, RegisterService,
    RequestSessionRestore, SendPluginNotification, ServiceResponse, SessionRestoreMode,
    SubscribeHubEvents, SubscribeService, WorkspaceGitQueryRequest as WireWorkspaceGitQueryRequest,
    WorkspaceListDirRequest as WireWorkspaceListDirRequest,
    WorkspaceReadFileRequest as WireWorkspaceReadFileRequest,
    WorkspaceScmQueryRequest as WireWorkspaceScmQueryRequest,
};
use corvid_protocol::{
    COMMAND_TIMEOUT, CompioFrameReader, CompioFrameWriter, DESKTOP_FOCUS_TARGET_CAPABILITY,
    EXTENSION_HOST_CAPABILITY, EXTENSION_PLUGIN_PANES_CAPABILITY, EXTENSION_SERVICE_BUS_CAPABILITY,
    FrameRole, PeerRole, ProtocolFault, check_hello_result, hello,
};
use uuid::Uuid;

use crate::env::PluginEnv;
use crate::error::SdkError;
use crate::types::{
    FocusTarget, HostEvent, HostInfo, HttpHeader, HttpRequest, HttpResponse, HubEvent, HubTopic,
    PaneLaunchRequest, PaneLaunchTarget, PluginCommand, PluginNotification,
    PluginNotificationAction, RestoreSessionMode, RestoreSessionRequest, ServiceCall, ServiceEvent,
    TerminalInfo, WorkspaceDirEntry, WorkspaceGitQueryRequest, WorkspaceGitQueryResponse,
    WorkspaceListDirResponse, WorkspaceReadFileRequest, WorkspaceReadFileResponse,
    WorkspaceScmQueryRequest, WorkspaceScmQueryResponse,
};

const SDK_RPC_TIMEOUT: Duration = Duration::from_secs(20);
const EVENT_FLUSH_TIMEOUT: Duration = Duration::from_millis(250);

type ReplyTx<T> = async_channel::Sender<Result<T, SdkError>>;
type ReadyInfo = (Vec<PluginPermission>, bool, bool, Option<u32>);

pub(crate) enum Outbound {
    Rpc { body: Body, reply: ReplyTx<Body> },
    OneWay { body: Body, reply: ReplyTx<()> },
}

#[derive(Clone)]
pub struct HostClient {
    plugin_id: String,
    granted: Vec<PluginPermission>,
    supports_service_bus: bool,
    supports_plugin_panes: bool,
    host_pid: Option<u32>,
    tx: async_channel::Sender<Outbound>,
}

pub struct HostEventReceiver {
    rx: async_channel::Receiver<HostEvent>,
}

impl HostEventReceiver {
    pub fn next(&self) -> Option<HostEvent> {
        self.rx.recv_blocking().ok()
    }

    pub fn try_next(&self) -> Option<HostEvent> {
        self.rx.try_recv().ok()
    }

    pub async fn next_async(&self) -> Option<HostEvent> {
        self.rx.recv().await.ok()
    }
}

impl HostClient {
    pub fn connect_from_env(
        requested_permissions: &[PluginPermission],
    ) -> Result<(Self, HostEventReceiver), SdkError> {
        let env = PluginEnv::from_env()?;
        Self::connect_with_token(
            &env.extension_runtime_dir,
            &env.plugin_id,
            &env.plugin_version,
            requested_permissions,
            env.auth_token,
        )
    }

    pub fn connect(
        runtime_dir: &Path,
        plugin_id: &str,
        plugin_version: &str,
        requested_permissions: &[PluginPermission],
    ) -> Result<(Self, HostEventReceiver), SdkError> {
        let auth_token = std::env::var(ENV_PLUGIN_AUTH_TOKEN)
            .ok()
            .filter(|v| !v.is_empty());
        Self::connect_with_token(
            runtime_dir,
            plugin_id,
            plugin_version,
            requested_permissions,
            auth_token,
        )
    }

    pub fn connect_with_token(
        runtime_dir: &Path,
        plugin_id: &str,
        plugin_version: &str,
        requested_permissions: &[PluginPermission],
        auth_token: Option<String>,
    ) -> Result<(Self, HostEventReceiver), SdkError> {
        let runtime_dir = runtime_dir.to_path_buf();
        let plugin_id_owned = plugin_id.to_owned();
        let worker_plugin_id = plugin_id_owned.clone();
        let plugin_version = plugin_version.to_owned();
        let requested: Vec<String> = requested_permissions
            .iter()
            .map(|p| p.as_str().to_owned())
            .collect();

        let (cmd_tx, cmd_rx) = async_channel::bounded::<Outbound>(32);
        let (stage_tx, stage_rx) = async_channel::bounded::<HostEvent>(256);
        let (event_tx, event_rx) = async_channel::bounded::<HostEvent>(64);
        let (ready_tx, ready_rx) = async_channel::bounded::<Result<ReadyInfo, SdkError>>(1);

        corvid_async::task::worker("corvid-sdk-host", move |runtime| {
            runtime.block_on(async move {
                let stage_rx_for_forward = stage_rx.clone();
                let mut forward_task = corvid_async::task::spawn(async move {
                    while let Ok(ev) = stage_rx_for_forward.recv().await {
                        if event_tx.send(ev).await.is_err() {
                            break;
                        }
                    }
                });
                let stage_tx_ref = stage_tx.clone();
                if let Err(err) = run_host_session(
                    &runtime_dir,
                    &worker_plugin_id,
                    &plugin_version,
                    requested,
                    auth_token,
                    cmd_rx,
                    stage_tx_ref,
                    stage_rx,
                    &ready_tx,
                )
                .await
                {
                    let _ = ready_tx.try_send(Err(err));
                }
                drop(stage_tx);
                if timeout(EVENT_FLUSH_TIMEOUT, &mut forward_task)
                    .await
                    .is_err()
                {
                    forward_task.abort();
                    let _ = forward_task.await;
                }
            });
        })
        .map_err(|e| SdkError::Connection(e.to_string()))?;

        let (granted, supports_service_bus, supports_plugin_panes, host_pid) =
            ready_rx.recv_blocking().map_err(|_| SdkError::Closed)??;
        Ok((
            Self {
                plugin_id: plugin_id_owned,
                granted,
                supports_service_bus,
                supports_plugin_panes,
                host_pid,
                tx: cmd_tx,
            },
            HostEventReceiver { rx: event_rx },
        ))
    }

    pub fn granted_permissions(&self) -> &[PluginPermission] {
        &self.granted
    }

    pub fn supports_service_bus(&self) -> bool {
        self.supports_service_bus
    }

    pub fn supports_plugin_panes(&self) -> bool {
        self.supports_plugin_panes
    }

    /// OS process ID of the connected ExtensionHost peer, when authenticated by the local transport.
    pub fn host_pid(&self) -> Option<u32> {
        self.host_pid
    }

    pub(crate) fn call_rpc_sync<T>(
        &self,
        body: Body,
        decode: impl FnOnce(Body) -> Result<T, SdkError>,
    ) -> Result<T, SdkError> {
        let (reply_tx, reply_rx) = async_channel::bounded(1);
        self.tx
            .send_blocking(Outbound::Rpc {
                body,
                reply: reply_tx,
            })
            .map_err(|_| SdkError::Closed)?;
        let body = reply_rx.recv_blocking().map_err(|_| SdkError::Closed)??;
        decode(body)
    }

    pub(crate) async fn call_rpc_async<T>(
        &self,
        body: Body,
        decode: impl FnOnce(Body) -> Result<T, SdkError>,
    ) -> Result<T, SdkError> {
        let (reply_tx, reply_rx) = async_channel::bounded(1);
        self.tx
            .send(Outbound::Rpc {
                body,
                reply: reply_tx,
            })
            .await
            .map_err(|_| SdkError::Closed)?;
        let body = reply_rx.recv().await.map_err(|_| SdkError::Closed)??;
        decode(body)
    }

    fn send_one_way_sync(&self, body: Body) -> Result<(), SdkError> {
        let (reply_tx, reply_rx) = async_channel::bounded(1);
        self.tx
            .send_blocking(Outbound::OneWay {
                body,
                reply: reply_tx,
            })
            .map_err(|_| SdkError::Closed)?;
        reply_rx.recv_blocking().map_err(|_| SdkError::Closed)?
    }

    async fn send_one_way_async(&self, body: Body) -> Result<(), SdkError> {
        let (reply_tx, reply_rx) = async_channel::bounded(1);
        self.tx
            .send(Outbound::OneWay {
                body,
                reply: reply_tx,
            })
            .await
            .map_err(|_| SdkError::Closed)?;
        reply_rx.recv().await.map_err(|_| SdkError::Closed)?
    }

    fn focus_target_body(&self, target: FocusTarget) -> Body {
        Body::FocusDesktopTarget(FocusDesktopTarget {
            host_id: target.host_id.to_string(),
            remote_epoch: target.remote_epoch.to_string(),
            terminal_id: target.terminal_id.map(|u| u.to_string()),
            pane_id: target.pane_id.map(|u| u.to_string()),
        })
    }

    pub fn focus_target(&self, target: FocusTarget) -> Result<(), SdkError> {
        self.call_rpc_sync(self.focus_target_body(target), decode_unit)
    }

    pub async fn focus_target_async(&self, target: FocusTarget) -> Result<(), SdkError> {
        self.call_rpc_async(self.focus_target_body(target), decode_unit)
            .await
    }

    fn register_services_body(&self, service_ids: &[&str]) -> Body {
        Body::RegisterService(RegisterService {
            plugin_id: self.plugin_id.clone(),
            service_ids: service_ids.iter().map(|s| (*s).to_owned()).collect(),
        })
    }

    pub fn register_services(&self, service_ids: &[&str]) -> Result<Vec<String>, SdkError> {
        self.call_rpc_sync(self.register_services_body(service_ids), decode_services)
    }

    pub async fn register_services_async(
        &self,
        service_ids: &[&str],
    ) -> Result<Vec<String>, SdkError> {
        self.call_rpc_async(self.register_services_body(service_ids), decode_services)
            .await
    }

    fn call_service_body(
        host_id: Option<Uuid>,
        service_id: &str,
        method: &str,
        payload_json: &[u8],
    ) -> Body {
        Body::CallService(CallService {
            service_id: service_id.to_owned(),
            method: method.to_owned(),
            payload_json: payload_json.to_vec(),
            host_id: host_id.map(|id| id.to_string()),
        })
    }

    pub fn call_service(
        &self,
        service_id: &str,
        method: &str,
        payload_json: &[u8],
    ) -> Result<Vec<u8>, SdkError> {
        self.call_rpc_sync(
            Self::call_service_body(None, service_id, method, payload_json),
            decode_service_bytes,
        )
    }

    pub fn call_service_on_host(
        &self,
        host_id: Uuid,
        service_id: &str,
        method: &str,
        payload_json: &[u8],
    ) -> Result<Vec<u8>, SdkError> {
        self.call_rpc_sync(
            Self::call_service_body(Some(host_id), service_id, method, payload_json),
            decode_service_bytes,
        )
    }

    pub async fn call_service_async(
        &self,
        service_id: &str,
        method: &str,
        payload_json: &[u8],
    ) -> Result<Vec<u8>, SdkError> {
        self.call_rpc_async(
            Self::call_service_body(None, service_id, method, payload_json),
            decode_service_bytes,
        )
        .await
    }

    pub async fn call_service_on_host_async(
        &self,
        host_id: Uuid,
        service_id: &str,
        method: &str,
        payload_json: &[u8],
    ) -> Result<Vec<u8>, SdkError> {
        self.call_rpc_async(
            Self::call_service_body(Some(host_id), service_id, method, payload_json),
            decode_service_bytes,
        )
        .await
    }

    pub fn call_service_json<Req: serde::Serialize, Res: serde::de::DeserializeOwned>(
        &self,
        service_id: &str,
        method: &str,
        request: &Req,
    ) -> Result<Res, SdkError> {
        let payload =
            serde_json::to_vec(request).map_err(|e| SdkError::InvalidArgument(e.to_string()))?;
        let bytes = self.call_service(service_id, method, &payload)?;
        serde_json::from_slice(&bytes).map_err(|e| SdkError::Protocol {
            code: "InvalidPayload".into(),
            message: e.to_string(),
        })
    }

    pub fn call_service_json_on_host<Req: serde::Serialize, Res: serde::de::DeserializeOwned>(
        &self,
        host_id: Uuid,
        service_id: &str,
        method: &str,
        request: &Req,
    ) -> Result<Res, SdkError> {
        let payload =
            serde_json::to_vec(request).map_err(|e| SdkError::InvalidArgument(e.to_string()))?;
        let bytes = self.call_service_on_host(host_id, service_id, method, &payload)?;
        serde_json::from_slice(&bytes).map_err(|e| SdkError::Protocol {
            code: "InvalidPayload".into(),
            message: e.to_string(),
        })
    }

    pub async fn call_service_json_async<
        Req: serde::Serialize,
        Res: serde::de::DeserializeOwned,
    >(
        &self,
        service_id: &str,
        method: &str,
        request: &Req,
    ) -> Result<Res, SdkError> {
        let payload =
            serde_json::to_vec(request).map_err(|e| SdkError::InvalidArgument(e.to_string()))?;
        let bytes = self
            .call_service_async(service_id, method, &payload)
            .await?;
        serde_json::from_slice(&bytes).map_err(|e| SdkError::Protocol {
            code: "InvalidPayload".into(),
            message: e.to_string(),
        })
    }

    pub async fn call_service_json_on_host_async<
        Req: serde::Serialize,
        Res: serde::de::DeserializeOwned,
    >(
        &self,
        host_id: Uuid,
        service_id: &str,
        method: &str,
        request: &Req,
    ) -> Result<Res, SdkError> {
        let payload =
            serde_json::to_vec(request).map_err(|e| SdkError::InvalidArgument(e.to_string()))?;
        let bytes = self
            .call_service_on_host_async(host_id, service_id, method, &payload)
            .await?;
        serde_json::from_slice(&bytes).map_err(|e| SdkError::Protocol {
            code: "InvalidPayload".into(),
            message: e.to_string(),
        })
    }

    fn service_response_body(
        call_id: &str,
        ok: bool,
        payload_json: Vec<u8>,
        error_code: Option<&str>,
        error_message: Option<&str>,
    ) -> Body {
        Body::ServiceResponse(ServiceResponse {
            call_id: call_id.to_owned(),
            ok,
            payload_json,
            error_code: error_code.map(str::to_owned),
            error_message: error_message.map(str::to_owned),
        })
    }

    pub fn respond_service_call(&self, call_id: &str, payload_json: &[u8]) -> Result<(), SdkError> {
        self.send_one_way_sync(Self::service_response_body(
            call_id,
            true,
            payload_json.to_vec(),
            None,
            None,
        ))
    }

    pub async fn respond_service_call_async(
        &self,
        call_id: &str,
        payload_json: &[u8],
    ) -> Result<(), SdkError> {
        self.send_one_way_async(Self::service_response_body(
            call_id,
            true,
            payload_json.to_vec(),
            None,
            None,
        ))
        .await
    }

    pub fn respond_service_error(
        &self,
        call_id: &str,
        error_code: &str,
        error_message: &str,
    ) -> Result<(), SdkError> {
        self.send_one_way_sync(Self::service_response_body(
            call_id,
            false,
            Vec::new(),
            Some(error_code),
            Some(error_message),
        ))
    }

    pub async fn respond_service_error_async(
        &self,
        call_id: &str,
        error_code: &str,
        error_message: &str,
    ) -> Result<(), SdkError> {
        self.send_one_way_async(Self::service_response_body(
            call_id,
            false,
            Vec::new(),
            Some(error_code),
            Some(error_message),
        ))
        .await
    }

    fn subscribe_service_body(
        service_id: &str,
        topics: &[&str],
        host_id: Option<Uuid>,
        unsubscribe: bool,
    ) -> Body {
        Body::SubscribeService(SubscribeService {
            service_id: service_id.to_owned(),
            topics: topics.iter().map(|s| (*s).to_owned()).collect(),
            host_id: host_id.map(|id| id.to_string()),
            unsubscribe,
        })
    }

    pub fn subscribe_service(&self, service_id: &str, topics: &[&str]) -> Result<(), SdkError> {
        self.call_rpc_sync(
            Self::subscribe_service_body(service_id, topics, None, false),
            decode_unit,
        )
    }

    pub async fn subscribe_service_async(
        &self,
        service_id: &str,
        topics: &[&str],
    ) -> Result<(), SdkError> {
        self.call_rpc_async(
            Self::subscribe_service_body(service_id, topics, None, false),
            decode_unit,
        )
        .await
    }

    pub fn subscribe_service_on_host(
        &self,
        host_id: Uuid,
        service_id: &str,
        topics: &[&str],
    ) -> Result<(), SdkError> {
        self.call_rpc_sync(
            Self::subscribe_service_body(service_id, topics, Some(host_id), false),
            decode_unit,
        )
    }

    pub async fn subscribe_service_on_host_async(
        &self,
        host_id: Uuid,
        service_id: &str,
        topics: &[&str],
    ) -> Result<(), SdkError> {
        self.call_rpc_async(
            Self::subscribe_service_body(service_id, topics, Some(host_id), false),
            decode_unit,
        )
        .await
    }

    pub fn unsubscribe_service(&self, service_id: &str) -> Result<(), SdkError> {
        self.call_rpc_sync(
            Self::subscribe_service_body(service_id, &[], None, true),
            decode_unit,
        )
    }

    pub async fn unsubscribe_service_async(&self, service_id: &str) -> Result<(), SdkError> {
        self.call_rpc_async(
            Self::subscribe_service_body(service_id, &[], None, true),
            decode_unit,
        )
        .await
    }

    pub fn unsubscribe_service_on_host(
        &self,
        host_id: Uuid,
        service_id: &str,
    ) -> Result<(), SdkError> {
        self.call_rpc_sync(
            Self::subscribe_service_body(service_id, &[], Some(host_id), true),
            decode_unit,
        )
    }

    pub async fn unsubscribe_service_on_host_async(
        &self,
        host_id: Uuid,
        service_id: &str,
    ) -> Result<(), SdkError> {
        self.call_rpc_async(
            Self::subscribe_service_body(service_id, &[], Some(host_id), true),
            decode_unit,
        )
        .await
    }

    fn publish_service_event_body(service_id: &str, topic: &str, payload_json: &[u8]) -> Body {
        Body::PublishServiceEvent(PublishServiceEvent {
            service_id: service_id.to_owned(),
            topic: topic.to_owned(),
            payload_json: payload_json.to_vec(),
        })
    }

    pub fn publish_service_event(
        &self,
        service_id: &str,
        topic: &str,
        payload_json: &[u8],
    ) -> Result<(), SdkError> {
        self.call_rpc_sync(
            Self::publish_service_event_body(service_id, topic, payload_json),
            decode_unit,
        )
    }

    pub async fn publish_service_event_async(
        &self,
        service_id: &str,
        topic: &str,
        payload_json: &[u8],
    ) -> Result<(), SdkError> {
        self.call_rpc_async(
            Self::publish_service_event_body(service_id, topic, payload_json),
            decode_unit,
        )
        .await
    }

    pub fn publish_service_event_json<T: serde::Serialize>(
        &self,
        service_id: &str,
        topic: &str,
        payload: &T,
    ) -> Result<(), SdkError> {
        let bytes =
            serde_json::to_vec(payload).map_err(|e| SdkError::InvalidArgument(e.to_string()))?;
        self.publish_service_event(service_id, topic, &bytes)
    }

    pub async fn publish_service_event_json_async<T: serde::Serialize>(
        &self,
        service_id: &str,
        topic: &str,
        payload: &T,
    ) -> Result<(), SdkError> {
        let bytes =
            serde_json::to_vec(payload).map_err(|e| SdkError::InvalidArgument(e.to_string()))?;
        self.publish_service_event_async(service_id, topic, &bytes)
            .await
    }

    fn session_restore_body(&self, request: RestoreSessionRequest) -> Body {
        Body::RequestSessionRestore(RequestSessionRestore {
            plugin_id: self.plugin_id.clone(),
            workspace_id: request.workspace_id,
            pane_id: request.pane_id,
            mode: match request.mode {
                RestoreSessionMode::Inspect => SessionRestoreMode::Inspect as i32,
                RestoreSessionMode::Resume => SessionRestoreMode::Resume as i32,
                RestoreSessionMode::Retry => SessionRestoreMode::Retry as i32,
            },
            host_id: request.host_id.map(|id| id.to_string()),
        })
    }

    pub fn request_session_restore(&self, request: RestoreSessionRequest) -> Result<(), SdkError> {
        self.call_rpc_sync(self.session_restore_body(request), decode_unit)
    }

    pub async fn request_session_restore_async(
        &self,
        request: RestoreSessionRequest,
    ) -> Result<(), SdkError> {
        self.call_rpc_async(self.session_restore_body(request), decode_unit)
            .await
    }

    fn register_pane_resume_body(&self, request: crate::types::RegisterPaneResumeRequest) -> Body {
        Body::RegisterPaneResume(corvid_protocol::wire::RegisterPaneResume {
            plugin_id: self.plugin_id.clone(),
            host_id: request.host_id.map(|id| id.to_string()),
            epoch: request.epoch.to_string(),
            pane_id: request.pane_id.to_string(),
            argv: request.argv,
            cwd: request.cwd,
            cwd_required: request.cwd_required,
            owner_pid: request.owner_pid,
        })
    }

    pub fn register_pane_resume(
        &self,
        request: crate::types::RegisterPaneResumeRequest,
    ) -> Result<(), SdkError> {
        self.call_rpc_sync(self.register_pane_resume_body(request), decode_unit)
    }

    pub async fn register_pane_resume_async(
        &self,
        request: crate::types::RegisterPaneResumeRequest,
    ) -> Result<(), SdkError> {
        self.call_rpc_async(self.register_pane_resume_body(request), decode_unit)
            .await
    }

    fn clear_pane_resume_body(&self, request: crate::types::ClearPaneResumeRequest) -> Body {
        Body::ClearPaneResume(corvid_protocol::wire::ClearPaneResume {
            plugin_id: self.plugin_id.clone(),
            host_id: request.host_id.map(|id| id.to_string()),
            epoch: request.epoch.to_string(),
            pane_id: request.pane_id.to_string(),
        })
    }

    pub fn clear_pane_resume(
        &self,
        request: crate::types::ClearPaneResumeRequest,
    ) -> Result<(), SdkError> {
        self.call_rpc_sync(self.clear_pane_resume_body(request), decode_unit)
    }

    pub async fn clear_pane_resume_async(
        &self,
        request: crate::types::ClearPaneResumeRequest,
    ) -> Result<(), SdkError> {
        self.call_rpc_async(self.clear_pane_resume_body(request), decode_unit)
            .await
    }

    fn notify_body(&self, notification: PluginNotification) -> Body {
        let (focus_target, action_id) = match notification.action {
            Some(PluginNotificationAction::FocusTerminal(target)) => (
                Some(FocusDesktopTarget {
                    host_id: target.host_id.to_string(),
                    remote_epoch: target.remote_epoch.to_string(),
                    terminal_id: target.terminal_id.map(|u| u.to_string()),
                    pane_id: target.pane_id.map(|u| u.to_string()),
                }),
                None,
            ),
            Some(PluginNotificationAction::InvokeAction { action_id }) => (None, Some(action_id)),
            None => (None, None),
        };
        Body::SendPluginNotification(SendPluginNotification {
            plugin_id: self.plugin_id.clone(),
            notification_id: notification.id,
            title: notification.title,
            body: notification.body,
            sound: notification.sound,
            focus_target,
            action_id,
        })
    }

    pub fn notify(&self, notification: PluginNotification) -> Result<(), SdkError> {
        self.call_rpc_sync(self.notify_body(notification), decode_unit)
    }

    pub async fn notify_async(&self, notification: PluginNotification) -> Result<(), SdkError> {
        self.call_rpc_async(self.notify_body(notification), decode_unit)
            .await
    }

    fn dismiss_notification_body(&self, notification_id: &str) -> Body {
        Body::DismissPluginNotification(DismissPluginNotification {
            plugin_id: self.plugin_id.clone(),
            notification_id: notification_id.to_owned(),
        })
    }

    pub fn dismiss_notification(&self, notification_id: &str) -> Result<(), SdkError> {
        self.call_rpc_sync(self.dismiss_notification_body(notification_id), decode_unit)
    }

    pub async fn dismiss_notification_async(&self, notification_id: &str) -> Result<(), SdkError> {
        self.call_rpc_async(self.dismiss_notification_body(notification_id), decode_unit)
            .await
    }

    fn storage_get_body(&self, key: &str) -> Body {
        Body::PluginStorageGet(PluginStorageGet {
            plugin_id: self.plugin_id.clone(),
            key: key.to_owned(),
        })
    }

    pub fn storage_get(&self, key: &str) -> Result<Option<Vec<u8>>, SdkError> {
        self.call_rpc_sync(self.storage_get_body(key), decode_storage_get)
    }

    pub async fn storage_get_async(&self, key: &str) -> Result<Option<Vec<u8>>, SdkError> {
        self.call_rpc_async(self.storage_get_body(key), decode_storage_get)
            .await
    }

    fn storage_set_body(&self, key: &str, value: &[u8]) -> Body {
        Body::PluginStorageSet(PluginStorageSet {
            plugin_id: self.plugin_id.clone(),
            key: key.to_owned(),
            value: value.to_vec(),
        })
    }

    pub fn storage_set(&self, key: &str, value: &[u8]) -> Result<(), SdkError> {
        self.call_rpc_sync(self.storage_set_body(key, value), decode_storage_set)
    }

    pub async fn storage_set_async(&self, key: &str, value: &[u8]) -> Result<(), SdkError> {
        self.call_rpc_async(self.storage_set_body(key, value), decode_storage_set)
            .await
    }

    fn storage_delete_body(&self, key: &str) -> Body {
        Body::PluginStorageDelete(PluginStorageDelete {
            plugin_id: self.plugin_id.clone(),
            key: key.to_owned(),
        })
    }

    pub fn storage_delete(&self, key: &str) -> Result<bool, SdkError> {
        self.call_rpc_sync(self.storage_delete_body(key), decode_storage_delete)
    }

    pub async fn storage_delete_async(&self, key: &str) -> Result<bool, SdkError> {
        self.call_rpc_async(self.storage_delete_body(key), decode_storage_delete)
            .await
    }

    fn http_request_body(&self, request: HttpRequest) -> Body {
        Body::PluginHttpRequest(PluginHttpRequest {
            plugin_id: self.plugin_id.clone(),
            method: request.method,
            url: request.url,
            headers: request
                .headers
                .into_iter()
                .map(|h| PluginHttpHeader {
                    name: h.name,
                    value: h.value,
                })
                .collect(),
            body: request.body,
            timeout_ms: request.timeout_ms,
        })
    }

    pub fn http_request(&self, request: HttpRequest) -> Result<HttpResponse, SdkError> {
        self.call_rpc_sync(self.http_request_body(request), decode_http)
    }

    pub async fn http_request_async(&self, request: HttpRequest) -> Result<HttpResponse, SdkError> {
        self.call_rpc_async(self.http_request_body(request), decode_http)
            .await
    }

    fn workspace_read_file_body(request: WorkspaceReadFileRequest) -> Body {
        Body::WorkspaceReadFileRequest(WireWorkspaceReadFileRequest {
            workspace_id: request.workspace_id.to_string(),
            relative_path: request.relative_path,
            max_bytes: request.max_bytes,
            offset: request.offset,
            host_id: request.host_id.map(|id| id.to_string()),
        })
    }

    pub fn workspace_read_file(
        &self,
        request: WorkspaceReadFileRequest,
    ) -> Result<WorkspaceReadFileResponse, SdkError> {
        self.call_rpc_sync(
            Self::workspace_read_file_body(request),
            decode_workspace_read_file,
        )
    }

    pub async fn workspace_read_file_async(
        &self,
        request: WorkspaceReadFileRequest,
    ) -> Result<WorkspaceReadFileResponse, SdkError> {
        self.call_rpc_async(
            Self::workspace_read_file_body(request),
            decode_workspace_read_file,
        )
        .await
    }

    fn workspace_list_dir_body(
        host_id: Option<Uuid>,
        workspace_id: Uuid,
        relative_path: &str,
    ) -> Body {
        Body::WorkspaceListDirRequest(WireWorkspaceListDirRequest {
            workspace_id: workspace_id.to_string(),
            relative_path: relative_path.to_owned(),
            host_id: host_id.map(|id| id.to_string()),
        })
    }

    pub fn workspace_list_dir(
        &self,
        workspace_id: Uuid,
        relative_path: &str,
    ) -> Result<WorkspaceListDirResponse, SdkError> {
        self.call_rpc_sync(
            Self::workspace_list_dir_body(None, workspace_id, relative_path),
            decode_workspace_list_dir,
        )
    }

    pub fn workspace_list_dir_on_host(
        &self,
        host_id: Uuid,
        workspace_id: Uuid,
        relative_path: &str,
    ) -> Result<WorkspaceListDirResponse, SdkError> {
        self.call_rpc_sync(
            Self::workspace_list_dir_body(Some(host_id), workspace_id, relative_path),
            decode_workspace_list_dir,
        )
    }

    pub async fn workspace_list_dir_async(
        &self,
        workspace_id: Uuid,
        relative_path: &str,
    ) -> Result<WorkspaceListDirResponse, SdkError> {
        self.call_rpc_async(
            Self::workspace_list_dir_body(None, workspace_id, relative_path),
            decode_workspace_list_dir,
        )
        .await
    }

    pub async fn workspace_list_dir_on_host_async(
        &self,
        host_id: Uuid,
        workspace_id: Uuid,
        relative_path: &str,
    ) -> Result<WorkspaceListDirResponse, SdkError> {
        self.call_rpc_async(
            Self::workspace_list_dir_body(Some(host_id), workspace_id, relative_path),
            decode_workspace_list_dir,
        )
        .await
    }

    fn workspace_git_query_body(request: WorkspaceGitQueryRequest) -> Body {
        Body::WorkspaceGitQueryRequest(WireWorkspaceGitQueryRequest {
            workspace_id: request.workspace_id.to_string(),
            op: request.op,
            args: request.args,
            max_bytes: request.max_bytes,
            host_id: request.host_id.map(|id| id.to_string()),
        })
    }

    pub fn workspace_git_query(
        &self,
        request: WorkspaceGitQueryRequest,
    ) -> Result<WorkspaceGitQueryResponse, SdkError> {
        self.call_rpc_sync(
            Self::workspace_git_query_body(request),
            decode_workspace_git_query,
        )
    }

    pub async fn workspace_git_query_async(
        &self,
        request: WorkspaceGitQueryRequest,
    ) -> Result<WorkspaceGitQueryResponse, SdkError> {
        self.call_rpc_async(
            Self::workspace_git_query_body(request),
            decode_workspace_git_query,
        )
        .await
    }

    fn workspace_scm_query_body(request: WorkspaceScmQueryRequest) -> Body {
        Body::WorkspaceScmQueryRequest(WireWorkspaceScmQueryRequest {
            workspace_id: request.workspace_id.to_string(),
            op: request.op,
            state: request.state,
            limit: request.limit,
            pr_number: request.pr_number,
            body: request.body,
            max_bytes: request.max_bytes,
            host_id: request.host_id.map(|id| id.to_string()),
        })
    }

    pub fn workspace_scm_query(
        &self,
        request: WorkspaceScmQueryRequest,
    ) -> Result<WorkspaceScmQueryResponse, SdkError> {
        self.call_rpc_sync(
            Self::workspace_scm_query_body(request),
            decode_workspace_scm_query,
        )
    }

    pub async fn workspace_scm_query_async(
        &self,
        request: WorkspaceScmQueryRequest,
    ) -> Result<WorkspaceScmQueryResponse, SdkError> {
        self.call_rpc_async(
            Self::workspace_scm_query_body(request),
            decode_workspace_scm_query,
        )
        .await
    }

    fn register_commands_body(&self, commands: &[PluginCommand]) -> Body {
        Body::RegisterPluginCommands(RegisterPluginCommands {
            plugin_id: self.plugin_id.clone(),
            commands: commands
                .iter()
                .map(|cmd| PluginCommandContribution {
                    id: cmd.id.clone(),
                    title: cmd.title.clone(),
                    action_id: cmd.action_id.clone(),
                })
                .collect(),
        })
    }

    pub fn register_commands(&self, commands: &[PluginCommand]) -> Result<(), SdkError> {
        self.call_rpc_sync(self.register_commands_body(commands), decode_unit)
    }

    pub async fn register_commands_async(
        &self,
        commands: &[PluginCommand],
    ) -> Result<(), SdkError> {
        self.call_rpc_async(self.register_commands_body(commands), decode_unit)
            .await
    }

    fn launch_pane_body(&self, request: PaneLaunchRequest) -> Body {
        let target = match request.target {
            PaneLaunchTarget::NewTab => WireLaunchTarget::NewTab as i32,
            PaneLaunchTarget::SplitHorizontal => WireLaunchTarget::SplitHorizontal as i32,
            PaneLaunchTarget::SplitVertical => WireLaunchTarget::SplitVertical as i32,
            PaneLaunchTarget::SplitHorizontalBefore => {
                WireLaunchTarget::SplitHorizontalBefore as i32
            }
            PaneLaunchTarget::SplitVerticalBefore => WireLaunchTarget::SplitVerticalBefore as i32,
        };
        Body::LaunchPluginPane(LaunchPluginPane {
            plugin_id: self.plugin_id.clone(),
            label: request.label,
            argv: request.argv,
            target,
            host_id: request.host_id.map(|id| id.to_string()),
            workspace_id: request.workspace_id.map(|id| id.to_string()),
        })
    }

    pub fn launch_pane(&self, request: PaneLaunchRequest) -> Result<(), SdkError> {
        self.call_rpc_sync(self.launch_pane_body(request), decode_unit)
    }

    pub async fn launch_pane_async(&self, request: PaneLaunchRequest) -> Result<(), SdkError> {
        self.call_rpc_async(self.launch_pane_body(request), decode_unit)
            .await
    }

    pub fn list_hosts(&self) -> Result<Vec<HostInfo>, SdkError> {
        self.call_rpc_sync(Body::ListHubHosts(ListHubHosts {}), decode_hub_hosts)
    }

    pub async fn list_hosts_async(&self) -> Result<Vec<HostInfo>, SdkError> {
        self.call_rpc_async(Body::ListHubHosts(ListHubHosts {}), decode_hub_hosts)
            .await
    }

    pub fn list_terminals(&self, host_id: Option<Uuid>) -> Result<Vec<TerminalInfo>, SdkError> {
        self.call_rpc_sync(
            Body::ListHubTerminals(ListHubTerminals {
                host_id: host_id.map(|id| id.to_string()),
            }),
            decode_hub_terminals,
        )
    }

    pub async fn list_terminals_async(
        &self,
        host_id: Option<Uuid>,
    ) -> Result<Vec<TerminalInfo>, SdkError> {
        self.call_rpc_async(
            Body::ListHubTerminals(ListHubTerminals {
                host_id: host_id.map(|id| id.to_string()),
            }),
            decode_hub_terminals,
        )
        .await
    }

    fn subscribe_hub_events_body(topics: &[HubTopic], replay_initial: bool) -> Body {
        Body::SubscribeHubEvents(SubscribeHubEvents {
            topics: topics
                .iter()
                .copied()
                .map(|t| corvid_protocol::wire::HubTopic::from(t) as i32)
                .collect(),
            replay_initial,
        })
    }

    pub fn subscribe_hub_events(
        &self,
        topics: &[HubTopic],
        replay_initial: bool,
    ) -> Result<Vec<HubEvent>, SdkError> {
        self.call_rpc_sync(
            Self::subscribe_hub_events_body(topics, replay_initial),
            decode_hub_events,
        )
    }

    pub async fn subscribe_hub_events_async(
        &self,
        topics: &[HubTopic],
        replay_initial: bool,
    ) -> Result<Vec<HubEvent>, SdkError> {
        self.call_rpc_async(
            Self::subscribe_hub_events_body(topics, replay_initial),
            decode_hub_events,
        )
        .await
    }
}

pub(crate) fn unexpected_reply(expected: &str, got: Body) -> SdkError {
    SdkError::Protocol {
        code: "UnexpectedReply".into(),
        message: format!("expected {expected}, got {got:?}"),
    }
}

pub(crate) fn decode_unit(body: Body) -> Result<(), SdkError> {
    match body {
        Body::Pong(_) => Ok(()),
        Body::HubActionResult(res) if res.ok => Ok(()),
        Body::HubActionResult(res) => Err(SdkError::Protocol {
            code: res.error_code.unwrap_or_else(|| "HubActionFailed".into()),
            message: res
                .error_message
                .unwrap_or_else(|| "hub action failed".into()),
        }),
        other => Err(unexpected_reply("Pong or HubActionResult", other)),
    }
}

fn decode_services(body: Body) -> Result<Vec<String>, SdkError> {
    match body {
        Body::ServiceRegistered(reg) => Ok(reg.registered_service_ids),
        other => Err(unexpected_reply("ServiceRegistered", other)),
    }
}

fn decode_service_bytes(body: Body) -> Result<Vec<u8>, SdkError> {
    match body {
        Body::ServiceResponse(resp) if resp.ok => Ok(resp.payload_json),
        Body::ServiceResponse(resp) => Err(SdkError::Protocol {
            code: resp.error_code.unwrap_or_else(|| "ServiceError".into()),
            message: resp
                .error_message
                .unwrap_or_else(|| "service call failed".into()),
        }),
        other => Err(unexpected_reply("ServiceResponse", other)),
    }
}

fn decode_storage_get(body: Body) -> Result<Option<Vec<u8>>, SdkError> {
    match body {
        Body::PluginStorageResult(r) => Ok(r.found.then(|| r.value.unwrap_or_default())),
        other => Err(unexpected_reply("PluginStorageResult", other)),
    }
}

fn decode_storage_set(body: Body) -> Result<(), SdkError> {
    match body {
        Body::PluginStorageResult(_) => Ok(()),
        other => Err(unexpected_reply("PluginStorageResult", other)),
    }
}

fn decode_storage_delete(body: Body) -> Result<bool, SdkError> {
    match body {
        Body::PluginStorageResult(r) => Ok(r.found),
        other => Err(unexpected_reply("PluginStorageResult", other)),
    }
}

fn decode_http(body: Body) -> Result<HttpResponse, SdkError> {
    match body {
        Body::PluginHttpResponse(resp) => Ok(HttpResponse {
            status: resp.status,
            headers: resp
                .headers
                .into_iter()
                .map(|h| HttpHeader {
                    name: h.name,
                    value: h.value,
                })
                .collect(),
            body: resp.body,
        }),
        other => Err(unexpected_reply("PluginHttpResponse", other)),
    }
}

fn decode_workspace_read_file(body: Body) -> Result<WorkspaceReadFileResponse, SdkError> {
    match body {
        Body::WorkspaceReadFileResponse(r) => Ok(WorkspaceReadFileResponse {
            content: r.content,
            truncated: r.truncated,
            total_bytes: r.total_bytes,
            is_binary: r.is_binary,
        }),
        other => Err(unexpected_reply("WorkspaceReadFileResponse", other)),
    }
}

fn decode_workspace_list_dir(body: Body) -> Result<WorkspaceListDirResponse, SdkError> {
    match body {
        Body::WorkspaceListDirResponse(r) => Ok(WorkspaceListDirResponse {
            entries: r
                .entries
                .into_iter()
                .map(|e| WorkspaceDirEntry {
                    name: e.name,
                    is_dir: e.is_dir,
                    size_bytes: e.size_bytes,
                })
                .collect(),
            truncated: r.truncated,
        }),
        other => Err(unexpected_reply("WorkspaceListDirResponse", other)),
    }
}

fn decode_workspace_git_query(body: Body) -> Result<WorkspaceGitQueryResponse, SdkError> {
    match body {
        Body::WorkspaceGitQueryResponse(r) => Ok(WorkspaceGitQueryResponse {
            stdout: r.stdout,
            truncated: r.truncated,
            exit_code: r.exit_code,
        }),
        other => Err(unexpected_reply("WorkspaceGitQueryResponse", other)),
    }
}

fn decode_workspace_scm_query(body: Body) -> Result<WorkspaceScmQueryResponse, SdkError> {
    match body {
        Body::WorkspaceScmQueryResponse(r) => Ok(WorkspaceScmQueryResponse {
            stdout: r.stdout,
            truncated: r.truncated,
            exit_code: r.exit_code,
        }),
        other => Err(unexpected_reply("WorkspaceScmQueryResponse", other)),
    }
}

pub(crate) fn decode_hub_hosts(body: Body) -> Result<Vec<HostInfo>, SdkError> {
    match body {
        Body::HubHostList(list) => list
            .hosts
            .iter()
            .map(corvid_hub::wire::host_from_wire)
            .collect::<anyhow::Result<Vec<_>>>()
            .map(|v| v.into_iter().map(Into::into).collect())
            .map_err(SdkError::from_anyhow),
        other => Err(unexpected_reply("HubHostList", other)),
    }
}

pub(crate) fn decode_hub_terminals(body: Body) -> Result<Vec<TerminalInfo>, SdkError> {
    match body {
        Body::HubTerminalList(list) => list
            .terminals
            .iter()
            .map(corvid_hub::wire::terminal_from_wire)
            .collect::<anyhow::Result<Vec<_>>>()
            .map(|v| v.into_iter().map(Into::into).collect())
            .map_err(SdkError::from_anyhow),
        other => Err(unexpected_reply("HubTerminalList", other)),
    }
}

fn decode_hub_events(body: Body) -> Result<Vec<HubEvent>, SdkError> {
    match body {
        Body::HubEventBatch(batch) => batch
            .events
            .iter()
            .map(corvid_hub::wire::event_from_wire)
            .collect::<anyhow::Result<Vec<_>>>()
            .map(|v| v.into_iter().map(Into::into).collect())
            .map_err(SdkError::from_anyhow),
        other => Err(unexpected_reply("HubEventBatch", other)),
    }
}

#[expect(clippy::too_many_arguments)]
async fn run_host_session(
    runtime_dir: &Path,
    plugin_id: &str,
    plugin_version: &str,
    requested_permissions: Vec<String>,
    auth_token: Option<String>,
    cmd_rx: async_channel::Receiver<Outbound>,
    event_tx: async_channel::Sender<HostEvent>,
    event_rx: async_channel::Receiver<HostEvent>,
    ready_tx: &async_channel::Sender<Result<ReadyInfo, SdkError>>,
) -> Result<(), SdkError> {
    let stream = corvid_protocol::local::connect_runtime(
        runtime_dir,
        corvid_protocol::local::LocalRole::Extension,
    )
    .await
    .map_err(|e| SdkError::Connection(e.to_string()))?;
    let host_pid = corvid_protocol::local::client_peer_pid(&stream).ok();
    let (read, write) = stream.split();
    let mut writer = CompioFrameWriter::start(write, FrameRole::StructuredOnly)
        .await
        .map_err(|e| SdkError::Connection(e.to_string()))?;
    let mut reader = CompioFrameReader::start(read, FrameRole::StructuredOnly)
        .await
        .map_err(|e| SdkError::Connection(e.to_string()))?;

    let greeting = hello(
        "sdk-ext-hello".into(),
        Some(plugin_id.to_owned()),
        vec![
            EXTENSION_HOST_CAPABILITY.into(),
            DESKTOP_FOCUS_TARGET_CAPABILITY.into(),
        ],
    );
    timeout(COMMAND_TIMEOUT, writer.envelope(&greeting))
        .await
        .map_err(|_| SdkError::Timeout)?
        .map_err(|e| SdkError::Connection(e.to_string()))?;
    let reply = timeout(COMMAND_TIMEOUT, reader.next_envelope())
        .await
        .map_err(|_| SdkError::Timeout)?
        .map_err(|e| SdkError::Connection(e.to_string()))?
        .ok_or(SdkError::Closed)?;
    let session = check_hello_result(&greeting, &reply, PeerRole::Extension)
        .map_err(|e| SdkError::from_anyhow(e.into()))?;

    let reg_env = session.envelope(
        Some("sdk-reg-1".into()),
        Body::RegisterPlugin(RegisterPlugin {
            plugin_id: plugin_id.to_owned(),
            plugin_version: plugin_version.to_owned(),
            requested_permissions,
            auth_token,
        }),
    );
    timeout(COMMAND_TIMEOUT, writer.envelope(&reg_env))
        .await
        .map_err(|_| SdkError::Timeout)?
        .map_err(|e| SdkError::Connection(e.to_string()))?;
    let reg_reply = timeout(COMMAND_TIMEOUT, reader.next_envelope())
        .await
        .map_err(|_| SdkError::Timeout)?
        .map_err(|e| SdkError::Connection(e.to_string()))?
        .ok_or(SdkError::Closed)?;
    session
        .validate_scope(&reg_reply)
        .map_err(|e| SdkError::from_anyhow(e.into()))?;

    let granted: Vec<PluginPermission> = match reg_reply.body {
        Some(Body::PluginRegistered(reg)) => reg
            .granted_permissions
            .iter()
            .filter_map(|p| PluginPermission::parse(p))
            .collect(),
        Some(Body::Error(err)) => {
            return Err(SdkError::from_anyhow(ProtocolFault::from_wire(&err).into()));
        }
        other => {
            return Err(SdkError::Protocol {
                code: "UnexpectedReply".into(),
                message: format!("expected PluginRegistered, got {other:?}"),
            });
        }
    };
    let supports_service_bus = session
        .capabilities
        .iter()
        .any(|c| c == EXTENSION_SERVICE_BUS_CAPABILITY);
    let supports_plugin_panes = session
        .capabilities
        .iter()
        .any(|c| c == EXTENSION_PLUGIN_PANES_CAPABILITY);
    let _ = ready_tx
        .send(Ok((
            granted,
            supports_service_bus,
            supports_plugin_panes,
            host_pid,
        )))
        .await;

    // Dedicated reader task so CompioFrameReader is never cancelled mid-frame by select!.
    let (in_tx, in_rx) = async_channel::bounded::<Option<corvid_protocol::wire::Envelope>>(16);
    let reader_task = corvid_async::task::spawn(async move {
        while let Ok(Some(env)) = reader.next_envelope().await {
            if in_tx.send(Some(env)).await.is_err() {
                return;
            }
        }
        let _ = in_tx.send(None).await;
    });

    let mut pending: HashMap<String, (Instant, ReplyTx<Body>)> = HashMap::new();
    let mut next_req: u64 = 1;

    loop {
        let now = Instant::now();
        let expired_ids: Vec<String> = pending
            .iter()
            .filter(|(_, (deadline, _))| now >= *deadline)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired_ids {
            if let Some((_, reply)) = pending.remove(&id) {
                let _ = reply.try_send(Err(SdkError::Timeout));
            }
        }
        let next_deadline = pending.values().map(|(deadline, _)| *deadline).min();
        let timeout_sleep = async {
            if let Some(deadline) = next_deadline {
                corvid_async::time::sleep_until(deadline).await;
            } else {
                std::future::pending::<()>().await;
            }
        };

        corvid_async::select! {
            _ = timeout_sleep => {}
            incoming = in_rx.recv() => {
                let Ok(Some(env)) = incoming else {
                    break;
                };
                if session.validate_scope(&env).is_err() {
                    break;
                }
                if let Some(req_id) = env.request_id.as_deref()
                    && let Some((_, reply_tx)) = pending.remove(req_id)
                {
                    let res = match env.body {
                        Some(Body::Error(err)) => {
                            Err(SdkError::from_anyhow(ProtocolFault::from_wire(&err).into()))
                        }
                        Some(body) => Ok(body),
                        None => Ok(Body::Pong(corvid_protocol::wire::Pong {})),
                    };
                    let _ = reply_tx.try_send(res);
                    continue;
                }

                match env.body {
                    Some(Body::InvokePluginAction(act)) => {
                        stage_event(
                            &event_tx,
                            &event_rx,
                            HostEvent::ActionInvoked {
                                action_id: act.action_id,
                            },
                        );
                    }
                    Some(Body::RetirePlugin(_)) => {
                        let ack = session.envelope(
                            env.request_id.clone(),
                            Body::PluginRetired(PluginRetired {}),
                        );
                        let _ = writer.envelope(&ack).await;
                        stage_event(&event_tx, &event_rx, HostEvent::Retire);
                        break;
                    }
                    Some(Body::ServiceCallRequest(req)) => {
                        stage_event(
                            &event_tx,
                            &event_rx,
                            HostEvent::ServiceCall(ServiceCall {
                                call_id: req.call_id,
                                caller_plugin_id: req.caller_plugin_id,
                                service_id: req.service_id,
                                method: req.method,
                                payload_json: req.payload_json,
                            }),
                        );
                    }
                    Some(Body::ServiceEventBatch(batch)) => {
                        for ev in batch.events {
                            let host_id = ev
                                .host_id
                                .as_deref()
                                .and_then(|raw| Uuid::parse_str(raw).ok());
                            stage_event(
                                &event_tx,
                                &event_rx,
                                HostEvent::ServiceEvent(ServiceEvent {
                                    service_id: ev.service_id,
                                    topic: ev.topic,
                                    payload_json: ev.payload_json,
                                    sequence: ev.sequence,
                                    host_id,
                                }),
                            );
                        }
                    }
                    Some(Body::ServiceProviderChanged(changed)) => {
                        let host_id = changed
                            .host_id
                            .as_deref()
                            .and_then(|raw| Uuid::parse_str(raw).ok());
                        stage_event(
                            &event_tx,
                            &event_rx,
                            HostEvent::ServiceProviderChanged {
                                service_id: changed.service_id,
                                available: changed.available,
                                provider_plugin_id: changed.provider_plugin_id,
                                host_id,
                            },
                        );
                    }
                    Some(Body::HubEventBatch(batch)) => {
                        let events: Vec<HubEvent> = batch
                            .events
                            .iter()
                            .filter_map(|item| corvid_hub::wire::event_from_wire(item).ok())
                            .map(Into::into)
                            .collect();
                        if !events.is_empty() {
                            stage_event(&event_tx, &event_rx, HostEvent::HubEvents(events));
                        }
                    }
                    Some(other) => {
                        if let Some(pane_ev) = crate::pane::decode_pane_host_event(other) {
                            stage_event(&event_tx, &event_rx, HostEvent::Pane(pane_ev));
                        }
                    }
                    None => {}
                }
            }
            outbound = cmd_rx.recv() => {
                let Ok(cmd) = outbound else {
                    break;
                };
                match cmd {
                    Outbound::OneWay { body, reply } => {
                        let env = session.envelope(None, body);
                        match writer.envelope(&env).await {
                            Ok(()) => {
                                let _ = reply.try_send(Ok(()));
                            }
                            Err(err) => {
                                let _ = reply.try_send(Err(SdkError::Connection(err.to_string())));
                                break;
                            }
                        }
                    }
                    Outbound::Rpc { body, reply } => {
                        let req_id = format!("sdk-req-{next_req}");
                        next_req += 1;
                        pending.insert(req_id.clone(), (Instant::now() + SDK_RPC_TIMEOUT, reply));
                        let env = session.envelope(Some(req_id.clone()), body);
                        if let Err(err) = writer.envelope(&env).await {
                            if let Some((_, reply)) = pending.remove(&req_id) {
                                let _ = reply.try_send(Err(SdkError::Connection(err.to_string())));
                            }
                            break;
                        }
                    }
                }
            }
        }
    }

    for (_, (_, reply)) in pending.drain() {
        let _ = reply.try_send(Err(SdkError::Closed));
    }
    drop(in_rx);
    reader_task.abort();
    let _ = reader_task.await;
    #[cfg(windows)]
    {
        // On Windows IOCP, aborting `reader_task` issues `CancelIoEx` for the
        // pending ReadFile; `NamedPipeClient::close().await` waits for the
        // IOCP driver to reap that cancelled op and closes the pipe handle so
        // the server observes EOF promptly before this worker Runtime drops.
        let _ = timeout(COMMAND_TIMEOUT, writer.into_inner().close()).await;
    }
    #[cfg(not(windows))]
    {
        drop(writer);
    }
    Ok(())
}

fn stage_event(
    tx: &async_channel::Sender<HostEvent>,
    rx: &async_channel::Receiver<HostEvent>,
    event: HostEvent,
) {
    if let Err(async_channel::TrySendError::Full(ev)) = tx.try_send(event)
        && matches!(ev, HostEvent::Retire)
    {
        let _ = rx.try_recv();
        let _ = tx.try_send(ev);
    }
}
