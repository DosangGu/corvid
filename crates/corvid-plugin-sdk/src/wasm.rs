//! WebAssembly guest SDK for Corvid plugins (`wasm32-unknown-unknown`).
//!
//! Uses `corvid_wasm_abi` to exchange bounded `corvid.protocol.v1.Envelope`
//! messages across the five `corvid_host` imports without WASI preopens.

use corvid_extension_host::PluginPermission;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    CallService, DismissPluginNotification, Envelope, FocusDesktopTarget, LaunchPluginPane,
    ListHubHosts, ListHubTerminals, PluginCommandContribution,
    PluginLaunchTarget as WireLaunchTarget, PluginStorageDelete, PluginStorageGet,
    PluginStorageSet, PublishServiceEvent, ReadPluginConfigDirRequest, RegisterPluginCommands,
    RegisterService, SendPluginNotification, ServiceResponse, SubscribeHubEvents, SubscribeService,
};
use corvid_protocol::{PROTOCOL_MAJOR, PROTOCOL_MINOR, ProtocolFault};
pub use corvid_wasm_abi::{
    ABI_VERSION, AbiLogLevel, AbiStatus, MAX_ABI_MESSAGE_BYTES, WasmGuestEvent, WasmPluginInit,
};
use prost::Message as _;
use uuid::Uuid;

use crate::codec::{
    decode_config_dir, decode_hub_events, decode_hub_hosts, decode_hub_terminals,
    decode_service_bytes, decode_services, decode_storage_delete, decode_storage_get,
    decode_storage_set, decode_unit,
};
use crate::error::SdkError;
use crate::pane::{
    OpenPluginPaneRequest, OpenedPluginPane, decode_opened_pane, decode_pane_host_event,
    decode_pane_host_response, open_plugin_pane_body, present_ui_tree_body, set_clipboard_body,
    update_meta_body,
};
use crate::types::{
    FocusTarget, HostEvent, HostInfo, HubEvent, HubTopic, PaneLaunchRequest, PaneLaunchTarget,
    PluginCommand, PluginConfigFile, PluginNotification, PluginNotificationAction, ServiceCall,
    ServiceEvent, TerminalInfo,
};

/// Low-level host transport backing [`WasmHostClient`].
pub trait WasmTransport {
    fn rpc_call(&self, request_envelope: &[u8]) -> Result<Vec<u8>, AbiStatus>;
    fn emit(&self, envelope: &[u8]) -> Result<(), AbiStatus>;
    fn set_timer(&self, timer_id: u64, delay_ms: u32) -> Result<(), AbiStatus>;
    fn now_millis(&self) -> i64;
    fn log(&self, level: AbiLogLevel, message: &str);
}

#[cfg(target_arch = "wasm32")]
#[link(wasm_import_module = "corvid_host")]
unsafe extern "C" {
    fn rpc_call(
        req_ptr: *const u8,
        req_len: u32,
        resp_ptr: *mut u8,
        resp_cap: u32,
        out_len_ptr: *mut u32,
    ) -> i32;
    fn emit(msg_ptr: *const u8, msg_len: u32) -> i32;
    fn set_timer(timer_id: u64, delay_ms: u32) -> i32;
    fn now_millis() -> i64;
    fn log(level: u32, msg_ptr: *const u8, msg_len: u32);
}

/// Default [`WasmTransport`] calling the `corvid_host` WebAssembly imports.
#[cfg(target_arch = "wasm32")]
#[derive(Clone, Copy, Debug, Default)]
pub struct HostImportTransport;

#[cfg(target_arch = "wasm32")]
impl WasmTransport for HostImportTransport {
    fn rpc_call(&self, request_envelope: &[u8]) -> Result<Vec<u8>, AbiStatus> {
        let req_len =
            u32::try_from(request_envelope.len()).map_err(|_| AbiStatus::PayloadTooLarge)?;
        let mut resp = vec![0u8; 4096];
        loop {
            let mut out_len: u32 = 0;
            let cap = u32::try_from(resp.len()).map_err(|_| AbiStatus::PayloadTooLarge)?;
            // SAFETY: pointers and lengths refer to valid initialized guest buffers.
            let code = unsafe {
                rpc_call(
                    request_envelope.as_ptr(),
                    req_len,
                    resp.as_mut_ptr(),
                    cap,
                    &mut out_len,
                )
            };
            let status = AbiStatus::from_code(code);
            match status {
                AbiStatus::Ok => {
                    let len = out_len as usize;
                    if len > resp.len() {
                        return Err(AbiStatus::Internal);
                    }
                    resp.truncate(len);
                    return Ok(resp);
                }
                AbiStatus::BufferTooSmall => {
                    let needed = out_len as usize;
                    if needed == 0 || needed > MAX_ABI_MESSAGE_BYTES {
                        return Err(AbiStatus::PayloadTooLarge);
                    }
                    resp.resize(needed, 0);
                }
                err => return Err(err),
            }
        }
    }

