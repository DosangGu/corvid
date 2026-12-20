use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::Result;
use corvid_async::watch;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    PanePreviewFrame, Pong, RenderHeader, SetPreviewTab, Viewport as WireViewport,
};
use corvid_protocol::{COMMAND_TIMEOUT, ProtocolFault, RenderFrame};
use uuid::Uuid;

use super::wire_decode::{parse_id, require_view};
use crate::runtime::executor::time::{sleep_until, timeout};
use crate::runtime::platform;
use crate::terminal::{Render, TerminalHandle};

const PANE_PUSH_INTERVAL: Duration = Duration::from_millis(60);

struct WatchedPane {
    handle: TerminalHandle,
    version_rx: watch::Receiver<u64>,
    sent_version: Option<u64>,
    last_sent: Option<Instant>,
}

#[derive(Default)]
pub(super) struct PaneStream {
    watched: HashMap<Uuid, WatchedPane>,
}

impl PaneStream {
    pub(super) fn sync(&mut self, handles: Vec<(Uuid, TerminalHandle)>) {
        self.watched
            .retain(|pane, _| handles.iter().any(|(id, _)| id == pane));
        for (pane, handle) in handles {
            self.watched.entry(pane).or_insert_with(|| WatchedPane {
                version_rx: handle.screen_version(),
                handle,
                sent_version: None,
                last_sent: None,
            });
        }
    }

    pub(super) async fn next_ready(&mut self) -> Option<(Uuid, TerminalHandle, u64)> {
        let now = Instant::now();
        let mut earliest_wake: Option<Instant> = None;
        for (&pane, entry) in &self.watched {
            let current = *entry.version_rx.borrow();
            if entry.sent_version == Some(current) {
                continue;
            }
            let ready_at = entry
                .last_sent
                .map_or(now, |last| last + PANE_PUSH_INTERVAL);
            if ready_at <= now {
                return Some((pane, entry.handle.clone(), current));
            }
            earliest_wake = Some(earliest_wake.map_or(ready_at, |best| best.min(ready_at)));
        }
        if let Some(wake) = earliest_wake {
            sleep_until(wake).await;
            return None;
        }
        if self.watched.is_empty() {
            std::future::pending::<()>().await;
            return None;
        }
        let waiters: Vec<_> = self
            .watched
            .values_mut()
            .map(|entry| Box::pin(entry.version_rx.changed()))
            .collect();
        let _ = futures_util::future::select_all(waiters).await;
        None
    }

    pub(super) fn mark_sent(&mut self, pane: Uuid, version: u64) {
        if let Some(entry) = self.watched.get_mut(&pane) {
            entry.sent_version = Some(version);
            entry.last_sent = Some(Instant::now());
        }
    }
}

impl super::TuiConnection<'_> {
    pub(super) async fn render(&mut self, render: Render) -> Result<()> {
        let header = RenderHeader {
            host_id: self.session.host_id.clone(),
            server_epoch: self.session.server_epoch.clone(),
            client_id: render.route.client_id.to_string(),
            view_revision: render.route.view_revision,
            render_generation: render.generation,
            frame_id: render.frame_id,
            base_frame_id: render.base_frame_id,
            ansi_bytes: render.ansi.len() as u32,
            preview: None,
            wheel_encoding: render.meta.wheel_encoding.into(),
            alternate_screen: render.meta.alternate_screen,
            mouse_tracking: render.meta.mouse_tracking.map(Into::into),
            terminal_colors: render.meta.terminal_colors,
            pointer_shape: render.meta.pointer_shape.map(Into::into),
            kitty_keyboard_flags: Some(render.meta.kitty_keyboard_flags),
            focus_events: Some(render.meta.focus_events),
            image_placements: render.meta.image_placements,
            dnd_accept_mimes: render.meta.dnd_accept_mimes,
            sgr_pixels_mouse: Some(render.meta.sgr_pixels_mouse),
            wrapped_rows: render.wrapped_rows,
            tui_overlay_active: Some(render.meta.tui_overlay_active),
        };
        let frame = RenderFrame {
            header,
            ansi: render.ansi,
        };
        timeout(COMMAND_TIMEOUT, platform::render(self.writer, frame)).await??;
        Ok(())
    }

    pub(super) async fn sync_pane_stream(&mut self) {
        if !self.pane_stream_enabled {
            return;
        }
        let tab = self.preview_tab.unwrap_or(self.active.location.tab);
        let handles = self.workspaces.preview_handles(&self.active, tab).await;
        self.pane_stream.sync(handles);
    }

    pub(super) async fn set_preview_tab(
        &mut self,
        preview: &SetPreviewTab,
        id: Option<String>,
    ) -> Result<()> {
        let tab = match (|| -> std::result::Result<Option<Uuid>, ProtocolFault> {
            require_view(
                preview.expected_view_revision,
                self.active.route.view_revision,
            )?;
            preview.tab_id.as_deref().map(parse_id).transpose()
        })() {
            Ok(tab) => tab,
            Err(fault) => return self.fault(id, fault).await,
        };
        self.preview_tab = tab;
        self.sync_pane_stream().await;
        if id.is_some() {
            self.send(id, Body::Pong(Pong {})).await?;
        }
        Ok(())
    }

    pub(super) async fn push_pane_preview(
        &mut self,
        pane_id: Uuid,
        handle: &TerminalHandle,
        version: u64,
    ) -> Result<()> {
        self.pane_stream.mark_sent(pane_id, version);
        let Ok(Ok((viewport, ansi, wrapped_rows))) =
            timeout(Duration::from_millis(150), handle.preview()).await
        else {
            return Ok(());
        };
        let header = RenderHeader {
            host_id: self.session.host_id.clone(),
            server_epoch: self.session.server_epoch.clone(),
            client_id: self.active.route.client_id.to_string(),
            view_revision: self.active.route.view_revision,
            render_generation: 1,
            frame_id: 1,
            base_frame_id: None,
            ansi_bytes: ansi.len() as u32,
            wheel_encoding: corvid_protocol::wire::WheelEncoding::Disabled.into(),
            alternate_screen: None,
            mouse_tracking: None,
            terminal_colors: None,
            pointer_shape: None,
            kitty_keyboard_flags: None,
            focus_events: None,
            image_placements: Vec::new(),
            dnd_accept_mimes: Vec::new(),
            sgr_pixels_mouse: None,
            wrapped_rows,
            tui_overlay_active: None,
            preview: Some(PanePreviewFrame {
                pane_id: pane_id.to_string(),
                viewport: Some(WireViewport {
                    rows: viewport.rows.get().into(),
                    cols: viewport.cols.get().into(),
                    cell_width_px: None,
                    cell_height_px: None,
                }),
            }),
        };
        timeout(
            COMMAND_TIMEOUT,
            platform::render(self.writer, RenderFrame { header, ansi }),
        )
        .await??;
        Ok(())
    }
}
