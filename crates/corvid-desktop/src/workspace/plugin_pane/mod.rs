use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use corvid_extension_host::{ExtensionServerHandle, HostSurfaceShm};
#[cfg(target_os = "macos")]
use corvid_protocol::wire::PaneImeCommitEvent;
use corvid_protocol::wire::pane_host_request::Action as PaneHostAction;
use corvid_protocol::wire::pane_input_event::Kind as InputKind;
use corvid_protocol::wire::{
    AttachPluginPane, CloseView, ConfigurePaneSurface, PaneCursorShape, PaneFocusEvent,
    PaneFrameAck, PaneHostRequest, PaneInputEvent, PanePixelRect, PanePointerButton,
    PaneResizeEvent, PaneSurfaceTransport, PaneThemePalette, PresentPaneFrame, UpdatePluginPane,
    ViewSelection,
};
use gpui::{
    App, Bounds, ClipboardItem, Context, CursorStyle, Div, FocusHandle, IntoElement, MouseButton,
    Pixels, Point, SharedString, Window, canvas, div, fill, point, prelude::*, px, rgb, size,
};
use uuid::Uuid;

use crate::config::appearance::{Appearance, ThemePalette, ui_px};
use crate::config::shortcuts;
use crate::terminal::session::Session;
use crate::ui::widgets::{button, pill_badge};
use crate::windows::DesktopWindows;

mod input;

use input::{PluginPaneInput, should_clear_marked_on_deactivate};

pub(crate) type LeaderTextHandler = Rc<dyn Fn(&str, &mut Window, &mut App)>;
pub(crate) type SelectPaneHandler = Rc<dyn Fn(&ViewSelection, &mut Window, &mut App)>;
type LastSurfaceBounds = Rc<Cell<Option<(Bounds<Pixels>, f32)>>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PluginSurfaceState {
    Starting,
    Ready,
    MissingPlugin(String),
    PluginDisabled(String),
    Crashed(String),
}

pub struct PluginPaneView {
    instance_id: Uuid,
    focus: FocusHandle,
    windows: DesktopWindows,
    session: Session,
    selection: ViewSelection,
    plugin_id: String,
    view_kind: String,
    title: String,
    state_json: Option<String>,
    status_summary: Option<String>,
    leader_active: bool,
    leader_handler: Option<LeaderTextHandler>,
    select_handler: Option<SelectPaneHandler>,
    marked: String,
    surface_state: PluginSurfaceState,
    attached: bool,
    surface_gen: u64,
    shm: Option<HostSurfaceShm>,
    surface_width_px: u32,
    surface_height_px: u32,
    surface_scale: f32,
    has_frame_for_gen: bool,
    staging_bgra: Vec<u8>,
    rendered_image: Option<Arc<gpui::RenderImage>>,
    evicted_images: Vec<Arc<gpui::RenderImage>>,
    last_bounds: LastSurfaceBounds,
    sync_scheduled: Rc<Cell<bool>>,
    cursor_shape: PaneCursorShape,
    ime_cursor_rect: Option<PanePixelRect>,
    last_sent_theme: Option<PaneThemePalette>,
    last_pointer_inside: bool,
    last_focus_sent: Option<bool>,
    _focus_sub: gpui::Subscription,
    _blur_sub: gpui::Subscription,
}

impl PluginPaneView {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        session: Session,
        selection: ViewSelection,
        plugin_id: String,
        view_kind: String,
        title: String,
        state_json: Option<String>,
        status_summary: Option<String>,
        windows: DesktopWindows,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let instance_id = Uuid::new_v4();
        let focus = cx.focus_handle();
        let weak = cx.entity().downgrade();
        windows.register_plugin_pane_view(instance_id, weak);

        let focus_sub = cx.on_focus(&focus, window, |view, _, cx| {
            view.send_focus_event(true, cx);
        });
        let blur_sub = cx.on_blur(&focus, window, |view, _, cx| {
            view.marked.clear();
            view.send_focus_event(false, cx);
            cx.notify();
        });

        cx.on_release(|view, cx| {
            for img in view.evicted_images.drain(..) {
                cx.drop_image(img, None);
            }
            if let Some(img) = view.rendered_image.take() {
                cx.drop_image(img, None);
            }
            view.detach_and_cleanup();
        })
        .detach();

