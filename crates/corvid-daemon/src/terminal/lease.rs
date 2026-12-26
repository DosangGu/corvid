use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use corvid_async::mpsc;
use corvid_core::layout::{Layout, Location};
use corvid_core::{InputRoute, KEY_LEADER};
use corvid_protocol::ProtocolFault;
use uuid::Uuid;

use super::backend::Backend;
use super::handle::{Event, Render, Reply, input_busy, overloaded, stale_route, terminal_fault};
use super::kitty_stream::{PendingImageUpload, SentImageCache, translate_and_clip_placements};
use super::launch::LaunchScope;
use super::screen::ScreenSnapshot;
use super::ui::commands;
use super::ui::composition::CompositionCache;
use super::ui::history_view::{HistoryAction, HistoryView};
use super::ui::keys::{InputMode, KeyCommand, Keymap, TabCommand};
use super::ui::navigation::{self, Mouse, Overlay};
use super::ui::paste::Paste;
use super::ui::status::{self, TuiViewport};
use super::worker::{MAX_ANSI, Running};
use crate::sync::metadata::MetadataUpdates;

pub(super) const FRAME_INTERVAL: Duration = Duration::from_millis(34);
const LEADER_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) struct Flight {
    pub(super) generation: u64,
    pub(super) frame_id: u64,
    pub(super) sent: Instant,
}

pub(super) struct Lease {
    pub(super) naming: Option<super::ui::rename::NameEditor>,
    pub(super) route: InputRoute,
    pub(super) input_sequence: u64,
    pub(super) events: mpsc::Sender<Event>,
    pub(super) render_generation: u64,
    pub(super) previous: Option<LastFrame>,
    pub(super) frame_id: u64,
    pub(super) in_flight: Option<Flight>,
    pub(super) next_frame: Instant,
    pub(super) paste: Option<Paste>,
    pub(super) leader: Option<Instant>,
    pub(super) overlay: Option<Overlay>,
    pub(super) history: Option<HistoryView>,
    pub(super) notice: Option<Notice>,
    pub(super) composition: Option<CompositionCache>,
    pub(super) navigation_dirty: bool,
    pub(super) command_help: bool,
    pub(super) confirm_restart: bool,
    pub(super) host_outdated: bool,
    pub(super) armed: bool,
    pub(super) frozen: bool,
    pub(super) switch_pending: bool,
    pub(super) swallow_release: Option<u8>,
    pub(super) keymap: Keymap,
    pub(super) palette_shortcut_hint: Option<String>,
    pub(super) viewport: TuiViewport,
    pub(super) location: Location,
    pub(super) status: Option<Status>,
    pub(super) sent_images: SentImageCache,
    pub(super) pending_image_upload: Option<PendingImageUpload>,
    pub(super) anim_epoch: Instant,
    pub(super) next_animation_due: Option<Instant>,
}

pub(super) struct Notice {
    pub(super) text: String,
    pub(super) expires: Instant,
}

pub(super) enum LastFrame {
    Naming,
    Terminal(Option<Box<ScreenSnapshot>>),
    Commands(bool),
    History,
    Notice,
    Composition,
}

pub(super) struct Status {
    layout: Arc<Layout>,
    mode: InputMode,
    cols: u16,
    exit_badge: Option<String>,
    exited: bool,
    ansi: String,
}

impl Lease {
    pub(super) fn new(
        route: InputRoute,
        events: mpsc::Sender<Event>,
        armed: bool,
        keymap: Keymap,
        viewport: TuiViewport,
        location: Location,
        palette_shortcut_hint: Option<String>,
    ) -> Self {
        Self {
            route,
            input_sequence: 0,
            events,
            render_generation: route.view_revision,
            previous: None,
            frame_id: 0,
            in_flight: None,
            next_frame: Instant::now(),
            paste: None,
            leader: None,
            overlay: None,
            history: None,
            notice: None,
            composition: keymap.workspace_ui.then(CompositionCache::new),
            navigation_dirty: false,
            command_help: false,
            confirm_restart: false,
            host_outdated: false,
            naming: None,
            armed,
            frozen: false,
            switch_pending: false,
            swallow_release: None,
            keymap,
            palette_shortcut_hint,
            viewport,
            location,
            status: None,
            sent_images: SentImageCache::default(),
            pending_image_upload: None,
            anim_epoch: Instant::now(),
            next_animation_due: None,
        }
    }

