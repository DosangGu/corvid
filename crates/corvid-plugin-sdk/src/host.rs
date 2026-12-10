use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use compio::io::util::Splittable;
use compio::time::timeout;
use corvid_extension_host::{ENV_PLUGIN_AUTH_TOKEN, PluginPermission, connect_extension};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    AgentRestoreMode, CallService, FocusDesktopTarget, HubAcknowledgeAttention, HubFocusAgent,
    ListHubAgents, ListHubAttention, ListHubHosts, PluginHttpHeader, PluginHttpRequest,
    PluginLauncherItem, PluginRetired, PluginStorageDelete, PluginStorageGet, PluginStorageSet,
    PluginSurfaceOpened, PresentPluginLauncher, PublishServiceEvent, RegisterPlugin,
    RegisterService, RemoveToolbarItem, RequestSessionRestore,
    ScmPrQueryRequest as WireScmPrQueryRequest, ServiceResponse, SubscribeHubEvents,
    SubscribeService, UpsertToolbarItem, WorkspaceGitQueryRequest as WireWorkspaceGitQueryRequest,
    WorkspaceListDirRequest as WireWorkspaceListDirRequest,
    WorkspaceReadFileRequest as WireWorkspaceReadFileRequest,
};
use corvid_protocol::{
    COMMAND_TIMEOUT, CompioFrameReader, CompioFrameWriter, DESKTOP_FOCUS_TARGET_CAPABILITY,
    EXTENSION_HOST_CAPABILITY, EXTENSION_SERVICE_BUS_CAPABILITY, FrameRole, PeerRole,
    ProtocolFault, check_hello_result, hello,
};
use uuid::Uuid;

use crate::env::PluginEnv;
use crate::error::SdkError;
use crate::types::{
    AgentInfo, AgentKey, AttentionInfo, AttentionKey, FocusTarget, HostEvent, HostInfo, HttpHeader,
    HttpRequest, HttpResponse, HubEvent, HubTopic, LauncherPresentation, RestoreSessionMode,
    RestoreSessionRequest, ScmPrQueryRequest, ScmPrQueryResponse, ServiceCall, ServiceEvent,
    ToolbarItem, WorkspaceDirEntry, WorkspaceGitQueryRequest, WorkspaceGitQueryResponse,
    WorkspaceListDirResponse, WorkspaceReadFileRequest, WorkspaceReadFileResponse,
};

const SDK_RPC_TIMEOUT: Duration = Duration::from_secs(20);

type ReplyTx<T> = async_channel::Sender<Result<T, SdkError>>;

enum PendingReply {
    Unit(ReplyTx<()>),
    Services(ReplyTx<Vec<String>>),
    ServiceBytes(ReplyTx<Vec<u8>>),
    StorageGet(ReplyTx<Option<Vec<u8>>>),
    StorageSet(ReplyTx<()>),
    StorageDelete(ReplyTx<bool>),
    Http(ReplyTx<HttpResponse>),
    WorkspaceReadFile(ReplyTx<WorkspaceReadFileResponse>),
    WorkspaceListDir(ReplyTx<WorkspaceListDirResponse>),
    WorkspaceGitQuery(ReplyTx<WorkspaceGitQueryResponse>),
    ScmPrQuery(ReplyTx<ScmPrQueryResponse>),
    HubHosts(ReplyTx<Vec<HostInfo>>),
    HubAgents(ReplyTx<Vec<AgentInfo>>),
    HubAttention(ReplyTx<Vec<AttentionInfo>>),
    HubEvents(ReplyTx<Vec<HubEvent>>),
}

impl PendingReply {
    fn fail_with(self, err: SdkError) {
        match self {
            Self::Unit(tx) => {
                let _ = tx.try_send(Err(err));
            }
            Self::Services(tx) => {
                let _ = tx.try_send(Err(err));
            }
            Self::ServiceBytes(tx) => {
                let _ = tx.try_send(Err(err));
            }
            Self::StorageGet(tx) => {
                let _ = tx.try_send(Err(err));
            }
            Self::StorageSet(tx) => {
                let _ = tx.try_send(Err(err));
            }
            Self::StorageDelete(tx) => {
                let _ = tx.try_send(Err(err));
            }
            Self::Http(tx) => {
                let _ = tx.try_send(Err(err));
            }
            Self::WorkspaceReadFile(tx) => {
                let _ = tx.try_send(Err(err));
            }
            Self::WorkspaceListDir(tx) => {
                let _ = tx.try_send(Err(err));
            }
            Self::WorkspaceGitQuery(tx) => {
                let _ = tx.try_send(Err(err));
            }
            Self::ScmPrQuery(tx) => {
                let _ = tx.try_send(Err(err));
            }
            Self::HubHosts(tx) => {
                let _ = tx.try_send(Err(err));
            }
            Self::HubAgents(tx) => {
                let _ = tx.try_send(Err(err));
            }
            Self::HubAttention(tx) => {
                let _ = tx.try_send(Err(err));
            }
            Self::HubEvents(tx) => {
                let _ = tx.try_send(Err(err));
            }
        }
    }
}