        let mut view = Self {
            instance_id,
            focus,
            windows,
            session,
            selection,
            plugin_id,
            view_kind,
            title,
            state_json,
            status_summary,
            leader_active: false,
            leader_handler: None,
            select_handler: None,
            marked: String::new(),
            surface_state: PluginSurfaceState::Starting,
            attached: false,
            surface_gen: 0,
            shm: None,
            surface_width_px: 0,
            surface_height_px: 0,
            surface_scale: 1.0,
            has_frame_for_gen: false,
            staging_bgra: Vec::new(),
            rendered_image: None,
            evicted_images: Vec::new(),
            last_bounds: Rc::new(Cell::new(None)),
            sync_scheduled: Rc::new(Cell::new(false)),
            cursor_shape: PaneCursorShape::Default,
            ime_cursor_rect: None,
            last_sent_theme: None,
            last_pointer_inside: false,
            last_focus_sent: None,
            _focus_sub: focus_sub,
            _blur_sub: blur_sub,
        };
        view.ensure_started(cx);
        view
    }

    pub(crate) fn instance_id(&self) -> Uuid {
        self.instance_id
    }

    pub(crate) fn plugin_id(&self) -> &str {
        &self.plugin_id
    }

    pub(crate) fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    pub(crate) fn has_marked_text(&self) -> bool {
        !self.marked.is_empty()
    }

    pub(crate) fn complete_ime_composition(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.marked.is_empty() {
            return;
        }
        let text = std::mem::take(&mut self.marked);
        #[cfg(target_os = "macos")]
        {
            if !text.is_empty() {
                self.send_input(InputKind::ImeCommit(PaneImeCommitEvent { text }));
            }
            cx.notify();
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = text;
            cx.notify();
        }
        shortcuts::complete_ime_composition(window, cx);
    }

    pub(crate) fn set_leader_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.leader_active == active {
            return;
        }
        self.leader_active = active;
        if active && should_clear_marked_on_deactivate(&self.marked) {
            self.marked.clear();
        }
        cx.notify();
    }

    pub(crate) fn set_leader_handler(&mut self, handler: LeaderTextHandler) {
        self.leader_handler = Some(handler);
    }

    pub(crate) fn set_select_handler(&mut self, handler: SelectPaneHandler) {
        self.select_handler = Some(handler);
    }

    pub(crate) fn sync_metadata(
        &mut self,
        title: String,
        state_json: Option<String>,
        status_summary: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let mut changed = false;
        let state_changed = self.state_json != state_json;
        if self.title != title {
            self.title = title;
            changed = true;
        }
        if state_changed {
            self.state_json = state_json;
            changed = true;
        }
        if self.status_summary != status_summary {
            self.status_summary = status_summary;
            changed = true;
        }
        if state_changed
            && self.attached
            && let Some(handle) = self.extension_handle()
        {
            let ui = self.session.ui();
            let host_id = ui.host_id.unwrap_or_else(|| Uuid::nil().to_string());
            let palette = map_theme_palette(cx.global::<Appearance>().palette());
            let attach_req = AttachPluginPane {
                instance_id: self.instance_id.to_string(),
                host_id,
                workspace_id: self.selection.workspace_id.clone(),
                tab_id: self.selection.tab_id.clone(),
                pane_id: self.selection.pane_id.clone(),
                view_kind: self.view_kind.clone(),
                title: (!self.title.is_empty()).then(|| self.title.clone()),
                state_json: self.state_json.clone(),
                theme: Some(palette),
                width_px: self.surface_width_px.max(1),
                height_px: self.surface_height_px.max(1),
                scale_factor: self.surface_scale,
            };
            let _ = handle.reattach_plugin_pane_state(&self.plugin_id, attach_req);
        }
        if changed {
            cx.notify();
        }
    }

    pub(crate) fn detach_and_cleanup(&mut self) {
        self.windows.unregister_plugin_pane_view(self.instance_id);
        if self.attached
            && let Some(handle) = self.windows.extension_handle()
        {
            handle.detach_plugin_pane(&self.plugin_id, self.instance_id);
        }
        self.attached = false;
        self.shm = None;
    }

    fn extension_handle(&self) -> Option<ExtensionServerHandle> {
        self.windows.extension_handle()
    }

    fn ensure_started(&mut self, cx: &mut App) {
        let snapshot = self.windows.plugin_snapshot();
        let plugin = snapshot
            .registry
            .plugins()
            .iter()
            .find(|p| p.manifest.id == self.plugin_id);
        let Some(plugin) = plugin else {
            self.surface_state = PluginSurfaceState::MissingPlugin(format!(
                "Plugin '{}' is not installed.",
                self.plugin_id
            ));
            return;
        };
        if !plugin
            .manifest
            .permissions
            .contains(&corvid_extension_host::PluginPermission::UiPane)
            || !plugin
                .manifest
                .contributions
                .panes
                .iter()
                .any(|p| p.view_kind == self.view_kind)
        {
            self.surface_state = PluginSurfaceState::MissingPlugin(format!(
                "Plugin '{}' does not provide view kind '{}'.",
                self.plugin_id, self.view_kind
            ));
            return;
        }
        if !snapshot.registry.is_enabled(&self.plugin_id) {
            self.surface_state = PluginSurfaceState::PluginDisabled(format!(
                "Plugin '{}' is disabled.",
                self.plugin_id
            ));
            return;
        }
        match self.windows.ensure_pane_plugin_running(&self.plugin_id, cx) {
            Ok(()) => {
                if !matches!(self.surface_state, PluginSurfaceState::Ready) {
                    self.surface_state = PluginSurfaceState::Starting;
                }
                self.try_sync_surface(cx);
            }
            Err(error) => {
                self.surface_state = PluginSurfaceState::Crashed(format!("{error:#}"));
            }
        }
    }

    fn send_input(&self, kind: InputKind) {
        if !self.attached {
            return;
        }
        let Some(handle) = self.extension_handle() else {
            return;
        };
        let _ = handle.send_pane_input(
            &self.plugin_id,
            PaneInputEvent {
                instance_id: self.instance_id.to_string(),
                kind: Some(kind),
            },
        );
    }

    fn send_focus_event(&mut self, focused: bool, cx: &App) {
        if self.last_focus_sent == Some(focused) {
            return;
        }
        self.last_focus_sent = Some(focused);
        if focused {
            self.try_sync_surface(cx);
        }
        self.send_input(InputKind::Focus(PaneFocusEvent { focused }));
    }

    fn try_sync_surface(&mut self, cx: &App) {
        if matches!(
            self.surface_state,
            PluginSurfaceState::MissingPlugin(_) | PluginSurfaceState::PluginDisabled(_)
        ) {
            return;
        }
        let Some((bounds, scale_factor)) = self.last_bounds.get() else {
            return;
        };
        let (width_px, height_px) = surface_pixel_dimensions(bounds, scale_factor);
        if width_px == 0 || height_px == 0 {
            return;
        }
        let palette = map_theme_palette(cx.global::<Appearance>().palette());
        let Some(handle) = self.extension_handle() else {
            return;
        };
        let ui = self.session.ui();
        if !ui.connected {
            return;
        }
        let host_id = ui.host_id.unwrap_or_else(|| Uuid::nil().to_string());

        if !self.attached {
            let attach_req = AttachPluginPane {
                instance_id: self.instance_id.to_string(),
                host_id,
                workspace_id: self.selection.workspace_id.clone(),
                tab_id: self.selection.tab_id.clone(),
                pane_id: self.selection.pane_id.clone(),
                view_kind: self.view_kind.clone(),
                title: (!self.title.is_empty()).then(|| self.title.clone()),
                state_json: self.state_json.clone(),
                theme: Some(palette),
                width_px,
                height_px,
                scale_factor,
            };
            match handle.attach_plugin_pane(&self.plugin_id, attach_req) {
                Ok(()) => {
                    self.attached = true;
                    self.last_sent_theme = Some(palette);
                    self.last_focus_sent = None;
                }
                Err(fault) if fault.code == "PluginUnavailable" => {
                    self.surface_state = PluginSurfaceState::Starting;
                    return;
                }
                Err(fault) => {
                    self.surface_state = PluginSurfaceState::Crashed(fault.message);
                    return;
                }
            }
        }

        if self.last_sent_theme != Some(palette) {
            self.last_sent_theme = Some(palette);
            self.send_input(InputKind::Theme(palette));
        }

        let size_changed = self.shm.is_none()
            || self.surface_width_px != width_px
            || self.surface_height_px != height_px
            || (self.surface_scale - scale_factor).abs() > 0.01;
        if !size_changed {
            return;
        }

        let shm = match HostSurfaceShm::create(width_px, height_px) {
            Ok(shm) => shm,
            Err(error) => {
                self.surface_state = PluginSurfaceState::Crashed(format!(
                    "Failed to allocate surface memory: {error:#}"
                ));
                return;
            }
        };
        let layout = shm.layout();
        let next_gen = self.surface_gen.saturating_add(1);
        let cfg = ConfigurePaneSurface {
            instance_id: self.instance_id.to_string(),
            generation: next_gen,
            transport: PaneSurfaceTransport::ShmDoubleBufferBgra8 as i32,
            width_px,
            height_px,
            scale_factor,
            shm_name: shm.shm_name().to_owned(),
            stride_bytes: layout.stride_bytes,
            slot0_offset: layout.slot0_offset,
            slot1_offset: layout.slot1_offset,
            total_bytes: u64::try_from(layout.total_bytes).unwrap_or(u64::MAX),
        };
        match handle.configure_pane_surface(&self.plugin_id, cfg) {
            Ok(()) => {
                self.surface_gen = next_gen;
                self.shm = Some(shm);
                self.surface_width_px = width_px;
                self.surface_height_px = height_px;
                self.surface_scale = scale_factor;
                self.has_frame_for_gen = false;
                self.staging_bgra.resize(layout.slot_bytes, 0);
                self.staging_bgra.fill(0);
                self.send_input(InputKind::Resize(PaneResizeEvent {
                    width_px,
                    height_px,
                    scale_factor,
                }));
            }
            Err(fault) if fault.code == "PluginUnavailable" => {
                self.attached = false;
                self.surface_state = PluginSurfaceState::Starting;
            }
            Err(fault) => {
                self.attached = false;
                self.surface_state = PluginSurfaceState::Crashed(fault.message);
            }
        }
    }

    pub(crate) fn on_plugin_connected(&mut self, cx: &mut Context<Self>) {
        self.attached = false;
        self.shm = None;
        self.surface_state = PluginSurfaceState::Starting;
        self.try_sync_surface(cx);
        cx.notify();
    }

    pub(crate) fn on_plugin_disconnected(&mut self, cx: &mut Context<Self>) {
        self.attached = false;
        self.shm = None;
        self.surface_state = PluginSurfaceState::Crashed("Plugin process disconnected.".to_owned());
        cx.notify();
    }

    pub(crate) fn on_surface_attached(&mut self, generation: u64) {
        if generation == self.surface_gen
            && let Some(shm) = &mut self.shm
        {
            shm.unlink_name();
        }
    }

    pub(crate) fn on_frame_presented(&mut self, frame: PresentPaneFrame, cx: &mut Context<Self>) {
        if frame.generation == self.surface_gen
            && let Some(shm) = &self.shm
        {
            let read_result = if !self.has_frame_for_gen || frame.dirty_rects.is_empty() {
                shm.read_slot(frame.slot, &mut self.staging_bgra)
            } else {
                shm.read_dirty_rects(frame.slot, &frame.dirty_rects, &mut self.staging_bgra)
            };
            match read_result {
                Ok(()) => {
                    self.has_frame_for_gen = true;
                    if let Some(image) = bgra_surface_to_render_image(
                        self.surface_width_px,
                        self.surface_height_px,
                        &self.staging_bgra,
                    ) && let Some(prev) = self.rendered_image.replace(image)
                    {
                        self.evicted_images.push(prev);
                    }
                    self.surface_state = PluginSurfaceState::Ready;
                    self.cursor_shape =
                        PaneCursorShape::try_from(frame.cursor_shape).unwrap_or_default();
                    self.ime_cursor_rect = frame.ime_cursor_rect;
                    if let Some(summary) = frame.status_summary {
                        let next_summary = (!summary.is_empty()).then_some(summary);
                        if self.status_summary != next_summary {
                            let clear = next_summary.is_none();
                            self.status_summary = next_summary.clone();
                            if self.session.ui().can_close() {
                                self.session.update_plugin_pane(UpdatePluginPane {
                                    expected_view_revision: None,
                                    location: Some(self.selection.clone()),
                                    title: None,
                                    state_json: None,
                                    clear_title: false,
                                    clear_state_json: false,
                                    status_summary: next_summary,
                                    clear_status_summary: clear,
                                });
                            }
                        }
                    }
                }
                Err(error) => {
                    self.surface_state =
                        PluginSurfaceState::Crashed(format!("Frame read failed: {error:#}"));
                }
            }
        }
        if let Some(handle) = self.extension_handle() {
            handle.ack_pane_frame(
                &self.plugin_id,
                PaneFrameAck {
                    instance_id: self.instance_id.to_string(),
                    generation: frame.generation,
                    frame_id: frame.frame_id,
                    released_slot: frame.slot,
                },
            );
        }
        cx.notify();
    }

    pub(crate) fn on_host_action(
        &mut self,
        request: PaneHostRequest,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        match request.action {
            Some(PaneHostAction::SetClipboard(clip)) => {
                let allowed = window.is_some_and(|w| {
                    w.is_window_active() && self.focus.is_focused(w) && self.is_selected_pane()
                });
                if allowed {
                    cx.write_to_clipboard(ClipboardItem::new_string(clip.text));
                }
            }
            Some(PaneHostAction::UpdateMeta(meta)) => {
                if meta.clear_title {
                    self.title = self.view_kind.clone();
                } else if let Some(title) = &meta.title {
                    self.title = title.clone();
                }
                if meta.clear_state_json {
                    self.state_json = None;
                } else if let Some(state_json) = &meta.state_json {
                    self.state_json = Some(state_json.clone());
                }
                if meta.clear_status_summary {
                    self.status_summary = None;
                } else if let Some(summary) = &meta.status_summary {
                    self.status_summary = (!summary.is_empty()).then(|| summary.clone());
                }
                self.session.update_plugin_pane(UpdatePluginPane {
                    expected_view_revision: None,
                    location: Some(self.selection.clone()),
                    title: meta.title,
                    state_json: meta.state_json,
                    clear_title: meta.clear_title,
                    clear_state_json: meta.clear_state_json,
                    status_summary: meta.status_summary,
                    clear_status_summary: meta.clear_status_summary,
                });
                cx.notify();
            }
            Some(PaneHostAction::SetTabAutoTitle(auto_title)) => {
                self.session
                    .set_tab_auto_title(corvid_protocol::wire::SetTabAutoTitle {
                        expected_view_revision: None,
                        location: Some(self.selection.clone()),
                        title: auto_title.title,
                        clear: auto_title.clear,
                    });
                cx.notify();
            }
            Some(PaneHostAction::ArrangeTab(arrange)) => {
                use corvid_protocol::wire::rearrange_tab_panes::Operation;
                use corvid_protocol::wire::{
                    FlipSplitAxis, PaneTabArrangeAction, RearrangeTabPanes, SwapTabPanes,
                };
                let operation = match PaneTabArrangeAction::try_from(arrange.action) {
                    Ok(PaneTabArrangeAction::FlipAxis) => {
                        Some(Operation::FlipSplitAxis(FlipSplitAxis {
                            pane_id: self.selection.pane_id.clone(),
                        }))
                    }
                    Ok(PaneTabArrangeAction::SwapPanes) => self
                        .session
                        .ui()
                        .inventory
                        .as_deref()
                        .and_then(|inv| {
                            crate::workspace::layout::find_swap_partner_pane(
                                inv,
                                &self.selection.workspace_id,
                                &self.selection.tab_id,
                                &self.selection.pane_id,
                            )
                        })
                        .map(|partner| {
                            Operation::SwapPanes(SwapTabPanes {
                                pane_a_id: self.selection.pane_id.clone(),
                                pane_b_id: partner,
                            })
                        }),
                    _ => None,
                };
                if let Some(op) = operation {
                    self.session.rearrange_tab_panes(RearrangeTabPanes {
                        expected_view_revision: None,
                        workspace_id: self.selection.workspace_id.clone(),
                        tab_id: self.selection.tab_id.clone(),
                        operation: Some(op),
                    });
                    cx.notify();
                }
            }
            None => {}
        }
    }

    fn is_selected_pane(&self) -> bool {
        self.session.ui().selected.as_ref() == Some(&self.selection)
    }

    fn retry_start(&mut self, cx: &mut Context<Self>) {
        self.attached = false;
        self.shm = None;
        self.surface_state = PluginSurfaceState::Starting;
        self.ensure_started(cx);
        cx.notify();
    }

    fn render_placeholder(&self, theme: ThemePalette, cx: &mut Context<Self>) -> Div {
        let (badge, heading, detail, show_retry, show_open_plugins) = match &self.surface_state {
            PluginSurfaceState::Starting => (
                "Starting plugin pane",
                self.title.clone(),
                format!("Launching {} ({})…", self.plugin_id, self.view_kind),
                true,
                false,
            ),
            PluginSurfaceState::MissingPlugin(msg) => (
                "Plugin unavailable",
                self.title.clone(),
                msg.clone(),
                false,
                true,
            ),
            PluginSurfaceState::PluginDisabled(msg) => (
                "Plugin disabled",
                self.title.clone(),
                msg.clone(),
                false,
                true,
            ),
            PluginSurfaceState::Crashed(msg) => (
                "Plugin pane stopped",
                self.title.clone(),
                msg.clone(),
                true,
                true,
            ),
            PluginSurfaceState::Ready => (
                "Waiting for frame",
                self.title.clone(),
                format!("{} · {}", self.plugin_id, self.view_kind),
                false,
                false,
            ),
        };
        let selection = self.selection.clone();
        let can_close = self.session.ui().can_close();
        div()
            .flex()
            .flex_col()
            .flex_1()
            .items_center()
            .justify_center()
            .gap(ui_px(10.))
            .p(ui_px(20.))
            .bg(rgb(theme.background))
            .child(pill_badge(badge, theme.active_surface, theme.muted))
            .child(
                div()
                    .text_size(ui_px(17.))
                    .text_color(rgb(theme.text))
                    .child(heading),
            )
            .child(
                div()
                    .max_w(ui_px(460.))
                    .text_center()
                    .text_size(ui_px(12.))
                    .text_color(rgb(theme.muted))
                    .child(detail),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(ui_px(8.))
                    .when(show_retry, |row| {
                        row.child(
                            button(
                                SharedString::from(format!("retry-plugin-{}", self.pane_id())),
                                "Retry",
                                true,
                                theme,
                            )
                            .on_click(cx.listener(|view, _, _, cx| {
                                view.retry_start(cx);
                            })),
                        )
                    })
                    .when(show_open_plugins, |row| {
                        row.child(
                            button(
                                SharedString::from(format!("open-plugins-{}", self.pane_id())),
                                "Open Plugins",
                                false,
                                theme,
                            )
                            .on_click(cx.listener(|view, _, _, cx| {
                                let windows = view.windows.clone();
                                cx.defer(move |cx| {
                                    let _ = windows.open_plugins(None, cx);
                                });
                            })),
                        )
                    })
                    .when(can_close, |row| {
                        let session = self.session.clone();
                        row.child(
                            button(
                                SharedString::from(format!("close-plugin-{}", self.pane_id())),
                                "Close Pane",
                                false,
                                theme,
                            )
                            .on_click(move |_, _, _| {
                                let revision = session.view_revision();
                                session.close(CloseView {
                                    expected_view_revision: Some(revision),
                                    workspace_id: selection.workspace_id.clone(),
                                    tab_id: Some(selection.tab_id.clone()),
                                    pane_id: Some(selection.pane_id.clone()),
                                });
                            }),
                        )
                    }),
            )
    }

    fn pane_id(&self) -> &str {
        &self.selection.pane_id
    }
}