    fn emit(&self, envelope: &[u8]) -> Result<(), AbiStatus> {
        let msg_len = u32::try_from(envelope.len()).map_err(|_| AbiStatus::PayloadTooLarge)?;
        // SAFETY: pointer and length refer to a valid initialized slice.
        let code = unsafe { emit(envelope.as_ptr(), msg_len) };
        let status = AbiStatus::from_code(code);
        if status.is_ok() { Ok(()) } else { Err(status) }
    }

    fn set_timer(&self, timer_id: u64, delay_ms: u32) -> Result<(), AbiStatus> {
        // SAFETY: pure scalar arguments across the ABI boundary.
        let code = unsafe { set_timer(timer_id, delay_ms) };
        let status = AbiStatus::from_code(code);
        if status.is_ok() { Ok(()) } else { Err(status) }
    }

    fn now_millis(&self) -> i64 {
        // SAFETY: takes no pointers and returns wall-clock milliseconds.
        unsafe { now_millis() }
    }

    fn log(&self, level: AbiLogLevel, message: &str) {
        let bytes = message.as_bytes();
        let len = bytes.len().min(corvid_wasm_abi::MAX_LOG_BYTES);
        // SAFETY: pointer and clamped length refer to valid UTF-8 guest bytes.
        unsafe {
            log(level.as_code(), bytes.as_ptr(), len as u32);
        }
    }
}

/// Typed host client exposed to WASM plugins during [`PluginGuest::init`] and
/// [`PluginGuest::on_event`].
pub struct WasmHostClient<T: WasmTransport> {
    plugin_id: String,
    plugin_version: String,
    granted: Vec<PluginPermission>,
    transport: T,
}

impl<T: WasmTransport> WasmHostClient<T> {
    pub fn from_init(init: &WasmPluginInit, transport: T) -> Self {
        let granted = init
            .granted_permissions
            .iter()
            .filter_map(|raw| PluginPermission::parse(raw))
            .collect();
        Self {
            plugin_id: init.plugin_id.clone(),
            plugin_version: init.plugin_version.clone(),
            granted,
            transport,
        }
    }

    pub fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    pub fn plugin_version(&self) -> &str {
        &self.plugin_version
    }

    pub fn granted_permissions(&self) -> &[PluginPermission] {
        &self.granted
    }

    pub fn set_timer(&self, timer_id: u64, delay_ms: u32) -> Result<(), SdkError> {
        self.transport
            .set_timer(timer_id, delay_ms)
            .map_err(abi_status_error)
    }

    pub fn now_unix_ms(&self) -> i64 {
        self.transport.now_millis()
    }

    pub fn log(&self, level: AbiLogLevel, message: &str) {
        self.transport.log(level, message);
    }

    fn call_rpc<R>(
        &self,
        body: Body,
        decode: impl FnOnce(Body) -> Result<R, SdkError>,
    ) -> Result<R, SdkError> {
        let envelope = encode_envelope(body);
        let bytes = self
            .transport
            .rpc_call(&envelope)
            .map_err(abi_status_error)?;
        let reply = Envelope::decode(bytes.as_slice()).map_err(|err| SdkError::Protocol {
            code: "MalformedReply".into(),
            message: err.to_string(),
        })?;
        match reply.body {
            Some(Body::Error(err)) => {
                Err(SdkError::from_anyhow(ProtocolFault::from_wire(&err).into()))
            }
            Some(body) => decode(body),
            None => decode(Body::Pong(corvid_protocol::wire::Pong {})),
        }
    }

    fn send_one_way(&self, body: Body) -> Result<(), SdkError> {
        let envelope = encode_envelope(body);
        self.transport.emit(&envelope).map_err(abi_status_error)
    }

    pub fn storage_get(&self, key: &str) -> Result<Option<Vec<u8>>, SdkError> {
        self.call_rpc(
            Body::PluginStorageGet(PluginStorageGet {
                plugin_id: self.plugin_id.clone(),
                key: key.to_owned(),
            }),
            decode_storage_get,
        )
    }

    pub fn storage_set(&self, key: &str, value: &[u8]) -> Result<(), SdkError> {
        self.call_rpc(
            Body::PluginStorageSet(PluginStorageSet {
                plugin_id: self.plugin_id.clone(),
                key: key.to_owned(),
                value: value.to_vec(),
            }),
            decode_storage_set,
        )
    }

    pub fn storage_delete(&self, key: &str) -> Result<bool, SdkError> {
        self.call_rpc(
            Body::PluginStorageDelete(PluginStorageDelete {
                plugin_id: self.plugin_id.clone(),
                key: key.to_owned(),
            }),
            decode_storage_delete,
        )
    }