enum HostCommand {
    UpsertToolbarItem {
        item: ToolbarItem,
        reply: ReplyTx<()>,
    },
    RemoveToolbarItem {
        item_id: String,
        reply: ReplyTx<()>,
    },
    FocusTarget {
        target: FocusTarget,
        reply: ReplyTx<()>,
    },
    RegisterServices {
        service_ids: Vec<String>,
        reply: ReplyTx<Vec<String>>,
    },
    CallService {
        service_id: String,
        method: String,
        payload_json: Vec<u8>,
        reply: ReplyTx<Vec<u8>>,
    },
    RespondServiceCall {
        call_id: String,
        ok: bool,
        payload_json: Vec<u8>,
        error_code: Option<String>,
        error_message: Option<String>,
        reply: ReplyTx<()>,
    },
    SubscribeService {
        service_id: String,
        topics: Vec<String>,
        reply: ReplyTx<()>,
    },
    PublishServiceEvent {
        service_id: String,
        topic: String,
        payload_json: Vec<u8>,
        reply: ReplyTx<()>,
    },
    PresentLauncher {
        presentation: LauncherPresentation,
        reply: ReplyTx<()>,
    },
    RequestSessionRestore {
        request: RestoreSessionRequest,
        reply: ReplyTx<()>,
    },
    StorageGet {
        key: String,
        reply: ReplyTx<Option<Vec<u8>>>,
    },
    StorageSet {
        key: String,
        value: Vec<u8>,
        reply: ReplyTx<()>,
    },
    StorageDelete {
        key: String,
        reply: ReplyTx<bool>,
    },
    HttpRequest {
        request: HttpRequest,
        reply: ReplyTx<HttpResponse>,
    },
    WorkspaceReadFile {
        request: WorkspaceReadFileRequest,
        reply: ReplyTx<WorkspaceReadFileResponse>,
    },
    WorkspaceListDir {
        workspace_id: Uuid,
        relative_path: String,
        reply: ReplyTx<WorkspaceListDirResponse>,
    },
    WorkspaceGitQuery {
        request: WorkspaceGitQueryRequest,
        reply: ReplyTx<WorkspaceGitQueryResponse>,
    },
    ScmPrQuery {
        request: ScmPrQueryRequest,
        reply: ReplyTx<ScmPrQueryResponse>,
    },
    ListHubHosts {
        reply: ReplyTx<Vec<HostInfo>>,
    },
    ListHubAgents {
        host_id: Option<Uuid>,
        reply: ReplyTx<Vec<AgentInfo>>,
    },
    ListHubAttention {
        host_id: Option<Uuid>,
        reply: ReplyTx<Vec<AttentionInfo>>,
    },
    SubscribeHubEvents {
        topics: Vec<HubTopic>,
        replay_initial: bool,
        reply: ReplyTx<Vec<HubEvent>>,
    },
    HubFocusAgent {
        key: AgentKey,
        reply: ReplyTx<()>,
    },
    HubAcknowledgeAttention {
        key: AttentionKey,
        reply: ReplyTx<()>,
    },
}

#[derive(Clone)]
pub struct HostClient {
    granted: Vec<PluginPermission>,
    supports_service_bus: bool,
    tx: async_channel::Sender<HostCommand>,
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
        let plugin_id = plugin_id.to_owned();
        let plugin_version = plugin_version.to_owned();
        let requested: Vec<String> = requested_permissions
            .iter()
            .map(|p| p.as_str().to_owned())
            .collect();

        let (cmd_tx, cmd_rx) = async_channel::bounded::<HostCommand>(32);
        let (stage_tx, stage_rx) = async_channel::unbounded::<HostEvent>();
        let (event_tx, event_rx) = async_channel::bounded::<HostEvent>(64);
        let (ready_tx, ready_rx) =
            async_channel::bounded::<Result<(Vec<PluginPermission>, bool), SdkError>>(1);

        corvid_async::task::worker("corvid-sdk-host", move |runtime| {
            runtime.block_on(async move {
                let forward_task = corvid_async::task::spawn(async move {
                    while let Ok(ev) = stage_rx.recv().await {
                        if event_tx.send(ev).await.is_err() {
                            break;
                        }
                    }
                });
                if let Err(err) = run_host_session(
                    &runtime_dir,
                    &plugin_id,
                    &plugin_version,
                    requested,
                    auth_token,
                    cmd_rx,
                    stage_tx,
                    &ready_tx,
                )
                .await
                {
                    let _ = ready_tx.try_send(Err(err));
                }
                forward_task.abort();
                let _ = forward_task.await;
            });
        })
        .map_err(|e| SdkError::Connection(e.to_string()))?;