    pub(super) fn clipboard_route(&self) -> Option<InputRoute> {
        (self.keymap.clipboard_write && self.armed && !self.frozen && !self.switch_pending)
            .then_some(self.route)
    }

    pub(super) fn notifications_route(&self) -> Option<InputRoute> {
        (self.keymap.terminal_notifications && self.armed && !self.frozen && !self.switch_pending)
            .then_some(self.route)
    }

    pub(super) fn is_command_palette_open(&self) -> bool {
        matches!(
            &self.overlay,
            Some(Overlay::List {
                kind: navigation::ListKind::Commands,
                ..
            })
        )
    }

    pub(super) fn input_mode(&self) -> InputMode {
        if self.leader.is_some()
            || self.overlay.is_some()
            || self.history.is_some()
            || self.command_help
            || self.naming.is_some()
        {
            InputMode::Command
        } else {
            InputMode::Passthrough
        }
    }

    pub(super) fn history_rows(&self) -> usize {
        if let Some(view) = self
            .composition
            .as_ref()
            .and_then(|cache| cache.visible.as_ref())
            && let Some((_, rect)) = view
                .panes
                .iter()
                .find(|(pane, _)| *pane == self.location.pane)
        {
            return usize::from(view.body(*rect).height.max(1));
        }
        usize::from(self.viewport.content().rows.get())
    }

    pub(super) fn set_notice(&mut self, text: impl Into<String>) {
        self.notice = Some(Notice {
            text: text.into(),
            expires: Instant::now() + Duration::from_secs(3),
        });
        self.navigation_dirty = true;
    }

    pub(super) fn check_input(
        &self,
        route: InputRoute,
        sequence: u64,
        terminal: &Running,
    ) -> Reply<()> {
        if route != self.route || sequence <= self.input_sequence || terminal.is_clean_exit() {
            return Err(stale_route());
        }
        if self.paste.is_some() {
            return Err(input_busy());
        }
        Ok(())
    }