    pub fn read_plugin_config_dir(&self, subdir: &str) -> Result<Vec<PluginConfigFile>, SdkError> {
        self.call_rpc(
            Body::ReadPluginConfigDirRequest(ReadPluginConfigDirRequest {
                plugin_id: self.plugin_id.clone(),
                subdir: subdir.to_owned(),
            }),
            decode_config_dir,
        )
    }

    pub fn register_services(&self, service_ids: &[&str]) -> Result<Vec<String>, SdkError> {
        self.call_rpc(
            Body::RegisterService(RegisterService {
                plugin_id: self.plugin_id.clone(),
                service_ids: service_ids.iter().map(|s| (*s).to_owned()).collect(),
            }),
            decode_services,
        )
    }

    pub fn register_commands(&self, commands: &[PluginCommand]) -> Result<(), SdkError> {
        self.call_rpc(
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
            }),
            decode_unit,
        )
    }

    pub fn subscribe_hub_events(
        &self,
        topics: &[HubTopic],
        replay_initial: bool,
    ) -> Result<Vec<HubEvent>, SdkError> {
        self.call_rpc(
            Body::SubscribeHubEvents(SubscribeHubEvents {
                topics: topics
                    .iter()
                    .copied()
                    .map(|t| corvid_protocol::wire::HubTopic::from(t) as i32)
                    .collect(),
                replay_initial,
            }),
            decode_hub_events,
        )
    }

    pub fn list_hosts(&self) -> Result<Vec<HostInfo>, SdkError> {
        self.call_rpc(Body::ListHubHosts(ListHubHosts {}), decode_hub_hosts)
    }

    pub fn list_terminals(&self, host_id: Option<Uuid>) -> Result<Vec<TerminalInfo>, SdkError> {
        self.call_rpc(
            Body::ListHubTerminals(ListHubTerminals {
                host_id: host_id.map(|id| id.to_string()),
            }),
            decode_hub_terminals,
        )
    }

    pub fn open_plugin_pane(
        &self,
        request: OpenPluginPaneRequest,
    ) -> Result<OpenedPluginPane, SdkError> {
        self.call_rpc(open_plugin_pane_body(request), decode_opened_pane)
    }

    pub fn present_ui_tree(
        &self,
        instance_id: Uuid,
        revision: u64,
        tree: &corvid_ui_schema::UiTree,
    ) -> Result<(), SdkError> {
        let body = present_ui_tree_body(instance_id, revision, tree)?;
        self.call_rpc(body, decode_unit)
    }

    pub fn set_pane_clipboard(&self, instance_id: Uuid, text: String) -> Result<(), SdkError> {
        self.call_rpc(
            set_clipboard_body(instance_id, text),
            decode_pane_host_response,
        )
    }

    pub fn update_pane_meta(
        &self,
        instance_id: Uuid,
        title: Option<Option<String>>,
        state_json: Option<Option<String>>,
        status_summary: Option<Option<String>>,
    ) -> Result<(), SdkError> {
        self.call_rpc(
            update_meta_body(instance_id, title, state_json, status_summary),
            decode_pane_host_response,
        )
    }

    pub fn subscribe_service(&self, service_id: &str, topics: &[&str]) -> Result<(), SdkError> {
        self.call_rpc(
            Body::SubscribeService(SubscribeService {
                service_id: service_id.to_owned(),
                topics: topics.iter().map(|s| (*s).to_owned()).collect(),
                host_id: None,
                unsubscribe: false,
            }),
            decode_unit,
        )
    }

    pub fn publish_service_event(
        &self,
        service_id: &str,
        topic: &str,
        payload_json: &[u8],
    ) -> Result<(), SdkError> {
        self.call_rpc(
            Body::PublishServiceEvent(PublishServiceEvent {
                service_id: service_id.to_owned(),
                topic: topic.to_owned(),
                payload_json: payload_json.to_vec(),
            }),
            decode_unit,
        )
    }

    pub fn publish_service_event_json<P: serde::Serialize>(
        &self,
        service_id: &str,
        topic: &str,
        payload: &P,
    ) -> Result<(), SdkError> {
        let bytes =
            serde_json::to_vec(payload).map_err(|e| SdkError::InvalidArgument(e.to_string()))?;
        self.publish_service_event(service_id, topic, &bytes)
    }

    pub fn call_service(
        &self,
        service_id: &str,
        method: &str,
        payload_json: &[u8],
    ) -> Result<Vec<u8>, SdkError> {
        self.call_rpc(
            Body::CallService(CallService {
                service_id: service_id.to_owned(),
                method: method.to_owned(),
                payload_json: payload_json.to_vec(),
                host_id: None,
            }),
            decode_service_bytes,
        )
    }

    pub fn respond_service_call(&self, call_id: &str, payload_json: &[u8]) -> Result<(), SdkError> {
        self.send_one_way(Body::ServiceResponse(ServiceResponse {
            call_id: call_id.to_owned(),
            ok: true,
            payload_json: payload_json.to_vec(),
            error_code: None,
            error_message: None,
        }))
    }

    pub fn respond_service_error(
        &self,
        call_id: &str,
        error_code: &str,
        error_message: &str,
    ) -> Result<(), SdkError> {
        self.send_one_way(Body::ServiceResponse(ServiceResponse {
            call_id: call_id.to_owned(),
            ok: false,
            payload_json: Vec::new(),
            error_code: Some(error_code.to_owned()),
            error_message: Some(error_message.to_owned()),
        }))
    }

    pub fn launch_pane(&self, request: PaneLaunchRequest) -> Result<(), SdkError> {
        let target = match request.target {
            PaneLaunchTarget::NewTab => WireLaunchTarget::NewTab as i32,
            PaneLaunchTarget::SplitHorizontal => WireLaunchTarget::SplitHorizontal as i32,
            PaneLaunchTarget::SplitVertical => WireLaunchTarget::SplitVertical as i32,
            PaneLaunchTarget::SplitHorizontalBefore => {
                WireLaunchTarget::SplitHorizontalBefore as i32
            }
            PaneLaunchTarget::SplitVerticalBefore => WireLaunchTarget::SplitVerticalBefore as i32,
        };
        self.call_rpc(
            Body::LaunchPluginPane(LaunchPluginPane {
                plugin_id: self.plugin_id.clone(),
                label: request.label,
                argv: request.argv,
                target,
                host_id: request.host_id.map(|id| id.to_string()),
                workspace_id: request.workspace_id.map(|id| id.to_string()),
            }),
            decode_unit,
        )
    }

    pub fn focus_target(&self, target: FocusTarget) -> Result<(), SdkError> {
        self.call_rpc(
            Body::FocusDesktopTarget(FocusDesktopTarget {
                host_id: target.host_id.to_string(),
                remote_epoch: target.remote_epoch.to_string(),
                terminal_id: target.terminal_id.map(|id| id.to_string()),
                pane_id: target.pane_id.map(|id| id.to_string()),
            }),
            decode_unit,
        )
    }

    pub fn notify(&self, notification: PluginNotification) -> Result<(), SdkError> {
        let (focus_target, action_id) = match notification.action {
            Some(PluginNotificationAction::FocusTerminal(target)) => (
                Some(FocusDesktopTarget {
                    host_id: target.host_id.to_string(),
                    remote_epoch: target.remote_epoch.to_string(),
                    terminal_id: target.terminal_id.map(|id| id.to_string()),
                    pane_id: target.pane_id.map(|id| id.to_string()),
                }),
                None,
            ),
            Some(PluginNotificationAction::InvokeAction { action_id }) => (None, Some(action_id)),
            None => (None, None),
        };
        self.call_rpc(
            Body::SendPluginNotification(SendPluginNotification {
                plugin_id: self.plugin_id.clone(),
                notification_id: notification.id,
                title: notification.title,
                body: notification.body,
                sound: notification.sound,
                focus_target,
                action_id,
            }),
            decode_unit,
        )
    }

    pub fn dismiss_notification(&self, notification_id: &str) -> Result<(), SdkError> {
        self.call_rpc(
            Body::DismissPluginNotification(DismissPluginNotification {
                plugin_id: self.plugin_id.clone(),
                notification_id: notification_id.to_owned(),
            }),
            decode_unit,
        )
    }
}

