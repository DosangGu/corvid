pub use corvid_extension_host::{FILE_VIEWER_VIEW_KIND, FileViewerState};
#[cfg(feature = "native")]
use corvid_extension_host::{PluginSurfaceShm, SurfaceLayout};
#[cfg(any(feature = "native", feature = "wasm"))]
use corvid_protocol::wire::envelope::Body;
#[cfg(any(feature = "native", feature = "wasm"))]
use corvid_protocol::wire::pane_host_request::Action as WireHostAction;
#[cfg(any(feature = "native", feature = "wasm"))]
use corvid_protocol::wire::pane_input_event::Kind as WireInputKind;
#[cfg(any(feature = "native", feature = "wasm"))]
use corvid_protocol::wire::present_ui_tree::Update as WireUiTreeUpdate;
#[cfg(any(feature = "native", feature = "wasm"))]
use corvid_protocol::wire::{
    AttachPluginPane, ConfigurePaneSurface, OpenPluginPane, PaneHostRequest,
    PaneOpenTarget as WireOpenTarget, PanePixelRect as WirePixelRect,
    PanePointerButton as WirePointerButton, PanePointerKind as WirePointerKind, PaneSetClipboard,
    PaneSurfaceTransport as WireTransport, PaneThemePalette as WireTheme, PaneUpdateMeta,
    PresentUiTree,
};
#[cfg(feature = "native")]
use corvid_protocol::wire::{
    PaneArrangeTab, PaneCursorShape as WireCursorShape, PaneSetTabAutoTitle, PaneSurfaceAttached,
    PaneTabArrangeAction as WireTabArrangeAction, PresentPaneFrame,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[cfg(any(feature = "native", feature = "wasm"))]
use crate::codec::unexpected_reply;
#[cfg(any(feature = "native", feature = "wasm"))]
use crate::error::SdkError;
#[cfg(feature = "native")]
use crate::{codec::decode_unit, host::HostClient};

pub const PANE_MOD_SHIFT: u32 = 1 << 0;
pub const PANE_MOD_CTRL: u32 = 1 << 1;
pub const PANE_MOD_ALT: u32 = 1 << 2;
pub const PANE_MOD_META: u32 = 1 << 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneTabArrangeAction {
    FlipAxis,
    SwapPanes,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneOpenTarget {
    #[default]
    NewTab,
    SplitHorizontal,
    SplitVertical,
    ReuseOrSplit,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenPluginPaneRequest {
    pub view_kind: String,
    pub title: Option<String>,
    pub state_json: Option<String>,
    pub target: PaneOpenTarget,
    pub host_id: Option<Uuid>,
    pub workspace_id: Option<Uuid>,
    pub focus: bool,
    #[serde(default)]
    pub source_pane_id: Option<Uuid>,
    #[serde(default)]
    pub target_plugin_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenedPluginPane {
    pub pane_id: Uuid,
    pub tab_id: Uuid,
    pub workspace_id: Uuid,
    pub host_id: Uuid,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneThemePalette {
    pub background_rgb: u32,
    pub surface_rgb: u32,
    pub foreground_rgb: u32,
    pub muted_rgb: u32,
    pub accent_rgb: u32,
    pub border_rgb: u32,
    pub dark: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanePixelRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[cfg(any(feature = "native", feature = "wasm"))]
impl From<PanePixelRect> for WirePixelRect {
    fn from(rect: PanePixelRect) -> Self {
        Self {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneCursorShape {
    #[default]
    Default,
    Pointer,
    Text,
    Crosshair,
    Move,
    EwResize,
    NsResize,
    NotAllowed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaneSurfaceTransport {
    ShmDoubleBufferBgra8,
    DeclarativeUi,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PaneAttachInfo {
    pub instance_id: Uuid,
    pub host_id: Uuid,
    pub workspace_id: Uuid,
    pub tab_id: Uuid,
    pub pane_id: Uuid,
    pub view_kind: String,
    pub title: Option<String>,
    pub state_json: Option<String>,
    pub theme: PaneThemePalette,
    pub width_px: u32,
    pub height_px: u32,
    pub scale_factor: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PaneSurfaceConfig {
    pub instance_id: Uuid,
    pub generation: u64,
    pub transport: PaneSurfaceTransport,
    pub width_px: u32,
    pub height_px: u32,
    pub scale_factor: f32,
    pub shm_name: String,
    pub stride_bytes: u32,
    pub slot0_offset: u64,
    pub slot1_offset: u64,
    pub total_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PanePointerKind {
    Move,
    Down,
    Up,
    Leave,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PanePointerButton {
    #[default]
    None,
    Left,
    Right,
    Middle,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneModifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
}

impl PaneModifiers {
    pub const fn from_bits(bits: u32) -> Self {
        Self {
            shift: (bits & PANE_MOD_SHIFT) != 0,
            ctrl: (bits & PANE_MOD_CTRL) != 0,
            alt: (bits & PANE_MOD_ALT) != 0,
            meta: (bits & PANE_MOD_META) != 0,
        }
    }

    pub const fn bits(self) -> u32 {
        (if self.shift { PANE_MOD_SHIFT } else { 0 })
            | (if self.ctrl { PANE_MOD_CTRL } else { 0 })
            | (if self.alt { PANE_MOD_ALT } else { 0 })
            | (if self.meta { PANE_MOD_META } else { 0 })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum PaneInput {
    Pointer {
        kind: PanePointerKind,
        button: PanePointerButton,
        x: f32,
        y: f32,
        modifiers: PaneModifiers,
        click_count: u32,
    },
    Scroll {
        delta_x: f32,
        delta_y: f32,
        x: f32,
        y: f32,
        modifiers: PaneModifiers,
        pixel_delta: bool,
    },
    Key {
        pressed: bool,
        repeat: bool,
        key: String,
        text: Option<String>,
        modifiers: PaneModifiers,
    },
    ImePreedit {
        text: String,
        cursor_start: u32,
        cursor_end: u32,
    },
    ImeCommit {
        text: String,
    },
    ImeCancel,
    Focus {
        focused: bool,
    },
    ClipboardPaste {
        text: String,
    },
    Resize {
        width_px: u32,
        height_px: u32,
        scale_factor: f32,
    },
    Theme(PaneThemePalette),
}

#[derive(Clone, Debug, PartialEq)]
pub enum PaneHostEvent {
    Attached(PaneAttachInfo),
    ConfigureSurface(PaneSurfaceConfig),
    FrameAck {
        instance_id: Uuid,
        generation: u64,
        frame_id: u64,
        released_slot: u32,
    },
    Input {
        instance_id: Uuid,
        event: PaneInput,
    },
    UiAction {
        instance_id: Uuid,
        action: corvid_ui_schema::UiAction,
    },
    Detached {
        instance_id: Uuid,
    },
}

#[cfg(feature = "native")]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PresentOptions {
    pub dirty_rects: Vec<PanePixelRect>,
    pub cursor_shape: PaneCursorShape,
    pub ime_cursor_rect: Option<PanePixelRect>,
    pub status_summary: Option<String>,
}

/// Framework-neutral double-buffered BGRA8 offscreen surface wrapper.
#[cfg(feature = "native")]
pub struct PaneSurface {
    instance_id: Uuid,
    generation: u64,
    shm: Option<PluginSurfaceShm>,
    width_px: u32,
    height_px: u32,
    stride_bytes: u32,
    scale_factor: f32,
    next_slot: u32,
    next_frame_id: u64,
    in_flight_frame: Option<u64>,
}

#[cfg(feature = "native")]
impl PaneSurface {
    pub fn new(instance_id: Uuid) -> Self {
        Self {
            instance_id,
            generation: 0,
            shm: None,
            width_px: 0,
            height_px: 0,
            stride_bytes: 0,
            scale_factor: 1.0,
            next_slot: 0,
            next_frame_id: 1,
            in_flight_frame: None,
        }
    }

    pub fn instance_id(&self) -> Uuid {
        self.instance_id
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width_px, self.height_px)
    }

    pub fn stride_bytes(&self) -> u32 {
        self.stride_bytes
    }

    pub fn scale_factor(&self) -> f32 {
        self.scale_factor
    }

    pub fn can_present(&self) -> bool {
        self.shm.is_some() && self.in_flight_frame.is_none()
    }

    fn apply_config(&mut self, cfg: PaneSurfaceConfig) -> Result<u64, SdkError> {
        if cfg.instance_id != self.instance_id {
            return Err(SdkError::InvalidArgument(
                "ConfigurePaneSurface instance_id mismatch".into(),
            ));
        }
        if cfg.generation <= self.generation {
            return Err(SdkError::InvalidArgument(
                "surface generation must increase monotonically".into(),
            ));
        }
        let layout = SurfaceLayout::new(cfg.width_px, cfg.height_px)
            .map_err(|e| SdkError::InvalidArgument(e.to_string()))?;
        if cfg.stride_bytes != layout.stride_bytes
            || cfg.slot0_offset != layout.slot0_offset
            || cfg.slot1_offset != layout.slot1_offset
            || cfg.total_bytes != u64::try_from(layout.total_bytes).unwrap_or(u64::MAX)
        {
            return Err(SdkError::InvalidArgument(
                "ConfigurePaneSurface layout does not match BGRA8 double buffer".into(),
            ));
        }
        let shm = PluginSurfaceShm::attach(&cfg.shm_name, layout)
            .map_err(|e| SdkError::InvalidArgument(e.to_string()))?;
        self.shm = Some(shm);
        self.generation = cfg.generation;
        self.width_px = cfg.width_px;
        self.height_px = cfg.height_px;
        self.stride_bytes = cfg.stride_bytes;
        self.scale_factor = cfg.scale_factor;
        self.next_slot = 0;
        self.in_flight_frame = None;
        Ok(cfg.generation)
    }

    pub fn on_configure(
        &mut self,
        host: &HostClient,
        cfg: PaneSurfaceConfig,
    ) -> Result<(), SdkError> {
        let generation = self.apply_config(cfg)?;
        host.ack_surface_attached(self.instance_id, generation)
    }

    pub async fn on_configure_async(
        &mut self,
        host: &HostClient,
        cfg: PaneSurfaceConfig,
    ) -> Result<(), SdkError> {
        let generation = self.apply_config(cfg)?;
        host.ack_surface_attached_async(self.instance_id, generation)
            .await
    }

    pub fn on_frame_ack(&mut self, generation: u64, frame_id: u64, released_slot: u32) {
        let _ = released_slot;
        if self.generation == generation && self.in_flight_frame == Some(frame_id) {
            self.in_flight_frame = None;
        }
    }

    /// Returns a writable BGRA8 slice for the back-buffer slot.
    pub fn back_buffer_mut(&mut self) -> Result<&mut [u8], SdkError> {
        let slot = self.next_slot;
        let shm = self
            .shm
            .as_mut()
            .ok_or_else(|| SdkError::InvalidArgument("pane surface is not configured".into()))?;
        shm.slot_mut(slot)
            .map_err(|e| SdkError::InvalidArgument(e.to_string()))
    }

    pub fn present(&mut self, host: &HostClient, options: PresentOptions) -> Result<u64, SdkError> {
        if self.shm.is_none() || self.generation == 0 {
            return Err(SdkError::InvalidArgument(
                "pane surface is not configured".into(),
            ));
        }
        if self.in_flight_frame.is_some() {
            return Err(SdkError::Protocol {
                code: "ResourceExhausted".into(),
                message: "previous frame has not been acknowledged".into(),
            });
        }
        let slot = self.next_slot;
        let frame_id = self.next_frame_id;
        host.present_pane_frame(self.instance_id, self.generation, slot, frame_id, options)?;
        self.next_frame_id += 1;
        self.in_flight_frame = Some(frame_id);
        self.next_slot ^= 1;
        Ok(frame_id)
    }

    pub async fn present_async(
        &mut self,
        host: &HostClient,
        options: PresentOptions,
    ) -> Result<u64, SdkError> {
        if self.shm.is_none() || self.generation == 0 {
            return Err(SdkError::InvalidArgument(
                "pane surface is not configured".into(),
            ));
        }
        if self.in_flight_frame.is_some() {
            return Err(SdkError::Protocol {
                code: "ResourceExhausted".into(),
                message: "previous frame has not been acknowledged".into(),
            });
        }
        let slot = self.next_slot;
        let frame_id = self.next_frame_id;
        host.present_pane_frame_async(self.instance_id, self.generation, slot, frame_id, options)
            .await?;
        self.next_frame_id += 1;
        self.in_flight_frame = Some(frame_id);
        self.next_slot ^= 1;
        Ok(frame_id)
    }
}

#[cfg(feature = "native")]
impl HostClient {
    pub fn present_ui_tree(
        &self,
        instance_id: Uuid,
        revision: u64,
        tree: &corvid_ui_schema::UiTree,
    ) -> Result<(), SdkError> {
        let body = present_ui_tree_body(instance_id, revision, tree)?;
        self.call_rpc_sync(body, decode_unit)
    }

    pub async fn present_ui_tree_async(
        &self,
        instance_id: Uuid,
        revision: u64,
        tree: &corvid_ui_schema::UiTree,
    ) -> Result<(), SdkError> {
        let body = present_ui_tree_body(instance_id, revision, tree)?;
        self.call_rpc_async(body, decode_unit).await
    }

    pub fn open_plugin_pane(
        &self,
        request: OpenPluginPaneRequest,
    ) -> Result<OpenedPluginPane, SdkError> {
        self.call_rpc_sync(open_plugin_pane_body(request), decode_opened_pane)
    }

    pub async fn open_plugin_pane_async(
        &self,
        request: OpenPluginPaneRequest,
    ) -> Result<OpenedPluginPane, SdkError> {
        self.call_rpc_async(open_plugin_pane_body(request), decode_opened_pane)
            .await
    }

    fn surface_attached_body(instance_id: Uuid, generation: u64) -> Body {
        Body::PaneSurfaceAttached(PaneSurfaceAttached {
            instance_id: instance_id.to_string(),
            generation,
        })
    }

    pub fn ack_surface_attached(&self, instance_id: Uuid, generation: u64) -> Result<(), SdkError> {
        self.call_rpc_sync(
            Self::surface_attached_body(instance_id, generation),
            decode_unit,
        )
    }

    pub async fn ack_surface_attached_async(
        &self,
        instance_id: Uuid,
        generation: u64,
    ) -> Result<(), SdkError> {
        self.call_rpc_async(
            Self::surface_attached_body(instance_id, generation),
            decode_unit,
        )
        .await
    }

    fn present_frame_body(
        instance_id: Uuid,
        generation: u64,
        slot: u32,
        frame_id: u64,
        options: PresentOptions,
    ) -> Body {
        let cursor_shape = match options.cursor_shape {
            PaneCursorShape::Default => WireCursorShape::Default as i32,
            PaneCursorShape::Pointer => WireCursorShape::Pointer as i32,
            PaneCursorShape::Text => WireCursorShape::Text as i32,
            PaneCursorShape::Crosshair => WireCursorShape::Crosshair as i32,
            PaneCursorShape::Move => WireCursorShape::Move as i32,
            PaneCursorShape::EwResize => WireCursorShape::EwResize as i32,
            PaneCursorShape::NsResize => WireCursorShape::NsResize as i32,
            PaneCursorShape::NotAllowed => WireCursorShape::NotAllowed as i32,
        };
        Body::PresentPaneFrame(PresentPaneFrame {
            instance_id: instance_id.to_string(),
            generation,
            slot,
            frame_id,
            dirty_rects: options.dirty_rects.into_iter().map(Into::into).collect(),
            cursor_shape,
            ime_cursor_rect: options.ime_cursor_rect.map(Into::into),
            status_summary: options.status_summary,
        })
    }

    pub fn present_pane_frame(
        &self,
        instance_id: Uuid,
        generation: u64,
        slot: u32,
        frame_id: u64,
        options: PresentOptions,
    ) -> Result<(), SdkError> {
        self.call_rpc_sync(
            Self::present_frame_body(instance_id, generation, slot, frame_id, options),
            decode_unit,
        )
    }

    pub async fn present_pane_frame_async(
        &self,
        instance_id: Uuid,
        generation: u64,
        slot: u32,
        frame_id: u64,
        options: PresentOptions,
    ) -> Result<(), SdkError> {
        self.call_rpc_async(
            Self::present_frame_body(instance_id, generation, slot, frame_id, options),
            decode_unit,
        )
        .await
    }

    pub fn set_pane_clipboard(&self, instance_id: Uuid, text: String) -> Result<(), SdkError> {
        self.call_rpc_sync(
            set_clipboard_body(instance_id, text),
            decode_pane_host_response,
        )
    }

    pub async fn set_pane_clipboard_async(
        &self,
        instance_id: Uuid,
        text: String,
    ) -> Result<(), SdkError> {
        self.call_rpc_async(
            set_clipboard_body(instance_id, text),
            decode_pane_host_response,
        )
        .await
    }

    pub fn update_pane_meta(
        &self,
        instance_id: Uuid,
        title: Option<Option<String>>,
        state_json: Option<Option<String>>,
        status_summary: Option<Option<String>>,
    ) -> Result<(), SdkError> {
        self.call_rpc_sync(
            update_meta_body(instance_id, title, state_json, status_summary),
            decode_pane_host_response,
        )
    }

    pub async fn update_pane_meta_async(
        &self,
        instance_id: Uuid,
        title: Option<Option<String>>,
        state_json: Option<Option<String>>,
        status_summary: Option<Option<String>>,
    ) -> Result<(), SdkError> {
        self.call_rpc_async(
            update_meta_body(instance_id, title, state_json, status_summary),
            decode_pane_host_response,
        )
        .await
    }

    fn set_tab_auto_title_body(instance_id: Uuid, title: Option<String>) -> Body {
        let (title, clear) = match title {
            Some(t) => (Some(t), false),
            None => (None, true),
        };
        Body::PaneHostRequest(PaneHostRequest {
            instance_id: instance_id.to_string(),
            action: Some(WireHostAction::SetTabAutoTitle(PaneSetTabAutoTitle {
                title,
                clear,
            })),
        })
    }

    pub fn set_pane_tab_auto_title(
        &self,
        instance_id: Uuid,
        title: Option<String>,
    ) -> Result<(), SdkError> {
        self.call_rpc_sync(
            Self::set_tab_auto_title_body(instance_id, title),
            decode_pane_host_response,
        )
    }

    pub async fn set_pane_tab_auto_title_async(
        &self,
        instance_id: Uuid,
        title: Option<String>,
    ) -> Result<(), SdkError> {
        self.call_rpc_async(
            Self::set_tab_auto_title_body(instance_id, title),
            decode_pane_host_response,
        )
        .await
    }

    fn arrange_pane_tab_body(instance_id: Uuid, action: PaneTabArrangeAction) -> Body {
        let wire_action = match action {
            PaneTabArrangeAction::FlipAxis => WireTabArrangeAction::FlipAxis,
            PaneTabArrangeAction::SwapPanes => WireTabArrangeAction::SwapPanes,
        };
        Body::PaneHostRequest(PaneHostRequest {
            instance_id: instance_id.to_string(),
            action: Some(WireHostAction::ArrangeTab(PaneArrangeTab {
                action: wire_action as i32,
            })),
        })
    }

    pub fn arrange_pane_tab(
        &self,
        instance_id: Uuid,
        action: PaneTabArrangeAction,
    ) -> Result<(), SdkError> {
        self.call_rpc_sync(
            Self::arrange_pane_tab_body(instance_id, action),
            decode_pane_host_response,
        )
    }

    pub async fn arrange_pane_tab_async(
        &self,
        instance_id: Uuid,
        action: PaneTabArrangeAction,
    ) -> Result<(), SdkError> {
        self.call_rpc_async(
            Self::arrange_pane_tab_body(instance_id, action),
            decode_pane_host_response,
        )
        .await
    }
}

#[cfg(any(feature = "native", feature = "wasm"))]
pub(crate) fn open_plugin_pane_body(request: OpenPluginPaneRequest) -> Body {
    let target = match request.target {
        PaneOpenTarget::NewTab => WireOpenTarget::NewTab as i32,
        PaneOpenTarget::SplitHorizontal => WireOpenTarget::SplitHorizontal as i32,
        PaneOpenTarget::SplitVertical => WireOpenTarget::SplitVertical as i32,
        PaneOpenTarget::ReuseOrSplit => WireOpenTarget::ReuseOrSplit as i32,
    };
    Body::OpenPluginPane(OpenPluginPane {
        view_kind: request.view_kind,
        title: request.title,
        state_json: request.state_json,
        target,
        host_id: request.host_id.map(|id| id.to_string()),
        workspace_id: request.workspace_id.map(|id| id.to_string()),
        focus: request.focus,
        source_pane_id: request.source_pane_id.map(|id| id.to_string()),
        target_plugin_id: request.target_plugin_id,
    })
}

#[cfg(any(feature = "native", feature = "wasm"))]
pub(crate) fn present_ui_tree_body(
    instance_id: Uuid,
    revision: u64,
    tree: &corvid_ui_schema::UiTree,
) -> Result<Body, SdkError> {
    let full_tree_json = tree
        .to_validated_json()
        .map_err(|err| SdkError::InvalidArgument(err.to_string()))?;
    Ok(Body::PresentUiTree(PresentUiTree {
        instance_id: instance_id.to_string(),
        revision,
        update: Some(WireUiTreeUpdate::FullTreeJson(full_tree_json)),
        status_summary: tree.status_summary.clone(),
    }))
}

#[cfg(any(feature = "native", feature = "wasm"))]
pub(crate) fn set_clipboard_body(instance_id: Uuid, text: String) -> Body {
    Body::PaneHostRequest(PaneHostRequest {
        instance_id: instance_id.to_string(),
        action: Some(WireHostAction::SetClipboard(PaneSetClipboard { text })),
    })
}

#[cfg(any(feature = "native", feature = "wasm"))]
pub(crate) fn update_meta_body(
    instance_id: Uuid,
    title: Option<Option<String>>,
    state_json: Option<Option<String>>,
    status_summary: Option<Option<String>>,
) -> Body {
    let (title_val, clear_title) = match title {
        Some(Some(t)) => (Some(t), false),
        Some(None) => (None, true),
        None => (None, false),
    };
    let (state_val, clear_state_json) = match state_json {
        Some(Some(s)) => (Some(s), false),
        Some(None) => (None, true),
        None => (None, false),
    };
    let (summary_val, clear_status_summary) = match status_summary {
        Some(Some(s)) => (Some(s), false),
        Some(None) => (None, true),
        None => (None, false),
    };
    Body::PaneHostRequest(PaneHostRequest {
        instance_id: instance_id.to_string(),
        action: Some(WireHostAction::UpdateMeta(PaneUpdateMeta {
            title: title_val,
            state_json: state_val,
            status_summary: summary_val,
            clear_title,
            clear_state_json,
            clear_status_summary,
        })),
    })
}

#[cfg(any(feature = "native", feature = "wasm"))]
pub(crate) fn decode_opened_pane(body: Body) -> Result<OpenedPluginPane, SdkError> {
    match body {
        Body::PluginPaneOpened(opened) => Ok(OpenedPluginPane {
            pane_id: Uuid::parse_str(&opened.pane_id)
                .map_err(|_| SdkError::InvalidArgument("invalid opened pane_id".into()))?,
            tab_id: Uuid::parse_str(&opened.tab_id)
                .map_err(|_| SdkError::InvalidArgument("invalid opened tab_id".into()))?,
            workspace_id: Uuid::parse_str(&opened.workspace_id)
                .map_err(|_| SdkError::InvalidArgument("invalid opened workspace_id".into()))?,
            host_id: Uuid::parse_str(&opened.host_id)
                .map_err(|_| SdkError::InvalidArgument("invalid opened host_id".into()))?,
        }),
        other => Err(unexpected_reply("PluginPaneOpened", other)),
    }
}

#[cfg(any(feature = "native", feature = "wasm"))]
pub(crate) fn decode_pane_host_response(body: Body) -> Result<(), SdkError> {
    match body {
        Body::PaneHostResponse(_) => Ok(()),
        other => Err(unexpected_reply("PaneHostResponse", other)),
    }
}

#[cfg(any(feature = "native", feature = "wasm"))]
fn theme_from_wire(theme: WireTheme) -> PaneThemePalette {
    PaneThemePalette {
        background_rgb: theme.background_rgb,
        surface_rgb: theme.surface_rgb,
        foreground_rgb: theme.foreground_rgb,
        muted_rgb: theme.muted_rgb,
        accent_rgb: theme.accent_rgb,
        border_rgb: theme.border_rgb,
        dark: theme.dark,
    }
}

#[cfg(any(feature = "native", feature = "wasm"))]
pub(crate) fn decode_pane_host_event(body: Body) -> Option<PaneHostEvent> {
    match body {
        Body::AttachPluginPane(AttachPluginPane {
            instance_id,
            host_id,
            workspace_id,
            tab_id,
            pane_id,
            view_kind,
            title,
            state_json,
            theme,
            width_px,
            height_px,
            scale_factor,
        }) => Some(PaneHostEvent::Attached(PaneAttachInfo {
            instance_id: Uuid::parse_str(&instance_id).ok()?,
            host_id: Uuid::parse_str(&host_id).ok()?,
            workspace_id: Uuid::parse_str(&workspace_id).ok()?,
            tab_id: Uuid::parse_str(&tab_id).ok()?,
            pane_id: Uuid::parse_str(&pane_id).ok()?,
            view_kind,
            title,
            state_json,
            theme: theme.map(theme_from_wire).unwrap_or_default(),
            width_px,
            height_px,
            scale_factor,
        })),
        Body::ConfigurePaneSurface(ConfigurePaneSurface {
            instance_id,
            generation,
            transport,
            width_px,
            height_px,
            scale_factor,
            shm_name,
            stride_bytes,
            slot0_offset,
            slot1_offset,
            total_bytes,
        }) => {
            let transport = match WireTransport::try_from(transport).ok()? {
                WireTransport::ShmDoubleBufferBgra8 => PaneSurfaceTransport::ShmDoubleBufferBgra8,
                WireTransport::DeclarativeUi => PaneSurfaceTransport::DeclarativeUi,
                WireTransport::Unspecified => return None,
            };
            Some(PaneHostEvent::ConfigureSurface(PaneSurfaceConfig {
                instance_id: Uuid::parse_str(&instance_id).ok()?,
                generation,
                transport,
                width_px,
                height_px,
                scale_factor,
                shm_name,
                stride_bytes,
                slot0_offset,
                slot1_offset,
                total_bytes,
            }))
        }
        Body::PaneFrameAck(ack) => Some(PaneHostEvent::FrameAck {
            instance_id: Uuid::parse_str(&ack.instance_id).ok()?,
            generation: ack.generation,
            frame_id: ack.frame_id,
            released_slot: ack.released_slot,
        }),
        Body::DetachPluginPane(detach) => Some(PaneHostEvent::Detached {
            instance_id: Uuid::parse_str(&detach.instance_id).ok()?,
        }),
        Body::UiActionEvent(ev) => {
            let instance_id = Uuid::parse_str(&ev.instance_id).ok()?;
            let action = corvid_ui_schema::UiAction::from_validated_json(&ev.action_json).ok()?;
            Some(PaneHostEvent::UiAction {
                instance_id,
                action,
            })
        }
        Body::PaneInputEvent(input) => {
            let instance_id = Uuid::parse_str(&input.instance_id).ok()?;
            let event = match input.kind? {
                WireInputKind::Pointer(ptr) => {
                    let kind = match WirePointerKind::try_from(ptr.kind).ok()? {
                        WirePointerKind::Move => PanePointerKind::Move,
                        WirePointerKind::Down => PanePointerKind::Down,
                        WirePointerKind::Up => PanePointerKind::Up,
                        WirePointerKind::Leave => PanePointerKind::Leave,
                        WirePointerKind::Unspecified => return None,
                    };
                    let button = match WirePointerButton::try_from(ptr.button).ok()? {
                        WirePointerButton::None => PanePointerButton::None,
                        WirePointerButton::Left => PanePointerButton::Left,
                        WirePointerButton::Right => PanePointerButton::Right,
                        WirePointerButton::Middle => PanePointerButton::Middle,
                    };
                    PaneInput::Pointer {
                        kind,
                        button,
                        x: ptr.x,
                        y: ptr.y,
                        modifiers: PaneModifiers::from_bits(ptr.modifiers),
                        click_count: ptr.click_count,
                    }
                }
                WireInputKind::Scroll(scroll) => PaneInput::Scroll {
                    delta_x: scroll.delta_x,
                    delta_y: scroll.delta_y,
                    x: scroll.x,
                    y: scroll.y,
                    modifiers: PaneModifiers::from_bits(scroll.modifiers),
                    pixel_delta: scroll.pixel_delta,
                },
                WireInputKind::Key(key) => PaneInput::Key {
                    pressed: key.pressed,
                    repeat: key.repeat,
                    key: key.key,
                    text: key.text,
                    modifiers: PaneModifiers::from_bits(key.modifiers),
                },
                WireInputKind::ImePreedit(pre) => PaneInput::ImePreedit {
                    text: pre.text,
                    cursor_start: pre.cursor_start,
                    cursor_end: pre.cursor_end,
                },
                WireInputKind::ImeCommit(commit) => PaneInput::ImeCommit { text: commit.text },
                WireInputKind::ImeCancel(_) => PaneInput::ImeCancel,
                WireInputKind::Focus(focus) => PaneInput::Focus {
                    focused: focus.focused,
                },
                WireInputKind::ClipboardPaste(paste) => {
                    PaneInput::ClipboardPaste { text: paste.text }
                }
                WireInputKind::Resize(resize) => PaneInput::Resize {
                    width_px: resize.width_px,
                    height_px: resize.height_px,
                    scale_factor: resize.scale_factor,
                },
                WireInputKind::Theme(theme) => PaneInput::Theme(theme_from_wire(theme)),
            };
            Some(PaneHostEvent::Input { instance_id, event })
        }
        _ => None,
    }
}