    pub(super) fn keys(
        &mut self,
        sequence: u64,
        mut bytes: Vec<u8>,
        queue: &mut Backend,
        layout: Option<&Layout>,
        scope: &LaunchScope,
        exited: bool,
    ) -> Reply<Option<KeyCommand>> {
        if self.notice.take().is_some() {
            self.navigation_dirty = true;
        }
        if self.history.is_some() {
            self.input_sequence = sequence;
            let rows = self.history_rows();
            let action = self.history.as_mut().unwrap().key(&bytes, rows);
            match action {
                HistoryAction::Keep => {
                    self.navigation_dirty = true;
                }
                HistoryAction::Close => {
                    self.history = None;
                    self.navigation_dirty = true;
                }
                HistoryAction::Copy { text, truncated } => {
                    let _ = self.events.try_send(Event::ClipboardWrite {
                        route: self.route,
                        text,
                        user_initiated: true,
                    });
                    if let Some(history) = &mut self.history {
                        history.set_notice(if truncated {
                            "Copied output (older rows omitted)"
                        } else {
                            "Copied command output"
                        });
                    }
                    self.navigation_dirty = true;
                }
            }
            return Ok(None);
        }
        if let Some(layout) = layout {
            self.navigation_dirty |=
                self.input_mode() == InputMode::Command || bytes == [KEY_LEADER];
            if let Some(overlay) = self.overlay.take() {
                self.input_sequence = sequence;
                let route = self.route;
                let workspace = self.location.workspace;
                let mut result = Ok(());
                let plugin_commands = scope.plugin_commands();
                let recent_commands = scope.metadata.recent_commands();
                let (next, command) = if let Some(mouse) = Mouse::parse(&bytes) {
                    overlay.mouse(
                        mouse,
                        self.viewport.outer,
                        self.location,
                        self.keymap,
                        &plugin_commands,
                        &recent_commands,
                        |id| scope.metadata.record_recent_command(id),
                    )
                } else {
                    overlay.key(
                        &bytes,
                        layout,
                        self.location,
                        self.keymap,
                        &plugin_commands,
                        &recent_commands,
                        |id| scope.metadata.record_recent_command(id),
                        |tab, placement| {
                            result = scope
                                .registry
                                .request(move |registry| {
                                    registry.reorder_tab(route.into(), workspace, tab, placement)
                                })
                                .ok_or_else(terminal_fault)
                                .and_then(|result| result.map(|_| ()));
                            result.as_ref().ok().map(|()| scope.metadata.layout())
                        },
                    )
                };
                self.overlay = next;
                return result.map(|()| command);
            }
            if let Some(mouse) = Mouse::parse(&bytes) {
                self.input_sequence = sequence;
                if self
                    .swallow_release
                    .take()
                    .is_some_and(|code| mouse.is_release_of(code))
                {
                    return Ok(None);
                }
                if self.input_mode() == InputMode::Command {
                    return Ok(None);
                }
                // Resolve clicks against the layout the client acknowledged drawing.
                let Some(view) = self
                    .composition
                    .as_ref()
                    .and_then(|cache| cache.visible.as_ref())
                    .filter(|view| !view.tab_mode)
                else {
                    return Ok(None);
                };
                if mouse.y == 0 && view.panes[0].1.y > 0 {
                    let tab = mouse
                        .is_primary()
                        .then(|| {
                            view.tabs
                                .iter()
                                .find(|tab| tab.rect.contains(mouse.x, mouse.y))
                        })
                        .flatten();
                    return Ok(tab.map(|tab| KeyCommand::Tab(TabCommand::Select(tab.id))));
                }
                if let Some((pane, region)) = view
                    .panes
                    .iter()
                    .find(|(_, rect)| rect.contains(mouse.x, mouse.y))
                {
                    let relative = mouse.relative(view.body(*region));
                    if *pane != self.location.pane {
                        return Ok(route_unfocused_pane_mouse(*pane, view.body(*region), mouse));
                    }
                    if let Some(relative) = relative
                        && !exited
                    {
                        let bytes = relative.encode(queue.rendered_wheel_encoding(), false);
                        if !bytes.is_empty() && !queue.keys(bytes) {
                            return Err(overloaded());
                        }
                    }
                }
                return Ok(None);
            }
            self.swallow_release = None;
            let normalized_leader = super::ui::keys::normalize_overlay_key(&bytes);
            if normalized_leader.is_empty() {
                return Ok(None);
            }
            let leader_bytes = normalized_leader.as_ref();
            if self
                .leader
                .is_some_and(|started| started.elapsed() < LEADER_TIMEOUT)
            {
                if leader_bytes == b"?" {
                    self.leader = None;
                    self.input_sequence = sequence;
                    return Ok(Some(KeyCommand::Browse(navigation::Kind::Commands)));
                }
                if let Some(direction) = navigation::direction(leader_bytes) {
                    self.leader = None;
                    self.input_sequence = sequence;
                    return Ok(navigation::neighbor(
                        layout,
                        self.location,
                        self.location.pane,
                        direction,
                    )
                    .map(|pane| KeyCommand::Tab(TabCommand::Pane(pane))));
                }
            }
        }
        if let Some(editor) = &mut self.naming {
            self.input_sequence = sequence;
            return Ok(match editor.key(&bytes) {
                super::ui::rename::Edit::Keep => None,
                super::ui::rename::Edit::Cancel => {
                    self.naming = None;
                    None
                }
                super::ui::rename::Edit::Save(name) => {
                    let tab = editor.tab;
                    self.naming = None;
                    Some(KeyCommand::RenameTab { tab, name })
                }
            });
        }

        if self.confirm_restart {
            self.confirm_restart = false;
            self.notice = None;
            self.input_sequence = sequence;
            if matches!(bytes.as_slice(), b"y" | b"Y") {
                return Ok(Some(KeyCommand::ConfirmRestartPane));
            }
            return Ok(None);
        }

        if self
            .leader
            .is_some_and(|started| started.elapsed() >= LEADER_TIMEOUT)
        {
            self.flush_leader(queue, exited)?;
        }
        if self.command_help || self.leader.is_some() {
            if matches!(bytes.as_slice(), b"\x1b" | b"\x03") {
                self.leader = None;
                self.command_help = false;
                self.input_sequence = sequence;
                return Ok(None);
            }
            if bytes == b"?" {
                self.leader = None;
                self.command_help = true;
                self.input_sequence = sequence;
                return Ok(None);
            }
        }
        if self.command_help {
            self.input_sequence = sequence;
            if let Some(command) = self.keymap.command(&bytes) {
                if queue.paste_pending() {
                    return Err(input_busy());
                }
                self.command_help = false;
                return Ok(Some(command));
            }
            if bytes == [KEY_LEADER] {
                if !exited && !queue.keys(bytes) {
                    return Err(overloaded());
                }
                self.command_help = false;
            }
            return Ok(None);
        }
        if self.leader.take().is_some() {
            if let Some(command) = self.keymap.command(&bytes) {
                if queue.paste_pending() {
                    return Err(input_busy());
                }
                self.input_sequence = sequence;
                return Ok(Some(command));
            }
            if bytes != [KEY_LEADER] {
                bytes.insert(0, KEY_LEADER);
            }
        } else if bytes == [KEY_LEADER] {
            self.leader = Some(Instant::now());
            self.input_sequence = sequence;
            return Ok(None);
        }
        if !exited && !queue.keys(bytes) {
            return Err(overloaded());
        }
        self.input_sequence = sequence;
        Ok(None)
    }