/// Decoded guest-side event passed to [`PluginGuest::on_event`].
#[derive(Clone, Debug, PartialEq)]
pub enum WasmEvent {
    Host(HostEvent),
    TimerFired { timer_id: u64 },
    Shutdown,
}

/// Event-driven plugin implementation exported to the Corvid WASM host.
pub trait PluginGuest: Sized + 'static {
    fn init<T: WasmTransport>(
        host: &WasmHostClient<T>,
        init: &WasmPluginInit,
    ) -> Result<Self, SdkError>;

    fn on_event<T: WasmTransport>(
        &mut self,
        host: &WasmHostClient<T>,
        event: WasmEvent,
    ) -> Result<(), SdkError>;
}

/// Decodes a raw [`WasmGuestEvent`] frame into zero or more typed [`WasmEvent`] values.
///
/// A single `ServiceEventBatch` envelope expands into one [`WasmEvent`] per item
/// so batched service events are delivered without dropping trailing entries.
pub fn decode_wasm_event(raw: &[u8]) -> Result<Vec<WasmEvent>, AbiStatus> {
    let event = WasmGuestEvent::decode(raw).map_err(|_| AbiStatus::InvalidArgument)?;
    match event {
        WasmGuestEvent::TimerFired { timer_id } => Ok(vec![WasmEvent::TimerFired { timer_id }]),
        WasmGuestEvent::Shutdown => Ok(vec![WasmEvent::Shutdown]),
        WasmGuestEvent::Envelope(payload) => {
            let envelope =
                Envelope::decode(payload.as_slice()).map_err(|_| AbiStatus::InvalidArgument)?;
            let Some(body) = envelope.body else {
                return Ok(Vec::new());
            };
            Ok(decode_host_event_body(body)
                .into_iter()
                .map(WasmEvent::Host)
                .collect())
        }
    }
}