        let (granted, supports_service_bus) =
            ready_rx.recv_blocking().map_err(|_| SdkError::Closed)??;
        Ok((
            Self {
                granted,
                supports_service_bus,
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

    fn call_sync<T>(&self, make: impl FnOnce(ReplyTx<T>) -> HostCommand) -> Result<T, SdkError> {
        let (reply_tx, reply_rx) = async_channel::bounded(1);
        self.tx
            .send_blocking(make(reply_tx))
            .map_err(|_| SdkError::Closed)?;
        reply_rx.recv_blocking().map_err(|_| SdkError::Closed)?
    }

    async fn call_async<T>(
        &self,
        make: impl FnOnce(ReplyTx<T>) -> HostCommand,
    ) -> Result<T, SdkError> {
        let (reply_tx, reply_rx) = async_channel::bounded(1);
        self.tx
            .send(make(reply_tx))
            .await
            .map_err(|_| SdkError::Closed)?;
        reply_rx.recv().await.map_err(|_| SdkError::Closed)?
    }

    pub fn upsert_toolbar_item(&self, item: ToolbarItem) -> Result<(), SdkError> {
        self.call_sync(|reply| HostCommand::UpsertToolbarItem { item, reply })
    }

    pub async fn upsert_toolbar_item_async(&self, item: ToolbarItem) -> Result<(), SdkError> {
        self.call_async(|reply| HostCommand::UpsertToolbarItem { item, reply })
            .await
    }

    pub fn remove_toolbar_item(&self, item_id: &str) -> Result<(), SdkError> {
        let item_id = item_id.to_owned();
        self.call_sync(|reply| HostCommand::RemoveToolbarItem { item_id, reply })
    }

    pub async fn remove_toolbar_item_async(&self, item_id: &str) -> Result<(), SdkError> {
        let item_id = item_id.to_owned();
        self.call_async(|reply| HostCommand::RemoveToolbarItem { item_id, reply })
            .await
    }

    pub fn focus_target(&self, target: FocusTarget) -> Result<(), SdkError> {
        self.call_sync(|reply| HostCommand::FocusTarget { target, reply })
    }

    pub async fn focus_target_async(&self, target: FocusTarget) -> Result<(), SdkError> {
        self.call_async(|reply| HostCommand::FocusTarget { target, reply })
            .await
    }

    pub fn register_services(&self, service_ids: &[&str]) -> Result<Vec<String>, SdkError> {
        let service_ids = service_ids.iter().map(|s| (*s).to_owned()).collect();
        self.call_sync(|reply| HostCommand::RegisterServices { service_ids, reply })
    }

    pub async fn register_services_async(
        &self,
        service_ids: &[&str],
    ) -> Result<Vec<String>, SdkError> {
        let service_ids = service_ids.iter().map(|s| (*s).to_owned()).collect();
        self.call_async(|reply| HostCommand::RegisterServices { service_ids, reply })
            .await
    }

    pub fn call_service(
        &self,
        service_id: &str,
        method: &str,
        payload_json: &[u8],
    ) -> Result<Vec<u8>, SdkError> {
        let service_id = service_id.to_owned();
        let method = method.to_owned();
        let payload_json = payload_json.to_vec();
        self.call_sync(|reply| HostCommand::CallService {
            service_id,
            method,
            payload_json,
            reply,
        })
    }

    pub async fn call_service_async(
        &self,
        service_id: &str,
        method: &str,
        payload_json: &[u8],
    ) -> Result<Vec<u8>, SdkError> {
        let service_id = service_id.to_owned();
        let method = method.to_owned();
        let payload_json = payload_json.to_vec();
        self.call_async(|reply| HostCommand::CallService {
            service_id,
            method,
            payload_json,
            reply,
        })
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

    pub fn respond_service_call(&self, call_id: &str, payload_json: &[u8]) -> Result<(), SdkError> {
        let call_id = call_id.to_owned();
        let payload_json = payload_json.to_vec();
        self.call_sync(|reply| HostCommand::RespondServiceCall {
            call_id,
            ok: true,
            payload_json,
            error_code: None,
            error_message: None,
            reply,
        })
    }

    pub async fn respond_service_call_async(
        &self,
        call_id: &str,
        payload_json: &[u8],
    ) -> Result<(), SdkError> {
        let call_id = call_id.to_owned();
        let payload_json = payload_json.to_vec();
        self.call_async(|reply| HostCommand::RespondServiceCall {
            call_id,
            ok: true,
            payload_json,
            error_code: None,
            error_message: None,
            reply,
        })
        .await
    }

    pub fn respond_service_error(
        &self,
        call_id: &str,
        error_code: &str,
        error_message: &str,
    ) -> Result<(), SdkError> {
        let call_id = call_id.to_owned();
        let error_code = Some(error_code.to_owned());
        let error_message = Some(error_message.to_owned());
        self.call_sync(|reply| HostCommand::RespondServiceCall {
            call_id,
            ok: false,
            payload_json: Vec::new(),
            error_code,
            error_message,
            reply,
        })
    }

    pub async fn respond_service_error_async(
        &self,
        call_id: &str,
        error_code: &str,
        error_message: &str,
    ) -> Result<(), SdkError> {
        let call_id = call_id.to_owned();
        let error_code = Some(error_code.to_owned());
        let error_message = Some(error_message.to_owned());
        self.call_async(|reply| HostCommand::RespondServiceCall {
            call_id,
            ok: false,
            payload_json: Vec::new(),
            error_code,
            error_message,
            reply,
        })
        .await
    }

    pub fn subscribe_service(&self, service_id: &str, topics: &[&str]) -> Result<(), SdkError> {
        let service_id = service_id.to_owned();
        let topics = topics.iter().map(|s| (*s).to_owned()).collect();
        self.call_sync(|reply| HostCommand::SubscribeService {
            service_id,
            topics,
            reply,
        })
    }

    pub async fn subscribe_service_async(
        &self,
        service_id: &str,
        topics: &[&str],
    ) -> Result<(), SdkError> {
        let service_id = service_id.to_owned();
        let topics = topics.iter().map(|s| (*s).to_owned()).collect();
        self.call_async(|reply| HostCommand::SubscribeService {
            service_id,
            topics,
            reply,
        })
        .await
    }

    pub fn publish_service_event(
        &self,
        service_id: &str,
        topic: &str,
        payload_json: &[u8],
    ) -> Result<(), SdkError> {
        let service_id = service_id.to_owned();
        let topic = topic.to_owned();
        let payload_json = payload_json.to_vec();
        self.call_sync(|reply| HostCommand::PublishServiceEvent {
            service_id,
            topic,
            payload_json,
            reply,
        })
    }

    pub async fn publish_service_event_async(
        &self,
        service_id: &str,
        topic: &str,
        payload_json: &[u8],
    ) -> Result<(), SdkError> {
        let service_id = service_id.to_owned();
        let topic = topic.to_owned();
        let payload_json = payload_json.to_vec();
        self.call_async(|reply| HostCommand::PublishServiceEvent {
            service_id,
            topic,
            payload_json,
            reply,
        })
        .await
    }

    pub fn request_session_restore(&self, request: RestoreSessionRequest) -> Result<(), SdkError> {
        self.call_sync(|reply| HostCommand::RequestSessionRestore { request, reply })
    }

    pub async fn request_session_restore_async(
        &self,
        request: RestoreSessionRequest,
    ) -> Result<(), SdkError> {
        self.call_async(|reply| HostCommand::RequestSessionRestore { request, reply })
            .await
    }

    pub fn storage_get(&self, key: &str) -> Result<Option<Vec<u8>>, SdkError> {
        let key = key.to_owned();
        self.call_sync(|reply| HostCommand::StorageGet { key, reply })
    }

    pub async fn storage_get_async(&self, key: &str) -> Result<Option<Vec<u8>>, SdkError> {
        let key = key.to_owned();
        self.call_async(|reply| HostCommand::StorageGet { key, reply })
            .await
    }

    pub fn storage_set(&self, key: &str, value: &[u8]) -> Result<(), SdkError> {
        let key = key.to_owned();
        let value = value.to_vec();
        self.call_sync(|reply| HostCommand::StorageSet { key, value, reply })
    }

    pub async fn storage_set_async(&self, key: &str, value: &[u8]) -> Result<(), SdkError> {
        let key = key.to_owned();
        let value = value.to_vec();
        self.call_async(|reply| HostCommand::StorageSet { key, value, reply })
            .await
    }

    pub fn storage_delete(&self, key: &str) -> Result<bool, SdkError> {
        let key = key.to_owned();
        self.call_sync(|reply| HostCommand::StorageDelete { key, reply })
    }

    pub async fn storage_delete_async(&self, key: &str) -> Result<bool, SdkError> {
        let key = key.to_owned();
        self.call_async(|reply| HostCommand::StorageDelete { key, reply })
            .await
    }

    pub fn http_request(&self, request: HttpRequest) -> Result<HttpResponse, SdkError> {
        self.call_sync(|reply| HostCommand::HttpRequest { request, reply })
    }

    pub async fn http_request_async(&self, request: HttpRequest) -> Result<HttpResponse, SdkError> {
        self.call_async(|reply| HostCommand::HttpRequest { request, reply })
            .await
    }

    pub fn workspace_read_file(
        &self,
        request: WorkspaceReadFileRequest,
    ) -> Result<WorkspaceReadFileResponse, SdkError> {
        self.call_sync(|reply| HostCommand::WorkspaceReadFile { request, reply })
    }

    pub async fn workspace_read_file_async(
        &self,
        request: WorkspaceReadFileRequest,
    ) -> Result<WorkspaceReadFileResponse, SdkError> {
        self.call_async(|reply| HostCommand::WorkspaceReadFile { request, reply })
            .await
    }

    pub fn workspace_list_dir(
        &self,
        workspace_id: Uuid,
        relative_path: &str,
    ) -> Result<WorkspaceListDirResponse, SdkError> {
        let relative_path = relative_path.to_owned();
        self.call_sync(|reply| HostCommand::WorkspaceListDir {
            workspace_id,
            relative_path,
            reply,
        })
    }

    pub async fn workspace_list_dir_async(
        &self,
        workspace_id: Uuid,
        relative_path: &str,
    ) -> Result<WorkspaceListDirResponse, SdkError> {
        let relative_path = relative_path.to_owned();
        self.call_async(|reply| HostCommand::WorkspaceListDir {
            workspace_id,
            relative_path,
            reply,
        })
        .await
    }

    pub fn workspace_git_query(
        &self,
        request: WorkspaceGitQueryRequest,
    ) -> Result<WorkspaceGitQueryResponse, SdkError> {
        self.call_sync(|reply| HostCommand::WorkspaceGitQuery { request, reply })
    }

    pub async fn workspace_git_query_async(
        &self,
        request: WorkspaceGitQueryRequest,
    ) -> Result<WorkspaceGitQueryResponse, SdkError> {
        self.call_async(|reply| HostCommand::WorkspaceGitQuery { request, reply })
            .await
    }

    pub fn scm_pr_query(&self, request: ScmPrQueryRequest) -> Result<ScmPrQueryResponse, SdkError> {
        self.call_sync(|reply| HostCommand::ScmPrQuery { request, reply })
    }

    pub async fn scm_pr_query_async(
        &self,
        request: ScmPrQueryRequest,
    ) -> Result<ScmPrQueryResponse, SdkError> {
        self.call_async(|reply| HostCommand::ScmPrQuery { request, reply })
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

    pub fn present_launcher(&self, presentation: LauncherPresentation) -> Result<(), SdkError> {
        self.call_sync(|reply| HostCommand::PresentLauncher {
            presentation,
            reply,
        })
    }

    pub async fn present_launcher_async(
        &self,
        presentation: LauncherPresentation,
    ) -> Result<(), SdkError> {
        self.call_async(|reply| HostCommand::PresentLauncher {
            presentation,
            reply,
        })
        .await
    }

    pub fn list_hosts(&self) -> Result<Vec<HostInfo>, SdkError> {
        self.call_sync(|reply| HostCommand::ListHubHosts { reply })
    }

    pub async fn list_hosts_async(&self) -> Result<Vec<HostInfo>, SdkError> {
        self.call_async(|reply| HostCommand::ListHubHosts { reply })
            .await
    }

    pub fn list_agents(&self, host_id: Option<Uuid>) -> Result<Vec<AgentInfo>, SdkError> {
        self.call_sync(|reply| HostCommand::ListHubAgents { host_id, reply })
    }

    pub async fn list_agents_async(
        &self,
        host_id: Option<Uuid>,
    ) -> Result<Vec<AgentInfo>, SdkError> {
        self.call_async(|reply| HostCommand::ListHubAgents { host_id, reply })
            .await
    }

    pub fn list_attention(&self, host_id: Option<Uuid>) -> Result<Vec<AttentionInfo>, SdkError> {
        self.call_sync(|reply| HostCommand::ListHubAttention { host_id, reply })
    }

    pub async fn list_attention_async(
        &self,
        host_id: Option<Uuid>,
    ) -> Result<Vec<AttentionInfo>, SdkError> {
        self.call_async(|reply| HostCommand::ListHubAttention { host_id, reply })
            .await
    }

    pub fn subscribe_hub_events(
        &self,
        topics: &[HubTopic],
        replay_initial: bool,
    ) -> Result<Vec<HubEvent>, SdkError> {
        let topics = topics.to_vec();
        self.call_sync(|reply| HostCommand::SubscribeHubEvents {
            topics,
            replay_initial,
            reply,
        })
    }

    pub async fn subscribe_hub_events_async(
        &self,
        topics: &[HubTopic],
        replay_initial: bool,
    ) -> Result<Vec<HubEvent>, SdkError> {
        let topics = topics.to_vec();
        self.call_async(|reply| HostCommand::SubscribeHubEvents {
            topics,
            replay_initial,
            reply,
        })
        .await
    }

    pub fn hub_focus_agent(&self, key: AgentKey) -> Result<(), SdkError> {
        self.call_sync(|reply| HostCommand::HubFocusAgent { key, reply })
    }

    pub async fn hub_focus_agent_async(&self, key: AgentKey) -> Result<(), SdkError> {
        self.call_async(|reply| HostCommand::HubFocusAgent { key, reply })
            .await
    }

    pub fn hub_acknowledge_attention(&self, key: AttentionKey) -> Result<(), SdkError> {
        self.call_sync(|reply| HostCommand::HubAcknowledgeAttention { key, reply })
    }

    pub async fn hub_acknowledge_attention_async(&self, key: AttentionKey) -> Result<(), SdkError> {
        self.call_async(|reply| HostCommand::HubAcknowledgeAttention { key, reply })
            .await
    }
}

#[expect(clippy::too_many_arguments)]
async fn run_host_session(
    runtime_dir: &Path,
    plugin_id: &str,
    plugin_version: &str,
    requested_permissions: Vec<String>,
    auth_token: Option<String>,
    cmd_rx: async_channel::Receiver<HostCommand>,
    event_tx: async_channel::Sender<HostEvent>,
    ready_tx: &async_channel::Sender<Result<(Vec<PluginPermission>, bool), SdkError>>,
) -> Result<(), SdkError> {
    let stream = connect_extension(runtime_dir)
        .await
        .map_err(|e| SdkError::Connection(e.to_string()))?;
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
    let _ = ready_tx.send(Ok((granted, supports_service_bus))).await;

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

    let mut pending: HashMap<String, (Instant, PendingReply)> = HashMap::new();
    let mut next_req: u64 = 1;

    loop {
        corvid_async::select! {
            _ = compio::time::sleep(Duration::from_secs(1)) => {
                let now = Instant::now();
                let expired_ids: Vec<String> = pending
                    .iter()
                    .filter(|(_, (deadline, _))| now >= *deadline)
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in expired_ids {
                    if let Some((_, reply)) = pending.remove(&id) {
                        reply.fail_with(SdkError::Timeout);
                    }
                }
            }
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
                    match reply_tx {
                        PendingReply::Unit(tx) => {
                            let res = match env.body {
                                Some(Body::Pong(_)) => Ok(()),
                                Some(Body::HubActionResult(res)) if res.ok => Ok(()),
                                Some(Body::HubActionResult(res)) => Err(SdkError::Protocol {
                                    code: res.error_code.unwrap_or_else(|| "HubActionFailed".into()),
                                    message: res.error_message.unwrap_or_else(|| "hub action failed".into()),
                                }),
                                Some(Body::Error(err)) => {
                                    Err(SdkError::from_anyhow(ProtocolFault::from_wire(&err).into()))
                                }
                                other => Err(SdkError::Protocol {
                                    code: "UnexpectedReply".into(),
                                    message: format!("unexpected ExtensionHost reply: {other:?}"),
                                }),
                            };
                            let _ = tx.try_send(res);
                        }
                        PendingReply::Services(tx) => {
                            let res = match env.body {
                                Some(Body::ServiceRegistered(reg)) => Ok(reg.registered_service_ids),
                                Some(Body::Error(err)) => {
                                    Err(SdkError::from_anyhow(ProtocolFault::from_wire(&err).into()))
                                }
                                other => Err(SdkError::Protocol {
                                    code: "UnexpectedReply".into(),
                                    message: format!("expected ServiceRegistered, got {other:?}"),
                                }),
                            };
                            let _ = tx.send(res).await;
                        }
                        PendingReply::ServiceBytes(tx) => {
                            let res = match env.body {
                                Some(Body::ServiceResponse(resp)) if resp.ok => Ok(resp.payload_json),
                                Some(Body::ServiceResponse(resp)) => Err(SdkError::Protocol {
                                    code: resp.error_code.unwrap_or_else(|| "ServiceError".into()),
                                    message: resp.error_message.unwrap_or_else(|| "service call failed".into()),
                                }),
                                Some(Body::Error(err)) => {
                                    Err(SdkError::from_anyhow(ProtocolFault::from_wire(&err).into()))
                                }
                                other => Err(SdkError::Protocol {
                                    code: "UnexpectedReply".into(),
                                    message: format!("expected ServiceResponse, got {other:?}"),
                                }),
                            };
                            let _ = tx.send(res).await;
                        }
                        PendingReply::StorageGet(tx) => {
                            let res = match env.body {
                                Some(Body::PluginStorageResult(r)) => Ok(r.found.then(|| r.value.unwrap_or_default())),
                                Some(Body::Error(err)) => {
                                    Err(SdkError::from_anyhow(ProtocolFault::from_wire(&err).into()))
                                }
                                other => Err(SdkError::Protocol {
                                    code: "UnexpectedReply".into(),
                                    message: format!("expected PluginStorageResult, got {other:?}"),
                                }),
                            };
                            let _ = tx.send(res).await;
                        }
                        PendingReply::StorageSet(tx) => {
                            let res = match env.body {
                                Some(Body::PluginStorageResult(_)) => Ok(()),
                                Some(Body::Error(err)) => {
                                    Err(SdkError::from_anyhow(ProtocolFault::from_wire(&err).into()))
                                }
                                other => Err(SdkError::Protocol {
                                    code: "UnexpectedReply".into(),
                                    message: format!("expected PluginStorageResult, got {other:?}"),
                                }),
                            };
                            let _ = tx.send(res).await;
                        }
                        PendingReply::StorageDelete(tx) => {
                            let res = match env.body {
                                Some(Body::PluginStorageResult(r)) => Ok(r.found),
                                Some(Body::Error(err)) => {
                                    Err(SdkError::from_anyhow(ProtocolFault::from_wire(&err).into()))
                                }
                                other => Err(SdkError::Protocol {
                                    code: "UnexpectedReply".into(),
                                    message: format!("expected PluginStorageResult, got {other:?}"),
                                }),
                            };
                            let _ = tx.send(res).await;
                        }
                        PendingReply::Http(tx) => {
                            let res = match env.body {
                                Some(Body::PluginHttpResponse(resp)) => Ok(HttpResponse {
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
                                Some(Body::Error(err)) => {
                                    Err(SdkError::from_anyhow(ProtocolFault::from_wire(&err).into()))
                                }
                                other => Err(SdkError::Protocol {
                                    code: "UnexpectedReply".into(),
                                    message: format!("expected PluginHttpResponse, got {other:?}"),
                                }),
                            };
                            let _ = tx.send(res).await;
                        }
                        PendingReply::WorkspaceReadFile(tx) => {
                            let res = match env.body {
                                Some(Body::WorkspaceReadFileResponse(r)) => {
                                    Ok(WorkspaceReadFileResponse {
                                        content: r.content,
                                        truncated: r.truncated,
                                        total_bytes: r.total_bytes,
                                        is_binary: r.is_binary,
                                    })
                                }
                                Some(Body::Error(err)) => {
                                    Err(SdkError::from_anyhow(ProtocolFault::from_wire(&err).into()))
                                }
                                other => Err(SdkError::Protocol {
                                    code: "UnexpectedReply".into(),
                                    message: format!(
                                        "expected WorkspaceReadFileResponse, got {other:?}"
                                    ),
                                }),
                            };
                            let _ = tx.send(res).await;
                        }
                        PendingReply::WorkspaceListDir(tx) => {
                            let res = match env.body {
                                Some(Body::WorkspaceListDirResponse(r)) => {
                                    Ok(WorkspaceListDirResponse {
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
                                    })
                                }
                                Some(Body::Error(err)) => {
                                    Err(SdkError::from_anyhow(ProtocolFault::from_wire(&err).into()))
                                }
                                other => Err(SdkError::Protocol {
                                    code: "UnexpectedReply".into(),
                                    message: format!(
                                        "expected WorkspaceListDirResponse, got {other:?}"
                                    ),
                                }),
                            };
                            let _ = tx.send(res).await;
                        }
                        PendingReply::WorkspaceGitQuery(tx) => {
                            let res = match env.body {
                                Some(Body::WorkspaceGitQueryResponse(r)) => {
                                    Ok(WorkspaceGitQueryResponse {
                                        stdout: r.stdout,
                                        truncated: r.truncated,
                                        exit_code: r.exit_code,
                                    })
                                }
                                Some(Body::Error(err)) => {
                                    Err(SdkError::from_anyhow(ProtocolFault::from_wire(&err).into()))
                                }
                                other => Err(SdkError::Protocol {
                                    code: "UnexpectedReply".into(),
                                    message: format!(
                                        "expected WorkspaceGitQueryResponse, got {other:?}"
                                    ),
                                }),
                            };
                            let _ = tx.send(res).await;
                        }
                        PendingReply::ScmPrQuery(tx) => {
                            let res = match env.body {
                                Some(Body::ScmPrQueryResponse(r)) => Ok(ScmPrQueryResponse {
                                    stdout: r.stdout,
                                    stderr: r.stderr,
                                    exit_code: r.exit_code,
                                    truncated: r.truncated,
                                }),
                                Some(Body::Error(err)) => {
                                    Err(SdkError::from_anyhow(ProtocolFault::from_wire(&err).into()))
                                }
                                other => Err(SdkError::Protocol {
                                    code: "UnexpectedReply".into(),
                                    message: format!(
                                        "expected ScmPrQueryResponse, got {other:?}"
                                    ),
                                }),
                            };
                            let _ = tx.try_send(res);
                        }
                        PendingReply::HubHosts(tx) => {
                            let res = match env.body {
                                Some(Body::HubHostList(list)) => list
                                    .hosts
                                    .iter()
                                    .map(corvid_hub::wire::host_from_wire)
                                    .collect::<anyhow::Result<Vec<_>>>()
                                    .map(|v| v.into_iter().map(Into::into).collect())
                                    .map_err(SdkError::from_anyhow),
                                Some(Body::Error(err)) => {
                                    Err(SdkError::from_anyhow(ProtocolFault::from_wire(&err).into()))
                                }
                                other => Err(SdkError::Protocol {
                                    code: "UnexpectedReply".into(),
                                    message: format!("expected HubHostList, got {other:?}"),
                                }),
                            };
                            let _ = tx.try_send(res);
                        }
                        PendingReply::HubAgents(tx) => {
                            let res = match env.body {
                                Some(Body::HubAgentList(list)) => list
                                    .agents
                                    .iter()
                                    .map(corvid_hub::wire::agent_from_wire)
                                    .collect::<anyhow::Result<Vec<_>>>()
                                    .map(|v| v.into_iter().map(Into::into).collect())
                                    .map_err(SdkError::from_anyhow),
                                Some(Body::Error(err)) => {
                                    Err(SdkError::from_anyhow(ProtocolFault::from_wire(&err).into()))
                                }
                                other => Err(SdkError::Protocol {
                                    code: "UnexpectedReply".into(),
                                    message: format!("expected HubAgentList, got {other:?}"),
                                }),
                            };
                            let _ = tx.try_send(res);
                        }
                        PendingReply::HubAttention(tx) => {
                            let res = match env.body {
                                Some(Body::HubAttentionList(list)) => list
                                    .attention
                                    .iter()
                                    .map(corvid_hub::wire::attention_from_wire)
                                    .collect::<anyhow::Result<Vec<_>>>()
                                    .map(|v| v.into_iter().map(Into::into).collect())
                                    .map_err(SdkError::from_anyhow),
                                Some(Body::Error(err)) => {
                                    Err(SdkError::from_anyhow(ProtocolFault::from_wire(&err).into()))
                                }
                                other => Err(SdkError::Protocol {
                                    code: "UnexpectedReply".into(),
                                    message: format!("expected HubAttentionList, got {other:?}"),
                                }),
                            };
                            let _ = tx.try_send(res);
                        }
                        PendingReply::HubEvents(tx) => {
                            let res = match env.body {
                                Some(Body::HubEventBatch(batch)) => batch
                                    .events
                                    .iter()
                                    .map(corvid_hub::wire::event_from_wire)
                                    .collect::<anyhow::Result<Vec<_>>>()
                                    .map(|v| v.into_iter().map(Into::into).collect())
                                    .map_err(SdkError::from_anyhow),
                                Some(Body::Error(err)) => {
                                    Err(SdkError::from_anyhow(ProtocolFault::from_wire(&err).into()))
                                }
                                other => Err(SdkError::Protocol {
                                    code: "UnexpectedReply".into(),
                                    message: format!("expected HubEventBatch, got {other:?}"),
                                }),
                            };
                            let _ = tx.try_send(res);
                        }
                    }
                    continue;
                }

                match env.body {
                    Some(Body::InvokePluginAction(act)) => {
                        let _ = event_tx.try_send(HostEvent::ActionInvoked {
                            action_id: act.action_id,
                        });
                    }
                    Some(Body::OpenPluginSurface(open)) => {
                        let ack = session.envelope(
                            env.request_id.clone(),
                            Body::PluginSurfaceOpened(PluginSurfaceOpened {}),
                        );
                        let _ = writer.envelope(&ack).await;
                        let _ = event_tx.try_send(HostEvent::OpenSurface {
                            host_id: open.host_id.and_then(|s| Uuid::parse_str(&s).ok()),
                            controller_id: open.controller_id.and_then(|s| Uuid::parse_str(&s).ok()),
                            register_desktop: open.register_desktop,
                        });
                    }
                    Some(Body::RetirePlugin(retire)) => {
                        let ack = session.envelope(
                            env.request_id.clone(),
                            Body::PluginRetired(PluginRetired {}),
                        );
                        let _ = writer.envelope(&ack).await;
                        let _ = event_tx.try_send(HostEvent::Retire {
                            controller_id: retire.controller_id.and_then(|s| Uuid::parse_str(&s).ok()),
                        });
                        break;
                    }
                    Some(Body::ServiceCallRequest(req)) => {
                        let _ = event_tx.try_send(HostEvent::ServiceCall(ServiceCall {
                            call_id: req.call_id,
                            caller_plugin_id: req.caller_plugin_id,
                            service_id: req.service_id,
                            method: req.method,
                            payload_json: req.payload_json,
                        }));
                    }
                    Some(Body::ServiceEventBatch(batch)) => {
                        for ev in batch.events {
                            let _ = event_tx.try_send(HostEvent::ServiceEvent(ServiceEvent {
                                service_id: ev.service_id,
                                topic: ev.topic,
                                payload_json: ev.payload_json,
                                sequence: ev.sequence,
                            }));
                        }
                    }
                    Some(Body::ServiceProviderChanged(changed)) => {
                        let _ = event_tx.try_send(HostEvent::ServiceProviderChanged {
                            service_id: changed.service_id,
                            available: changed.available,
                            provider_plugin_id: changed.provider_plugin_id,
                        });
                    }
                    Some(Body::HubEventBatch(batch)) => {
                        let events: Vec<HubEvent> = batch
                            .events
                            .iter()
                            .filter_map(|item| corvid_hub::wire::event_from_wire(item).ok())
                            .map(Into::into)
                            .collect();
                        if !events.is_empty() {
                            let _ = event_tx.try_send(HostEvent::HubEvents(events));
                        }
                    }
                    _ => {}
                }
            }
            outbound = cmd_rx.recv() => {
                let Ok(cmd) = outbound else {
                    break;
                };
                if let HostCommand::RespondServiceCall {
                    call_id,
                    ok,
                    payload_json,
                    error_code,
                    error_message,
                    reply,
                } = cmd
                {
                    let env = session.envelope(
                        None,
                        Body::ServiceResponse(ServiceResponse {
                            call_id,
                            ok,
                            payload_json,
                            error_code,
                            error_message,
                        }),
                    );
                    match writer.envelope(&env).await {
                        Ok(()) => {
                            let _ = reply.send(Ok(())).await;
                        }
                        Err(err) => {
                            let _ = reply.send(Err(SdkError::Connection(err.to_string()))).await;
                            break;
                        }
                    }
                    continue;
                }
                let req_id = format!("sdk-req-{next_req}");
                next_req += 1;
                let (body, reply) = match cmd {
                    HostCommand::UpsertToolbarItem { item, reply } => (
                        Body::UpsertToolbarItem(UpsertToolbarItem {
                            plugin_id: plugin_id.to_owned(),
                            item_id: item.item_id,
                            label: item.label,
                            badge_count: item.badge_count,
                            highlighted: item.highlighted,
                            action_id: item.action_id,
                        }),
                        PendingReply::Unit(reply),
                    ),
                    HostCommand::RemoveToolbarItem { item_id, reply } => (
                        Body::RemoveToolbarItem(RemoveToolbarItem {
                            plugin_id: plugin_id.to_owned(),
                            item_id,
                        }),
                        PendingReply::Unit(reply),
                    ),
                    HostCommand::FocusTarget { target, reply } => (
                        Body::FocusDesktopTarget(FocusDesktopTarget {
                            host_id: target.host_id.to_string(),
                            remote_epoch: target.remote_epoch.to_string(),
                            agent_run_id: target.agent_run_id.map(|id| id.to_string()),
                            pane_id: target.pane_id.map(|id| id.to_string()),
                        }),
                        PendingReply::Unit(reply),
                    ),
                    HostCommand::RegisterServices { service_ids, reply } => (
                        Body::RegisterService(RegisterService {
                            plugin_id: plugin_id.to_owned(),
                            service_ids,
                        }),
                        PendingReply::Services(reply),
                    ),
                    HostCommand::CallService {
                        service_id,
                        method,
                        payload_json,
                        reply,
                    } => (
                        Body::CallService(CallService {
                            service_id,
                            method,
                            payload_json,
                        }),
                        PendingReply::ServiceBytes(reply),
                    ),
                    HostCommand::SubscribeService {
                        service_id,
                        topics,
                        reply,
                    } => (
                        Body::SubscribeService(SubscribeService {
                            service_id,
                            topics,
                        }),
                        PendingReply::Unit(reply),
                    ),
                    HostCommand::PublishServiceEvent {
                        service_id,
                        topic,
                        payload_json,
                        reply,
                    } => (
                        Body::PublishServiceEvent(PublishServiceEvent {
                            service_id,
                            topic,
                            payload_json,
                        }),
                        PendingReply::Unit(reply),
                    ),
                    HostCommand::PresentLauncher {
                        presentation,
                        reply,
                    } => (
                        Body::PresentPluginLauncher(PresentPluginLauncher {
                            plugin_id: plugin_id.to_owned(),
                            title: presentation.title,
                            subtitle: presentation.subtitle,
                            leader_key: presentation.leader_key,
                            items: presentation
                                .items
                                .into_iter()
                                .map(|item| PluginLauncherItem {
                                    id: item.id,
                                    label: item.label,
                                    detail: item.detail,
                                    provider_id: item.provider_id,
                                })
                                .collect(),
                        }),
                        PendingReply::Unit(reply),
                    ),
                    HostCommand::RequestSessionRestore { request, reply } => (
                        Body::RequestSessionRestore(RequestSessionRestore {
                            plugin_id: plugin_id.to_owned(),
                            workspace_id: request.workspace_id,
                            pane_id: request.pane_id,
                            mode: match request.mode {
                                RestoreSessionMode::Inspect => AgentRestoreMode::Inspect as i32,
                                RestoreSessionMode::Resume => AgentRestoreMode::Resume as i32,
                                RestoreSessionMode::Retry => AgentRestoreMode::Retry as i32,
                            },
                        }),
                        PendingReply::Unit(reply),
                    ),
                    HostCommand::StorageGet { key, reply } => (
                        Body::PluginStorageGet(PluginStorageGet {
                            plugin_id: plugin_id.to_owned(),
                            key,
                        }),
                        PendingReply::StorageGet(reply),
                    ),
                    HostCommand::StorageSet { key, value, reply } => (
                        Body::PluginStorageSet(PluginStorageSet {
                            plugin_id: plugin_id.to_owned(),
                            key,
                            value,
                        }),
                        PendingReply::StorageSet(reply),
                    ),
                    HostCommand::StorageDelete { key, reply } => (
                        Body::PluginStorageDelete(PluginStorageDelete {
                            plugin_id: plugin_id.to_owned(),
                            key,
                        }),
                        PendingReply::StorageDelete(reply),
                    ),
                    HostCommand::HttpRequest { request, reply } => (
                        Body::PluginHttpRequest(PluginHttpRequest {
                            plugin_id: plugin_id.to_owned(),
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
                        }),
                        PendingReply::Http(reply),
                    ),
                    HostCommand::WorkspaceReadFile { request, reply } => (
                        Body::WorkspaceReadFileRequest(WireWorkspaceReadFileRequest {
                            workspace_id: request.workspace_id.to_string(),
                            relative_path: request.relative_path,
                            max_bytes: request.max_bytes,
                            offset: request.offset,
                        }),
                        PendingReply::WorkspaceReadFile(reply),
                    ),
                    HostCommand::WorkspaceListDir {
                        workspace_id,
                        relative_path,
                        reply,
                    } => (
                        Body::WorkspaceListDirRequest(WireWorkspaceListDirRequest {
                            workspace_id: workspace_id.to_string(),
                            relative_path,
                        }),
                        PendingReply::WorkspaceListDir(reply),
                    ),
                    HostCommand::WorkspaceGitQuery { request, reply } => (
                        Body::WorkspaceGitQueryRequest(WireWorkspaceGitQueryRequest {
                            workspace_id: request.workspace_id.to_string(),
                            op: request.op,
                            args: request.args,
                            max_bytes: request.max_bytes,
                        }),
                        PendingReply::WorkspaceGitQuery(reply),
                    ),
                    HostCommand::ScmPrQuery { request, reply } => (
                        Body::ScmPrQueryRequest(WireScmPrQueryRequest {
                            workspace_id: request.workspace_id.to_string(),
                            op: request.op,
                            pr_number: request.pr_number,
                            args: request.args,
                            body_text: request.body_text,
                            confirmed: request.confirmed,
                        }),
                        PendingReply::ScmPrQuery(reply),
                    ),
                    HostCommand::ListHubHosts { reply } => (
                        Body::ListHubHosts(ListHubHosts {}),
                        PendingReply::HubHosts(reply),
                    ),
                    HostCommand::ListHubAgents { host_id, reply } => (
                        Body::ListHubAgents(ListHubAgents {
                            host_id: host_id.map(|id| id.to_string()),
                        }),
                        PendingReply::HubAgents(reply),
                    ),
                    HostCommand::ListHubAttention { host_id, reply } => (
                        Body::ListHubAttention(ListHubAttention {
                            host_id: host_id.map(|id| id.to_string()),
                        }),
                        PendingReply::HubAttention(reply),
                    ),
                    HostCommand::SubscribeHubEvents {
                        topics,
                        replay_initial,
                        reply,
                    } => (
                        Body::SubscribeHubEvents(SubscribeHubEvents {
                            topics: topics
                                .into_iter()
                                .map(|t| corvid_protocol::wire::HubTopic::from(t) as i32)
                                .collect(),
                            replay_initial,
                        }),
                        PendingReply::HubEvents(reply),
                    ),
                    HostCommand::HubFocusAgent { key, reply } => (
                        Body::HubFocusAgent(HubFocusAgent {
                            key: Some(corvid_hub::wire::agent_key_to_wire(key.into())),
                        }),
                        PendingReply::Unit(reply),
                    ),
                    HostCommand::HubAcknowledgeAttention { key, reply } => (
                        Body::HubAcknowledgeAttention(HubAcknowledgeAttention {
                            key: Some(corvid_hub::wire::attention_key_to_wire(&key.into())),
                        }),
                        PendingReply::Unit(reply),
                    ),
                    HostCommand::RespondServiceCall { .. } => unreachable!(),
                };
                pending.insert(req_id.clone(), (Instant::now() + SDK_RPC_TIMEOUT, reply));
                let env = session.envelope(Some(req_id.clone()), body);
                if let Err(err) = writer.envelope(&env).await {
                    if let Some((_, reply)) = pending.remove(&req_id) {
                        reply.fail_with(SdkError::Connection(err.to_string()));
                    }
                    break;
                }
            }
        }
    }

    for (_, (_, reply)) in pending.drain() {
        reply.fail_with(SdkError::Closed);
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