    pub(super) fn flush_leader(&mut self, queue: &mut Backend, exited: bool) -> Reply<()> {
        if self.leader.is_some() {
            self.navigation_dirty = true;
            if !exited && !queue.keys(vec![KEY_LEADER]) {
                return Err(overloaded());
            }
            self.leader = None;
        }
        Ok(())
    }

    pub(super) fn expire_input(&mut self, queue: &mut Backend, exited: bool) -> Reply<()> {
        if self
            .notice
            .as_ref()
            .is_some_and(|notice| Instant::now() >= notice.expires)
        {
            self.notice = None;
            self.navigation_dirty = true;
        }
        if self
            .leader
            .is_some_and(|started| started.elapsed() >= LEADER_TIMEOUT)
        {
            self.flush_leader(queue, exited)?;
        }
        if self.paste.as_ref().is_some_and(Paste::expired)
            && let Some(paste) = self.paste.take()
        {
            self.events
                .try_send(Event::Error {
                    request_id: paste.request_id,
                    fault: ProtocolFault::new("Timeout", "paste expired before completion"),
                })
                .map_err(|_| overloaded())?;
        }
        Ok(())
    }

    pub(super) fn ack(&mut self, generation: u64, frame_id: u64) -> Reply<()> {
        if self
            .in_flight
            .as_ref()
            .is_some_and(|flight| flight.generation == generation && flight.frame_id == frame_id)
        {
            self.in_flight = None;
            if let Some(cache) = &mut self.composition
                && let Some(layout) = cache.pending_layout.take()
            {
                cache.visible = Some(layout);
            }
            Ok(())
        } else if generation < self.render_generation {
            Ok(())
        } else {
            Err(ProtocolFault::new(
                "InvalidMessage",
                "unexpected render acknowledgement",
            ))
        }
    }