impl Render for PluginPaneView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        for image in self.evicted_images.drain(..) {
            let _ = window.drop_image(image);
        }

        let theme = cx.global::<Appearance>().palette();
        let view = cx.entity();
        let focus = self.focus.clone();
        let rendered_image = self.rendered_image.clone();
        let configured = (
            self.attached,
            self.shm.is_some(),
            self.surface_width_px,
            self.surface_height_px,
            self.surface_scale,
            self.last_sent_theme,
        );
        let current_theme = map_theme_palette(theme);
        let last_bounds = Rc::clone(&self.last_bounds);
        let sync_scheduled = Rc::clone(&self.sync_scheduled);

        let surface = canvas(
            move |bounds, window, cx| {
                let scale = window.scale_factor().max(0.5);
                last_bounds.set(Some((bounds, scale)));
                let (w_px, h_px) = surface_pixel_dimensions(bounds, scale);
                let (attached, has_shm, cur_w, cur_h, cur_scale, cur_theme) = configured;
                let needs_sync = w_px > 0
                    && h_px > 0
                    && (!attached
                        || !has_shm
                        || cur_w != w_px
                        || cur_h != h_px
                        || (cur_scale - scale).abs() > 0.01
                        || cur_theme != Some(current_theme));
                if needs_sync && !sync_scheduled.get() {
                    sync_scheduled.set(true);
                    let view_for_sync = view.clone();
                    let sync_flag = Rc::clone(&sync_scheduled);
                    cx.defer(move |cx| {
                        sync_flag.set(false);
                        view_for_sync.update(cx, |this, cx| {
                            this.try_sync_surface(cx);
                        });
                    });
                }
                (view, rendered_image)
            },
            move |bounds, (view, rendered_image), window, cx| {
                window.handle_input(&focus, PluginPaneInput::new(view.downgrade()), cx);
                if let Some(image) = rendered_image {
                    let _ = window.paint_image(
                        bounds,
                        bounds,
                        gpui::Corners::default(),
                        image,
                        0,
                        false,
                    );
                } else {
                    window.paint_quad(fill(bounds, rgb(theme.background)));
                }
            },
        )
        .size_full();

        let show_surface = self.rendered_image.is_some()
            && matches!(self.surface_state, PluginSurfaceState::Ready);
        let cursor = pointer_cursor_style(self.cursor_shape);

        let root = div()
            .id(SharedString::from(format!(
                "plugin-pane-{}",
                self.pane_id()
            )))
            .size_full()
            .flex()
            .flex_col()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(rgb(theme.background))
            .cursor(cursor)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .on_key_up(cx.listener(Self::key_up))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|view, event, window, cx| {
                    view.mouse_down(MouseButton::Left, event, window, cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(|view, event, window, cx| {
                    view.mouse_down(MouseButton::Middle, event, window, cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|view, event, window, cx| {
                    view.mouse_down(MouseButton::Right, event, window, cx);
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|view, event, window, cx| {
                    view.mouse_up(MouseButton::Left, event, window, cx);
                }),
            )
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(|view, event, window, cx| {
                    view.mouse_up(MouseButton::Middle, event, window, cx);
                }),
            )
            .on_mouse_up(
                MouseButton::Right,
                cx.listener(|view, event, window, cx| {
                    view.mouse_up(MouseButton::Right, event, window, cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|view, event, window, cx| {
                    view.mouse_up(MouseButton::Left, event, window, cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Middle,
                cx.listener(|view, event, window, cx| {
                    view.mouse_up(MouseButton::Middle, event, window, cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Right,
                cx.listener(|view, event, window, cx| {
                    view.mouse_up(MouseButton::Right, event, window, cx);
                }),
            )
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_hover(cx.listener(Self::hover_changed))
            .on_scroll(cx.listener(Self::scroll_wheel));

        #[cfg(target_os = "macos")]
        let root = root.when(self.marked.is_empty(), |this| {
            this.on_action(
                cx.listener(|view, _: &crate::platform::macos::Paste, _, cx| {
                    view.paste_from_clipboard(cx);
                }),
            )
        });

        root.child(
            div()
                .relative()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .child(surface)
                .when(!show_surface, |container| {
                    container.child(
                        div()
                            .absolute()
                            .inset_0()
                            .flex()
                            .flex_col()
                            .child(self.render_placeholder(theme, cx)),
                    )
                }),
        )
    }
}

pub(crate) fn map_theme_palette(palette: ThemePalette) -> PaneThemePalette {
    PaneThemePalette {
        background_rgb: palette.background,
        surface_rgb: palette.panel,
        foreground_rgb: palette.text,
        muted_rgb: palette.muted,
        accent_rgb: palette.accent,
        border_rgb: palette.border,
        dark: corvid_protocol::terminal_colors_is_dark_rgb(palette.background),
    }
}

pub(crate) fn surface_pixel_dimensions(bounds: Bounds<Pixels>, scale_factor: f32) -> (u32, u32) {
    let w = (f32::from(bounds.size.width) * scale_factor)
        .round()
        .max(0.0);
    let h = (f32::from(bounds.size.height) * scale_factor)
        .round()
        .max(0.0);
    let w = (w as u32).min(corvid_protocol::MAX_PLUGIN_PANE_SURFACE_DIM);
    let h = (h as u32).min(corvid_protocol::MAX_PLUGIN_PANE_SURFACE_DIM);
    (w, h)
}

pub(crate) fn bgra_surface_to_render_image(
    width_px: u32,
    height_px: u32,
    bgra: &[u8],
) -> Option<Arc<gpui::RenderImage>> {
    if !corvid_protocol::valid_surface_dimensions(width_px, height_px) {
        return None;
    }
    let expected = usize::try_from(width_px)
        .ok()?
        .checked_mul(usize::try_from(height_px).ok()?)?
        .checked_mul(4)?;
    if bgra.len() != expected {
        return None;
    }
    let img = image::RgbaImage::from_raw(width_px, height_px, bgra.to_vec())?;
    Some(Arc::new(gpui::RenderImage::new(vec![image::Frame::new(
        img,
    )])))
}

pub(crate) fn ime_cursor_bounds(
    rect: Option<PanePixelRect>,
    bounds: Bounds<Pixels>,
    scale_factor: f32,
) -> Bounds<Pixels> {
    let scale = scale_factor.max(0.5);
    let Some(rect) = rect else {
        return Bounds::new(bounds.origin, size(px(1.), px(18.)));
    };
    let origin = bounds.origin + point(px(rect.x as f32 / scale), px(rect.y as f32 / scale));
    let w = px((rect.width as f32 / scale).max(1.0));
    let h = px((rect.height as f32 / scale).max(12.0));
    Bounds::new(origin, size(w, h))
}

fn pointer_cursor_style(shape: PaneCursorShape) -> CursorStyle {
    match shape {
        PaneCursorShape::Default => CursorStyle::Arrow,
        PaneCursorShape::Pointer => CursorStyle::PointingHand,
        PaneCursorShape::Text => CursorStyle::IBeam,
        PaneCursorShape::Crosshair => CursorStyle::Crosshair,
        PaneCursorShape::Move => CursorStyle::ClosedHand,
        PaneCursorShape::EwResize => CursorStyle::ResizeLeftRight,
        PaneCursorShape::NsResize => CursorStyle::ResizeUpDown,
        PaneCursorShape::NotAllowed => CursorStyle::OperationNotAllowed,
    }
}

fn pointer_button(button: MouseButton) -> PanePointerButton {
    match button {
        MouseButton::Left => PanePointerButton::Left,
        MouseButton::Right => PanePointerButton::Right,
        MouseButton::Middle => PanePointerButton::Middle,
        _ => PanePointerButton::None,
    }
}

fn local_pointer_coords(bounds: Bounds<Pixels>, position: Point<Pixels>, scale: f32) -> (f32, f32) {
    let scale = scale.max(0.5);
    let x = ((f32::from(position.x - bounds.origin.x)) * scale).max(0.0);
    let y = ((f32::from(position.y - bounds.origin.y)) * scale).max(0.0);
    (x, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_surface_builds_render_image_and_validates_size() {
        let img = bgra_surface_to_render_image(2, 2, &[10u8; 16]).expect("valid 2x2 BGRA8");
        assert_eq!(img.size(0).width.0, 2);
        assert_eq!(img.size(0).height.0, 2);

        assert!(bgra_surface_to_render_image(0, 2, &[]).is_none());
        assert!(bgra_surface_to_render_image(2, 2, &[0u8; 12]).is_none());
    }

    #[test]
    fn ime_cursor_bounds_scales_physical_pixels_and_falls_back() {
        let bounds = Bounds::new(point(px(100.), px(50.)), size(px(400.), px(300.)));
        let scaled = ime_cursor_bounds(
            Some(PanePixelRect {
                x: 40,
                y: 80,
                width: 4,
                height: 36,
            }),
            bounds,
            2.0,
        );
        assert_eq!(scaled.origin, point(px(120.), px(90.)));
        assert_eq!(scaled.size.width, px(2.));
        assert_eq!(scaled.size.height, px(18.));

        let fallback = ime_cursor_bounds(None, bounds, 2.0);
        assert_eq!(fallback.origin, bounds.origin);
    }

    #[test]
    fn map_theme_palette_preserves_colors_and_dark_flag() {
        let mapped =
            map_theme_palette(crate::config::appearance::UiTheme::NeutralObsidian.palette());
        assert!(mapped.dark);
        assert_ne!(mapped.background_rgb, mapped.foreground_rgb);
    }
}