fn decode_host_event_body(body: Body) -> Vec<HostEvent> {
    match body {
        Body::InvokePluginAction(act) => vec![HostEvent::ActionInvoked {
            action_id: act.action_id,
        }],
        Body::RetirePlugin(_) => vec![HostEvent::Retire],
        Body::ServiceCallRequest(req) => vec![HostEvent::ServiceCall(ServiceCall {
            call_id: req.call_id,
            caller_plugin_id: req.caller_plugin_id,
            service_id: req.service_id,
            method: req.method,
            payload_json: req.payload_json,
        })],
        Body::ServiceEventBatch(batch) => batch
            .events
            .into_iter()
            .map(|ev| {
                let host_id = ev
                    .host_id
                    .as_deref()
                    .and_then(|raw| Uuid::parse_str(raw).ok());
                HostEvent::ServiceEvent(ServiceEvent {
                    service_id: ev.service_id,
                    topic: ev.topic,
                    payload_json: ev.payload_json,
                    sequence: ev.sequence,
                    host_id,
                })
            })
            .collect(),
        Body::ServiceProviderChanged(changed) => {
            let host_id = changed
                .host_id
                .as_deref()
                .and_then(|raw| Uuid::parse_str(raw).ok());
            vec![HostEvent::ServiceProviderChanged {
                service_id: changed.service_id,
                available: changed.available,
                provider_plugin_id: changed.provider_plugin_id,
                host_id,
            }]
        }
        Body::HubEventBatch(batch) => {
            let events: Vec<HubEvent> = batch
                .events
                .iter()
                .filter_map(|item| corvid_hub::wire::event_from_wire(item).ok())
                .map(Into::into)
                .collect();
            if events.is_empty() {
                Vec::new()
            } else {
                vec![HostEvent::HubEvents(events)]
            }
        }
        other => decode_pane_host_event(other)
            .map(|ev| vec![HostEvent::Pane(ev)])
            .unwrap_or_default(),
    }
}

fn encode_envelope(body: Body) -> Vec<u8> {
    Envelope {
        protocol_major: PROTOCOL_MAJOR,
        protocol_minor: PROTOCOL_MINOR,
        request_id: None,
        host_id: None,
        server_epoch: None,
        subscription_id: None,
        sequence: None,
        body: Some(body),
    }
    .encode_to_vec()
}

fn abi_status_error(status: AbiStatus) -> SdkError {
    match status {
        AbiStatus::PermissionDenied => SdkError::PermissionDenied("host denied request".into()),
        AbiStatus::InvalidArgument => SdkError::InvalidArgument("invalid ABI argument".into()),
        AbiStatus::Timeout => SdkError::Timeout,
        AbiStatus::Closed => SdkError::Closed,
        other => SdkError::Protocol {
            code: format!("Abi{other:?}"),
            message: format!("host call failed with status {}", other.as_code()),
        },
    }
}

/// Maps an SDK error back into an [`AbiStatus`] code for guest export returns.
pub fn sdk_error_to_abi_status(err: &SdkError) -> AbiStatus {
    match err {
        SdkError::PermissionDenied(_) => AbiStatus::PermissionDenied,
        SdkError::InvalidArgument(_) => AbiStatus::InvalidArgument,
        SdkError::Timeout => AbiStatus::Timeout,
        SdkError::Closed => AbiStatus::Closed,
        _ => AbiStatus::Internal,
    }
}