    pub(super) fn refresh_status(&mut self, metadata: &MetadataUpdates) -> bool {
        if self.viewport.status_row().is_none() {
            return self.status.take().is_some();
        }
        let display = metadata.display();
        let layout = Arc::clone(&display.layout);
        let exit_badge = super::ui::composition::pane_exit_status(&display, self.location.pane);
        let exited = display.exit_statuses.contains_key(&self.location.pane);
        let cols = self.viewport.outer.cols.get();
        let mode = self.input_mode();
        if self.status.as_ref().is_some_and(|previous| {
            Arc::ptr_eq(&previous.layout, &layout)
                && previous.mode == mode
                && previous.cols == cols
                && previous.exit_badge == exit_badge
                && previous.exited == exited
        }) {
            return false;
        }
        let split = layout
            .workspaces
            .iter()
            .flat_map(|workspace| &workspace.tabs)
            .any(|tab| {
                tab.id == self.location.tab
                    && matches!(tab.root, corvid_core::layout::Node::Split { .. })
            });
        let pane = exit_badge.clone().or_else(|| {
            split
                .then(|| layout.pane_title(self.location, &display.titles))
                .flatten()
        });
        let ansi = status::line(
            &layout,
            self.location,
            cols,
            mode,
            pane.as_deref(),
            self.host_outdated,
            exited,
            self.palette_shortcut_hint.as_deref(),
        );
        let changed = self
            .status
            .as_ref()
            .is_none_or(|previous| previous.ansi != ansi);
        self.status = Some(Status {
            layout,
            mode,
            cols,
            exit_badge,
            exited,
            ansi,
        });
        changed
    }

    pub(super) fn next_deadline(&self, terminal_dirty: bool) -> Option<Instant> {
        if !self.armed || self.frozen {
            return None;
        }
        let mut best: Option<Instant> = None;
        let mut consider = |deadline: Instant| {
            best = Some(best.map_or(deadline, |prev| prev.min(deadline)));
        };
        if (terminal_dirty || self.navigation_dirty) && self.in_flight.is_none() {
            consider(self.next_frame);
        }
        if self.keymap.kitty_graphics
            && let Some(due) = self.next_animation_due
        {
            consider(due);
        }
        if let Some(started) = self.leader {
            consider(started + LEADER_TIMEOUT);
        }
        if let Some(paste) = &self.paste {
            consider(paste.deadline());
        }
        if let Some(notice) = &self.notice {
            consider(notice.expires);
        }
        if !self.frozen
            && let Some(flight) = &self.in_flight
        {
            consider(flight.sent + corvid_protocol::COMMAND_TIMEOUT);
        }
        best
    }

    pub(super) fn render(&mut self, terminal: &mut Running, scope: &LaunchScope) -> Result<()> {
        let now = Instant::now();
        if !self.armed || self.frozen || self.in_flight.is_some() || now < self.next_frame {
            return Ok(());
        }
        terminal.sync_kitty_graphics_policy(self.keymap.kitty_graphics);
        if self.keymap.kitty_graphics && self.next_animation_due.is_some_and(|due| now >= due) {
            let now_ms = now.saturating_duration_since(self.anim_epoch).as_millis() as u64;
            if terminal
                .session
                .tick_kitty_animations(now_ms)
                .ok()
                .flatten()
                .is_some()
            {
                terminal.dirty = true;
            }
        }
        let Some((ansi, painted)) = self.paint(terminal, scope, now)? else {
            return Ok(());
        };

        let mut meta = if matches!(painted, LastFrame::Terminal(_) | LastFrame::Composition) {
            terminal.session.rendered_meta()
        } else {
            corvid_protocol::TerminalFrameMeta {
                mouse_tracking: Some(corvid_protocol::wire::MouseTrackingMode::None),
                ..Default::default()
            }
        };

        let mut pending_images = false;
        if self.keymap.kitty_graphics
            && matches!(painted, LastFrame::Terminal(_) | LastFrame::Composition)
        {
            if matches!(painted, LastFrame::Composition) {
                if self.overlay.is_some()
                    || self.naming.is_some()
                    || self.leader.is_some()
                    || self.notice.is_some()
                    || self.history.is_some()
                {
                    meta.image_placements.clear();
                } else if let Some(body) = self.composition.as_ref().and_then(|c| c.active_body) {
                    translate_and_clip_placements(
                        &mut meta.image_placements,
                        body,
                        self.viewport.cell_width_px,
                        self.viewport.cell_height_px,
                    );
                } else {
                    meta.image_placements.clear();
                }
            }
            let now_ms = now.saturating_duration_since(self.anim_epoch).as_millis() as u64;
            self.next_animation_due = terminal
                .session
                .tick_kitty_animations(now_ms)
                .ok()
                .flatten()
                .map(|delay_ms| now + Duration::from_millis(delay_ms.max(33)));
            let pane_id = self.location.pane.to_string();
            if let Some(mut upload) = self.pending_image_upload.take() {
                let still_needed = upload.terminal_id == terminal.id
                    && upload.pane_id == pane_id
                    && meta.image_placements.iter().any(|placement| {
                        placement.image_id == upload.image_id
                            && placement.image_generation == upload.generation
                    });
                if still_needed {
                    if upload.send_available(self.route, &self.events) {
                        self.sent_images.insert(
                            upload.terminal_id,
                            upload.image_id,
                            upload.generation,
                        );
                    } else {
                        self.pending_image_upload = Some(upload);
                        pending_images = true;
                    }
                }
            }
            for placement in &meta.image_placements {
                if pending_images {
                    break;
                }
                if self.sent_images.touch(
                    terminal.id,
                    placement.image_id,
                    placement.image_generation,
                ) {
                    continue;
                }
                if let Ok(Some(encoded)) = terminal.session.encode_image_png(placement.image_id) {
                    let mut upload = PendingImageUpload {
                        terminal_id: terminal.id,
                        pane_id: pane_id.clone(),
                        image_id: placement.image_id,
                        generation: encoded.generation,
                        width: encoded.width,
                        height: encoded.height,
                        png_bytes: encoded.png_bytes,
                        next_chunk_idx: 0,
                    };
                    if upload.send_available(self.route, &self.events) {
                        self.sent_images.insert(
                            upload.terminal_id,
                            upload.image_id,
                            upload.generation,
                        );
                    } else {
                        self.pending_image_upload = Some(upload);
                        pending_images = true;
                    }
                }
            }
        } else {
            meta.image_placements.clear();
        }
        if !self.keymap.kitty_dnd {
            meta.dnd_accept_mimes.clear();
        }
        meta.tui_overlay_active = self.input_mode() == InputMode::Command;

        anyhow::ensure!(ansi.len() <= MAX_ANSI, "render payload exceeds frame limit");
        let wrapped_rows = match &painted {
            LastFrame::Terminal(Some(snapshot)) => super::backend::sanitize_wrapped_rows(
                snapshot.wrapped_rows(),
                self.viewport.content().rows.get(),
            ),
            LastFrame::Terminal(None) => super::backend::sanitize_wrapped_rows(
                terminal.session.rendered_wrapped_rows(),
                self.viewport.content().rows.get(),
            ),
            LastFrame::Naming
            | LastFrame::Commands(_)
            | LastFrame::History
            | LastFrame::Notice
            | LastFrame::Composition => Vec::new(),
        };
        let frame_id = self.frame_id.checked_add(1).ok_or_else(overloaded)?;
        let render = Render {
            route: self.route,
            generation: self.render_generation,
            frame_id,
            base_frame_id: self.previous.as_ref().map(|_| self.frame_id),
            meta,
            wrapped_rows,
            ansi: ansi.into_bytes(),
        };
        self.events
            .try_send(Event::Render(Box::new(render)))
            .map_err(|_| overloaded())?;
        if !pending_images
            && matches!(
                painted,
                LastFrame::Terminal(_) | LastFrame::Commands(_) | LastFrame::Composition
            )
        {
            terminal.dirty = false;
        }
        self.previous = Some(painted);
        self.frame_id = frame_id;
        self.in_flight = Some(Flight {
            generation: self.render_generation,
            frame_id,
            sent: now,
        });
        self.next_frame = now + FRAME_INTERVAL;
        Ok(())
    }