/// Exports the four Corvid WASM ABI entrypoints for a [`PluginGuest`] type.
#[cfg(target_arch = "wasm32")]
#[macro_export]
macro_rules! export_wasm_plugin {
    ($plugin_ty:ty) => {
        struct __CorvidWasmState {
            plugin: $plugin_ty,
            host: $crate::wasm::WasmHostClient<$crate::wasm::HostImportTransport>,
        }

        thread_local! {
            static __CORVID_WASM_STATE: ::std::cell::RefCell<Option<__CorvidWasmState>> =
                const { ::std::cell::RefCell::new(None) };
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn corvid_alloc(len: u32) -> *mut u8 {
            let mut buf = Vec::<u8>::with_capacity(len as usize);
            let ptr = buf.as_mut_ptr();
            ::std::mem::forget(buf);
            ptr
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn corvid_dealloc(ptr: *mut u8, len: u32) {
            if ptr.is_null() {
                return;
            }
            // SAFETY: caller guarantees `ptr` and `len` came from `corvid_alloc`.
            unsafe {
                drop(Vec::from_raw_parts(ptr, 0, len as usize));
            }
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn corvid_init(ptr: *const u8, len: u32) -> i32 {
            if ptr.is_null() {
                return $crate::wasm::AbiStatus::InvalidArgument.as_code();
            }
            // SAFETY: host guarantees `ptr..ptr+len` is a valid initialized byte slice.
            let raw = unsafe { ::std::slice::from_raw_parts(ptr, len as usize) };
            let init = match $crate::wasm::WasmPluginInit::decode_json(raw) {
                Ok(init) => init,
                Err(_) => return $crate::wasm::AbiStatus::InvalidArgument.as_code(),
            };
            if init.abi_version != $crate::wasm::ABI_VERSION {
                return $crate::wasm::AbiStatus::InvalidArgument.as_code();
            }
            let host =
                $crate::wasm::WasmHostClient::from_init(&init, $crate::wasm::HostImportTransport);
            let plugin = match <$plugin_ty as $crate::wasm::PluginGuest>::init(&host, &init) {
                Ok(plugin) => plugin,
                Err(err) => {
                    host.log(
                        $crate::wasm::AbiLogLevel::Error,
                        &format!("plugin init failed: {err}"),
                    );
                    return $crate::wasm::sdk_error_to_abi_status(&err).as_code();
                }
            };
            __CORVID_WASM_STATE.with(|slot| {
                *slot.borrow_mut() = Some(__CorvidWasmState { plugin, host });
            });
            $crate::wasm::AbiStatus::Ok.as_code()
        }

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn corvid_on_event(ptr: *const u8, len: u32) -> i32 {
            if ptr.is_null() {
                return $crate::wasm::AbiStatus::InvalidArgument.as_code();
            }
            // SAFETY: host guarantees `ptr..ptr+len` is a valid initialized byte slice.
            let raw = unsafe { ::std::slice::from_raw_parts(ptr, len as usize) };
            let events = match $crate::wasm::decode_wasm_event(raw) {
                Ok(events) => events,
                Err(status) => return status.as_code(),
            };
            if events.is_empty() {
                return $crate::wasm::AbiStatus::Ok.as_code();
            }
            __CORVID_WASM_STATE.with(|slot| {
                let mut guard = slot.borrow_mut();
                let Some(state) = guard.as_mut() else {
                    return $crate::wasm::AbiStatus::Closed.as_code();
                };
                for event in events {
                    if let Err(err) = <$plugin_ty as $crate::wasm::PluginGuest>::on_event(
                        &mut state.plugin,
                        &state.host,
                        event,
                    ) {
                        state.host.log(
                            $crate::wasm::AbiLogLevel::Error,
                            &format!("plugin event handler failed: {err}"),
                        );
                        return $crate::wasm::sdk_error_to_abi_status(&err).as_code();
                    }
                }
                $crate::wasm::AbiStatus::Ok.as_code()
            })
        }
    };
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use corvid_protocol::wire::{
        PluginConfigFileEntry, PluginStorageResult, Pong, ReadPluginConfigDirResponse,
        ServiceRegistered,
    };

    use super::*;

    #[derive(Clone, Default)]
    struct MockTransport {
        handler: Rc<RefCell<Option<Box<dyn FnMut(Body) -> Result<Body, AbiStatus>>>>>,
        emitted: Rc<RefCell<Vec<Body>>>,
        timers: Rc<RefCell<Vec<(u64, u32)>>>,
        logs: Rc<RefCell<Vec<(AbiLogLevel, String)>>>,
    }

    impl MockTransport {
        fn with_reply(f: impl FnMut(Body) -> Result<Body, AbiStatus> + 'static) -> Self {
            Self {
                handler: Rc::new(RefCell::new(Some(Box::new(f)))),
                ..Default::default()
            }
        }
    }

    impl WasmTransport for MockTransport {
        fn rpc_call(&self, request_envelope: &[u8]) -> Result<Vec<u8>, AbiStatus> {
            let env = Envelope::decode(request_envelope).unwrap();
            let mut guard = self.handler.borrow_mut();
            let handler = guard.as_mut().expect("mock handler set");
            let reply_body = handler(env.body.expect("request body"))?;
            Ok(encode_envelope(reply_body))
        }

        fn emit(&self, envelope: &[u8]) -> Result<(), AbiStatus> {
            let env = Envelope::decode(envelope).unwrap();
            self.emitted.borrow_mut().push(env.body.expect("emit body"));
            Ok(())
        }

        fn set_timer(&self, timer_id: u64, delay_ms: u32) -> Result<(), AbiStatus> {
            self.timers.borrow_mut().push((timer_id, delay_ms));
            Ok(())
        }

        fn now_millis(&self) -> i64 {
            1_700_000_000_123
        }

        fn log(&self, level: AbiLogLevel, message: &str) {
            self.logs.borrow_mut().push((level, message.to_owned()));
        }
    }

    fn sample_init() -> WasmPluginInit {
        WasmPluginInit {
            abi_version: ABI_VERSION,
            plugin_id: "corvid.sample".into(),
            plugin_version: "0.1.0".into(),
            granted_permissions: vec!["storage.private".into(), "service.provide".into()],
        }
    }

    #[test]
    fn wasm_host_client_round_trips_storage_config_services_and_timers() {
        let transport = MockTransport::with_reply(|body| match body {
            Body::PluginStorageGet(req) => {
                assert_eq!(req.plugin_id, "corvid.sample");
                assert_eq!(req.key, "state");
                Ok(Body::PluginStorageResult(PluginStorageResult {
                    found: true,
                    value: Some(b"ok".to_vec()),
                }))
            }
            Body::ReadPluginConfigDirRequest(req) => {
                assert_eq!(req.plugin_id, "corvid.sample");
                assert_eq!(req.subdir, "providers");
                Ok(Body::ReadPluginConfigDirResponse(
                    ReadPluginConfigDirResponse {
                        files: vec![PluginConfigFileEntry {
                            name: "claude.json".into(),
                            content: b"{}".to_vec(),
                        }],
                    },
                ))
            }
            Body::RegisterService(req) => Ok(Body::ServiceRegistered(ServiceRegistered {
                plugin_id: req.plugin_id,
                registered_service_ids: req.service_ids,
            })),
            Body::PublishServiceEvent(req) => {
                assert_eq!(req.service_id, "sample.v1");
                assert_eq!(req.topic, "updated");
                assert_eq!(req.payload_json, br#"{"n":1}"#);
                Ok(Body::Pong(Pong {}))
            }
            _ => Err(AbiStatus::InvalidArgument),
        });
        let client = WasmHostClient::from_init(&sample_init(), transport.clone());

        assert_eq!(client.storage_get("state").unwrap(), Some(b"ok".to_vec()));
        let files = client.read_plugin_config_dir("providers").unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, "claude.json");
        assert_eq!(
            client.register_services(&["sample.v1"]).unwrap(),
            vec!["sample.v1"]
        );
        client
            .publish_service_event_json("sample.v1", "updated", &serde_json::json!({ "n": 1 }))
            .unwrap();
        client.set_timer(42, 250).unwrap();
        assert_eq!(client.now_unix_ms(), 1_700_000_000_123);
        client.log(AbiLogLevel::Info, "hello");
        client.respond_service_call("c1", b"{}").unwrap();

        assert_eq!(*transport.timers.borrow(), vec![(42, 250)]);
        assert_eq!(
            *transport.logs.borrow(),
            vec![(AbiLogLevel::Info, "hello".into())]
        );
        assert_eq!(transport.emitted.borrow().len(), 1);
    }

    #[test]
    fn wasm_host_client_maps_protocol_faults_and_abi_errors() {
        let fault_transport = MockTransport::with_reply(|_| {
            Ok(Body::Error(
                ProtocolFault::new("PermissionDenied", "denied").into_wire(),
            ))
        });
        let fault_client = WasmHostClient::from_init(&sample_init(), fault_transport);
        assert!(matches!(
            fault_client.storage_get("state"),
            Err(SdkError::PermissionDenied(_))
        ));

        let timeout_transport = MockTransport::with_reply(|_| Err(AbiStatus::Timeout));
        let timeout_client = WasmHostClient::from_init(&sample_init(), timeout_transport);
        assert!(matches!(
            timeout_client.storage_get("state"),
            Err(SdkError::Timeout)
        ));
    }

    #[test]
    fn decode_wasm_event_handles_timer_shutdown_and_batched_envelopes() {
        let timer_raw = WasmGuestEvent::TimerFired { timer_id: 7 }.encode().unwrap();
        assert_eq!(
            decode_wasm_event(&timer_raw),
            Ok(vec![WasmEvent::TimerFired { timer_id: 7 }])
        );

        let shutdown_raw = WasmGuestEvent::Shutdown.encode().unwrap();
        assert_eq!(
            decode_wasm_event(&shutdown_raw),
            Ok(vec![WasmEvent::Shutdown])
        );

        let action_env = encode_envelope(Body::InvokePluginAction(
            corvid_protocol::wire::InvokePluginAction {
                plugin_id: "corvid.sample".into(),
                action_id: "open".into(),
            },
        ));
        let action_raw = WasmGuestEvent::Envelope(action_env).encode().unwrap();
        assert_eq!(
            decode_wasm_event(&action_raw),
            Ok(vec![WasmEvent::Host(HostEvent::ActionInvoked {
                action_id: "open".into()
            })])
        );

        let batch_env = encode_envelope(Body::ServiceEventBatch(
            corvid_protocol::wire::ServiceEventBatch {
                events: vec![
                    corvid_protocol::wire::ServiceEventItem {
                        service_id: "sample.v1".into(),
                        topic: "t1".into(),
                        payload_json: b"1".to_vec(),
                        sequence: 1,
                        host_id: None,
                    },
                    corvid_protocol::wire::ServiceEventItem {
                        service_id: "sample.v1".into(),
                        topic: "t2".into(),
                        payload_json: b"2".to_vec(),
                        sequence: 2,
                        host_id: None,
                    },
                ],
            },
        ));
        let batch_raw = WasmGuestEvent::Envelope(batch_env).encode().unwrap();
        let decoded = decode_wasm_event(&batch_raw).unwrap();
        assert_eq!(decoded.len(), 2);
        assert_eq!(
            decoded[0],
            WasmEvent::Host(HostEvent::ServiceEvent(ServiceEvent {
                service_id: "sample.v1".into(),
                topic: "t1".into(),
                payload_json: b"1".to_vec(),
                sequence: 1,
                host_id: None,
            }))
        );
        assert_eq!(
            decoded[1],
            WasmEvent::Host(HostEvent::ServiceEvent(ServiceEvent {
                service_id: "sample.v1".into(),
                topic: "t2".into(),
                payload_json: b"2".to_vec(),
                sequence: 2,
                host_id: None,
            }))
        );
    }

    #[test]
    fn wasm_declarative_ui_present_and_action_decode_round_trip() {
        let instance_id = Uuid::new_v4();
        let host_id = Uuid::new_v4();
        let workspace_id = Uuid::new_v4();
        let tab_id = Uuid::new_v4();
        let pane_id = Uuid::new_v4();

        let tree = corvid_ui_schema::UiTree::new(corvid_ui_schema::UiNode::button(
            "run",
            "Run",
            corvid_ui_schema::ButtonVariant::Primary,
        ));
        let transport = MockTransport::with_reply(move |body| match body {
            Body::PresentUiTree(req) => {
                assert_eq!(req.instance_id, instance_id.to_string());
                assert_eq!(req.revision, 1);
                Ok(Body::Pong(Pong {}))
            }
            _ => Err(AbiStatus::InvalidArgument),
        });
        let client = WasmHostClient::from_init(&sample_init(), transport);
        client.present_ui_tree(instance_id, 1, &tree).unwrap();

        let attach_env = encode_envelope(Body::AttachPluginPane(
            corvid_protocol::wire::AttachPluginPane {
                instance_id: instance_id.to_string(),
                host_id: host_id.to_string(),
                workspace_id: workspace_id.to_string(),
                tab_id: tab_id.to_string(),
                pane_id: pane_id.to_string(),
                view_kind: "demo".into(),
                title: Some("Demo".into()),
                state_json: None,
                theme: None,
                width_px: 800,
                height_px: 600,
                scale_factor: 1.0,
            },
        ));
        let attach_raw = WasmGuestEvent::Envelope(attach_env).encode().unwrap();
        let attach_decoded = decode_wasm_event(&attach_raw).unwrap();
        assert!(matches!(
            attach_decoded.as_slice(),
            [WasmEvent::Host(HostEvent::Pane(crate::pane::PaneHostEvent::Attached(info)))]
                if info.instance_id == instance_id && info.view_kind == "demo"
        ));

        let action = corvid_ui_schema::UiAction::Click {
            action_id: "run".into(),
        };
        let action_env =
            encode_envelope(Body::UiActionEvent(corvid_protocol::wire::UiActionEvent {
                instance_id: instance_id.to_string(),
                action_json: action.to_validated_json().unwrap(),
            }));
        let action_raw = WasmGuestEvent::Envelope(action_env).encode().unwrap();
        let action_decoded = decode_wasm_event(&action_raw).unwrap();
        assert_eq!(
            action_decoded,
            vec![WasmEvent::Host(HostEvent::Pane(
                crate::pane::PaneHostEvent::UiAction {
                    instance_id,
                    action,
                }
            ))]
        );

        let detach_env = encode_envelope(Body::DetachPluginPane(
            corvid_protocol::wire::DetachPluginPane {
                instance_id: instance_id.to_string(),
            },
        ));
        let detach_raw = WasmGuestEvent::Envelope(detach_env).encode().unwrap();
        assert_eq!(
            decode_wasm_event(&detach_raw).unwrap(),
            vec![WasmEvent::Host(HostEvent::Pane(
                crate::pane::PaneHostEvent::Detached { instance_id }
            ))]
        );
    }
}