    pub(super) fn paint(
        &mut self,
        terminal: &mut Running,
        scope: &LaunchScope,
        now: Instant,
    ) -> Result<Option<(String, LastFrame)>> {
        if self.composition.is_some() {
            return self.paint_composition(terminal, scope, now);
        }
        let metadata = &scope.metadata;
        if let Some(editor) = &mut self.naming {
            if !editor.dirty && matches!(self.previous, Some(LastFrame::Naming)) {
                return Ok(None);
            }
            let (mut ansi, _) = terminal.session.render(None, self.viewport.outer, None)?;
            ansi.push_str(&editor.paint(self.viewport.outer));
            return Ok(Some((ansi, LastFrame::Naming)));
        }

        if let Some(history) = &self.history {
            if !self.navigation_dirty && matches!(self.previous, Some(LastFrame::History)) {
                return Ok(None);
            }
            let content = self.viewport.content();
            let rect = corvid_core::navigation::Rect {
                x: 0,
                y: 0,
                width: content.cols.get(),
                height: content.rows.get(),
            };
            self.navigation_dirty = false;
            return Ok(Some((history.paint(rect), LastFrame::History)));
        }
        self.host_outdated = terminal.session.host_outdated();
        let status_changed = self.refresh_status(metadata);
        if self.leader.is_some() || self.command_help {
            if matches!(self.previous, Some(LastFrame::Commands(expanded)) if expanded == self.command_help)
                && !terminal.dirty
                && !status_changed
            {
                return Ok(None);
            }
            let footer = self
                .viewport
                .status_row()
                .zip(self.status.as_ref())
                .map(|(row, status)| (row, status.ansi.as_str()));
            let (mut ansi, _) = terminal.session.render(None, self.viewport.outer, footer)?;
            ansi.push_str(&commands::paint(
                self.viewport.outer,
                self.keymap,
                self.command_help,
            )?);
            return Ok(Some((ansi, LastFrame::Commands(self.command_help))));
        }
        if let Some(notice) = &self.notice {
            if !terminal.dirty
                && !status_changed
                && !self.navigation_dirty
                && matches!(self.previous, Some(LastFrame::Notice))
            {
                return Ok(None);
            }
            let footer = self
                .viewport
                .status_row()
                .zip(self.status.as_ref())
                .map(|(row, status)| (row, status.ansi.as_str()));
            let (mut ansi, _) = terminal.session.render(None, self.viewport.outer, footer)?;
            ansi.push_str(&navigation::paint_lines(
                self.viewport.content(),
                std::slice::from_ref(&notice.text),
            ));
            self.navigation_dirty = false;
            return Ok(Some((ansi, LastFrame::Notice)));
        }
        let previous = match &self.previous {
            Some(LastFrame::Terminal(screen)) => Some(screen),
            _ => None,
        };
        if !terminal.dirty && !status_changed && previous.is_some() {
            return Ok(None);
        }

        let footer = self
            .viewport
            .status_row()
            .zip(self.status.as_ref())
            .filter(|_| status_changed || previous.is_none())
            .map(|(row, status)| (row, status.ansi.as_str()));
        let (ansi, screen) = terminal
            .session
            .render(previous, self.viewport.outer, footer)?;
        Ok(Some((ansi, LastFrame::Terminal(screen))))
    }
}

pub(super) fn encode_mouse_click(
    mouse: Mouse,
    meta: &corvid_protocol::TerminalFrameMeta,
) -> (Vec<u8>, Option<u8>) {
    let x10 = matches!(
        meta.mouse_tracking,
        Some(corvid_protocol::wire::MouseTrackingMode::X10)
    );
    let complete_click = !x10;
    let bytes = mouse.encode(meta.wheel_encoding, complete_click);
    let swallow = (!bytes.is_empty() && complete_click).then_some(mouse.button_code());
    (bytes, swallow)
}

pub(super) fn route_unfocused_pane_mouse(
    pane: Uuid,
    body: corvid_core::navigation::Rect,
    mouse: Mouse,
) -> Option<KeyCommand> {
    let relative = mouse.relative(body)?;
    mouse
        .is_button_press()
        .then_some(KeyCommand::Click(pane, relative))
}

#[cfg(test)]
mod mouse_routing_tests {
    use super::*;

    #[test]
    fn encode_mouse_click_respects_x10_and_sets_swallow_release() {
        let mouse = Mouse::parse(b"\x1b[<2;4;3M").unwrap();
        let mut meta = corvid_protocol::TerminalFrameMeta {
            wheel_encoding: corvid_protocol::wire::WheelEncoding::Sgr,
            mouse_tracking: Some(corvid_protocol::wire::MouseTrackingMode::Button),
            ..Default::default()
        };

        let (bytes, swallow) = encode_mouse_click(mouse, &meta);
        assert_eq!(bytes, b"\x1b[<2;4;3M\x1b[<2;4;3m");
        assert_eq!(swallow, Some(2));

        // Verify the swallow code matches the real release and ignores other buttons.
        assert!(
            Mouse::parse(b"\x1b[<2;4;3m")
                .unwrap()
                .is_release_of(swallow.unwrap())
        );
        assert!(
            !Mouse::parse(b"\x1b[<0;4;3m")
                .unwrap()
                .is_release_of(swallow.unwrap())
        );

        // In X10 mode, only Press is sent and no release is swallowed.
        meta.mouse_tracking = Some(corvid_protocol::wire::MouseTrackingMode::X10);
        let (x10_bytes, x10_swallow) = encode_mouse_click(mouse, &meta);
        assert_eq!(x10_bytes, b"\x1b[<2;4;3M");
        assert_eq!(x10_swallow, None);
    }

    #[test]
    fn route_unfocused_pane_mouse_handles_buttons_modifiers_and_dividers() {
        let pane = Uuid::new_v4();
        // Split pane body starts directly on row y=1; column x=9 is the shared left divider.
        let body = corvid_core::navigation::Rect {
            x: 10,
            y: 1,
            width: 20,
            height: 11,
        };

        // Body clicks: Left, Middle, Right, and Shift/Alt/Ctrl-modified all forward Click.
        for code in [0u8, 1, 2, 4, 8, 16] {
            let mouse = Mouse::parse(format!("\x1b[<{code};15;6M").as_bytes()).unwrap();
            match route_unfocused_pane_mouse(pane, body, mouse) {
                Some(KeyCommand::Click(target, rel)) => {
                    assert_eq!(target, pane);
                    assert_eq!((rel.x, rel.y), (4, 4));
                }
                _ => panic!("expected Click for code {code}"),
            }
        }

        // Wheel on unfocused pane body is ignored.
        let wheel = Mouse::parse(b"\x1b[<64;15;6M").unwrap();
        assert!(route_unfocused_pane_mouse(pane, body, wheel).is_none());

        // Clicks on divider cells outside the pane body are ignored.
        let divider_left = Mouse::parse(b"\x1b[<0;10;6M").unwrap();
        assert!(route_unfocused_pane_mouse(pane, body, divider_left).is_none());
        let divider_bottom = Mouse::parse(b"\x1b[<0;15;13M").unwrap();
        assert!(route_unfocused_pane_mouse(pane, body, divider_bottom).is_none());
    }
}
