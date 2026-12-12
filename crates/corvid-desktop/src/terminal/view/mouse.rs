use std::time::{Duration, Instant};

use gpui::{
    Bounds, Context, CursorStyle, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, ScrollEvent, Window,
};

use super::link_policy::link_modifier;
use super::links::{self, LinkHover};
use super::selection::Selection;
use super::{CellPosition, DisplayedScreen, HistoryOpen, SurfaceGeometry, TerminalView};
use crate::terminal::paint::Metrics;
use crate::terminal::session::{MouseAction, MouseButtonCode, MouseEventReport, WheelTarget};

#[derive(Clone, Copy)]
pub(crate) struct PendingPaneRelease {
    pub(crate) position: Point<Pixels>,
    pub(crate) modifiers: Modifiers,
    pub(crate) inside: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct PendingPanePointer {
    pub(crate) button: MouseButton,
    pub(crate) position: Point<Pixels>,
    pub(crate) modifiers: Modifiers,
    pub(crate) surface: SurfaceGeometry,
    pub(crate) latest_position: Option<Point<Pixels>>,
    pub(crate) released: Option<PendingPaneRelease>,
    pub(crate) started: Instant,
}

impl PendingPanePointer {
    pub(crate) fn is_expired(&self) -> bool {
        self.started.elapsed() >= Duration::from_secs(2)
    }

    pub(crate) fn record_move(
        &mut self,
        position: Point<Pixels>,
        pressed_button: Option<MouseButton>,
        modifiers: Modifiers,
        inside: bool,
    ) {
        if self.released.is_some() {
            return;
        }
        if pressed_button == Some(self.button) {
            self.latest_position = Some(position);
        } else {
            self.released = Some(PendingPaneRelease {
                position,
                modifiers,
                inside,
            });
        }
    }

    pub(crate) fn record_release(
        &mut self,
        button: MouseButton,
        position: Point<Pixels>,
        modifiers: Modifiers,
        inside: bool,
    ) {
        if self.released.is_none() && self.button == button {
            self.released = Some(PendingPaneRelease {
                position,
                modifiers,
                inside,
            });
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct MouseCapture {
    pub(super) route: (u64, WheelTarget),
    button: MouseButton,
    code: MouseButtonCode,
    cell: CellPosition,
    pixel: (u16, u16),
}

fn mouse_modifiers(modifiers: Modifiers) -> u8 {
    u8::from(modifiers.shift) * 4 + u8::from(modifiers.alt) * 8 + u8::from(modifiers.control) * 16
}

fn mouse_button_code(button: MouseButton) -> Option<MouseButtonCode> {
    match button {
        MouseButton::Left => Some(MouseButtonCode::Left),
        MouseButton::Middle => Some(MouseButtonCode::Middle),
        MouseButton::Right => Some(MouseButtonCode::Right),
        _ => None,
    }
}

fn mouse_forward_target(
    history_open: bool,
    button: MouseButton,
    modifiers: Modifiers,
    target: Option<(u64, WheelTarget)>,
) -> Option<((u64, WheelTarget), MouseButtonCode)> {
    if history_open || modifiers.shift || (button == MouseButton::Left && link_modifier(modifiers))
    {
        return None;
    }
    let code = mouse_button_code(button)?;
    let route @ (_, WheelTarget::Mouse(_)) = target? else {
        return None;
    };
    Some((route, code))
}

pub(super) fn hit_cell(
    bounds: Bounds<Pixels>,
    metrics: Metrics,
    position: Point<Pixels>,
) -> Option<CellPosition> {
    if !bounds.contains(&position) {
        return None;
    }
    let (row, col) = metrics.position(bounds, position);
    metrics
        .cell(bounds.origin, row, col, 1)
        .contains(&position)
        .then_some((row, col))
}

fn hit_pixel(bounds: Bounds<Pixels>, metrics: Metrics, position: Point<Pixels>) -> (u16, u16) {
    let relative = position - bounds.origin;
    let scale = metrics.scale_factor();
    let x = ((f32::from(relative.x) * scale).round() as i32).clamp(1, i32::from(u16::MAX)) as u16;
    let y = ((f32::from(relative.y) * scale).round() as i32).clamp(1, i32::from(u16::MAX)) as u16;
    (x, y)
}

impl MouseCapture {
    pub(super) fn is_stale(&self, wheel_target: Option<(u64, WheelTarget)>) -> bool {
        wheel_target.is_none_or(|route| route.0 != self.route.0)
    }
}

impl TerminalView {
    pub(crate) fn set_pending_pane_pointer(&mut self, pending: Option<PendingPanePointer>) {
        self.pending_pane_pointer = pending;
    }

    pub(crate) fn notify_pending_pane_pointer(&self, cx: &mut Context<Self>) {
        if self.pending_pane_pointer.is_some() {
            cx.notify();
        }
    }

    pub(super) fn try_dispatch_pending_pane_pointer(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(pending) = self.pending_pane_pointer else {
            return false;
        };
        if pending.is_expired() {
            self.pending_pane_pointer = None;
            return false;
        }
        if !self.session.active_screen_ready(&self.pane) || self.session.is_changing() {
            return false;
        }
        let (bounds, metrics) = self.surface.get().unwrap_or(pending.surface);
        let press_cell = metrics.position(bounds, pending.position);
        let press_pixel = hit_pixel(bounds, metrics, pending.position);

        if let Some((route, code)) = mouse_forward_target(
            self.history.is_some(),
            pending.button,
            pending.modifiers,
            self.session.wheel_target(&self.pane),
        ) {
            if !self.session.send_mouse(
                &self.pane,
                route,
                MouseEventReport {
                    button: code,
                    action: MouseAction::Press,
                    cell: press_cell,
                    pixel: Some(press_pixel),
                    modifiers: mouse_modifiers(pending.modifiers),
                },
            ) {
                return false;
            }
            self.pending_pane_pointer = None;
            self.last_hover_cell = None;
            self.clear_selection();
            let tracking = self
                .session
                .mouse_tracking(&self.pane)
                .map(|(_, mode)| mode);
            if matches!(
                tracking,
                Some(corvid_protocol::wire::MouseTrackingMode::X10)
            ) {
                self.mouse_capture = None;
                return true;
            }
            let sgr_pixels = self.session.sgr_pixels_mouse(&self.pane);
            let drag_enabled = matches!(
                tracking,
                Some(
                    corvid_protocol::wire::MouseTrackingMode::Button
                        | corvid_protocol::wire::MouseTrackingMode::Any
                )
            );
            if let Some(release) = pending.released {
                let rel_cell = metrics.position(bounds, release.position);
                let rel_pixel = hit_pixel(bounds, metrics, release.position);
                let moved = if sgr_pixels {
                    rel_pixel != press_pixel
                } else {
                    rel_cell != press_cell
                };
                if moved && drag_enabled {
                    self.session.send_mouse(
                        &self.pane,
                        route,
                        MouseEventReport {
                            button: code,
                            action: MouseAction::Drag,
                            cell: rel_cell,
                            pixel: Some(rel_pixel),
                            modifiers: mouse_modifiers(release.modifiers),
                        },
                    );
                }
                self.session.send_mouse(
                    &self.pane,
                    route,
                    MouseEventReport {
                        button: code,
                        action: MouseAction::Release,
                        cell: rel_cell,
                        pixel: Some(rel_pixel),
                        modifiers: mouse_modifiers(release.modifiers),
                    },
                );
                self.mouse_capture = None;
                return true;
            }
            let mut cur_cell = press_cell;
            let mut cur_pixel = press_pixel;
            if let Some(pos) = pending.latest_position {
                let move_cell = metrics.position(bounds, pos);
                let move_pixel = hit_pixel(bounds, metrics, pos);
                let moved = if sgr_pixels {
                    move_pixel != press_pixel
                } else {
                    move_cell != press_cell
                };
                if moved {
                    cur_cell = move_cell;
                    cur_pixel = move_pixel;
                    if drag_enabled {
                        self.session.send_mouse(
                            &self.pane,
                            route,
                            MouseEventReport {
                                button: code,
                                action: MouseAction::Drag,
                                cell: cur_cell,
                                pixel: Some(cur_pixel),
                                modifiers: mouse_modifiers(pending.modifiers),
                            },
                        );
                    }
                }
            }
            self.mouse_capture = Some(MouseCapture {
                route,
                button: pending.button,
                code,
                cell: cur_cell,
                pixel: cur_pixel,
            });
            return true;
        }

        self.pending_pane_pointer = None;
        self.mouse_capture = None;
        if pending.button != MouseButton::Left {
            return false;
        }
        let displayed = self.displayed.borrow().clone().or_else(|| {
            self.session
                .screen_snapshot(&self.pane)
                .map(|screen| DisplayedScreen {
                    screen,
                    history: false,
                })
        });
        let Some(displayed) = displayed else {
            return false;
        };
        let remote_host = self.session.remote_host_label();
        let link = if link_modifier(pending.modifiers) {
            hit_cell(bounds, metrics, pending.position).and_then(|cell| {
                links::at(
                    &displayed.screen,
                    metrics.grid(bounds),
                    displayed.history,
                    remote_host.as_deref(),
                    cell,
                )
                .map(|link| link.target)
            })
        } else {
            None
        };
        let mut selection = Selection::live(displayed, press_cell, link);
        if let Some(pos) = pending.latest_position {
            selection.drag_to_live(metrics.position(bounds, pos), bounds.contains(&pos));
        }
        self.selection = Some(selection);
        if let Some(release) = pending.released {
            if let Some(selection) = self.selection.as_mut() {
                selection.drag_to_live(
                    metrics.position(bounds, release.position),
                    release.inside && bounds.contains(&release.position),
                );
            }
            let release_cell = (release.inside && link_modifier(release.modifiers))
                .then(|| hit_cell(bounds, metrics, release.position))
                .flatten();
            self.end_selection(release_cell, window, cx);
        } else {
            let drag_pos = pending.latest_position.unwrap_or(pending.position);
            self.drag_pointer = Some(drag_pos);
            self.update_drag_autoscroll(drag_pos, cx);
        }
        true
    }

    pub(super) fn mouse_down(
        &mut self,
        button: MouseButton,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_pane_pointer = None;
        self.cancel_link();
        self.cancel_pending_wheel();
        self.stop_autoscroll();
        window.focus(&self.focus, cx);
        let Some((bounds, metrics)) = self.surface.get() else {
            return;
        };
        if !bounds.contains(&event.position) {
            return;
        }
        self.commit_marked();
        let anchor = metrics.position(bounds, event.position);
        if let Some((route, code)) = mouse_forward_target(
            self.history.is_some(),
            button,
            event.modifiers,
            self.session.wheel_target(&self.pane),
        ) {
            self.last_hover_cell = None;
            let pixel = hit_pixel(bounds, metrics, event.position);
            self.session.send_mouse(
                &self.pane,
                route,
                MouseEventReport {
                    button: code,
                    action: MouseAction::Press,
                    cell: anchor,
                    pixel: Some(pixel),
                    modifiers: mouse_modifiers(event.modifiers),
                },
            );
            self.clear_selection();
            let tracking = self
                .session
                .mouse_tracking(&self.pane)
                .map(|(_, mode)| mode);
            self.mouse_capture = if matches!(
                tracking,
                Some(corvid_protocol::wire::MouseTrackingMode::X10)
            ) {
                None
            } else {
                Some(MouseCapture {
                    route,
                    button,
                    code,
                    cell: anchor,
                    pixel,
                })
            };
            cx.notify();
            return;
        }
        self.mouse_capture = None;
        if button != MouseButton::Left {
            return;
        }
        let displayed = self.displayed.borrow().clone();
        let remote_host = self.session.remote_host_label();
        let history_snapshot = self.history.as_ref().and_then(|history| {
            history
                .snapshot_arc()
                .map(|snap| (snap, history.top(self.visible_rows())))
        });
        self.selection = displayed.map(|displayed| {
            let link = if link_modifier(event.modifiers) {
                hit_cell(bounds, metrics, event.position).and_then(|cell| {
                    links::at(
                        &displayed.screen,
                        metrics.grid(bounds),
                        displayed.history,
                        remote_host.as_deref(),
                        cell,
                    )
                    .map(|link| link.target)
                })
            } else {
                None
            };
            if let Some((snapshot, top)) = history_snapshot {
                Selection::history(
                    snapshot,
                    (top.saturating_add(usize::from(anchor.0)), anchor.1),
                    link,
                )
            } else {
                Selection::live(displayed, anchor, link)
            }
        });
        self.drag_pointer = self.selection.as_ref().map(|_| event.position);
        cx.notify();
    }

    pub(super) fn mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(pending) = self.pending_pane_pointer.as_mut() {
            let (bounds, _) = self.surface.get().unwrap_or(pending.surface);
            pending.record_move(
                event.position,
                event.pressed_button,
                event.modifiers,
                bounds.contains(&event.position),
            );
            return;
        }
        let Some((bounds, metrics)) = self.surface.get() else {
            return;
        };
        if let Some(capture) = self.mouse_capture {
            if event.pressed_button == Some(capture.button) {
                let cell = metrics.position(bounds, event.position);
                let pixel = hit_pixel(bounds, metrics, event.position);
                let moved = if self.session.sgr_pixels_mouse(&self.pane) {
                    pixel != capture.pixel
                } else {
                    cell != capture.cell
                };
                if moved {
                    if let Some(active) = self.mouse_capture.as_mut() {
                        active.cell = cell;
                        active.pixel = pixel;
                    }
                    let tracking = self
                        .session
                        .mouse_tracking(&self.pane)
                        .map(|(_, mode)| mode);
                    if matches!(
                        tracking,
                        Some(
                            corvid_protocol::wire::MouseTrackingMode::Button
                                | corvid_protocol::wire::MouseTrackingMode::Any
                        )
                    ) {
                        self.session.send_mouse(
                            &self.pane,
                            capture.route,
                            MouseEventReport {
                                button: capture.code,
                                action: MouseAction::Drag,
                                cell,
                                pixel: Some(pixel),
                                modifiers: mouse_modifiers(event.modifiers),
                            },
                        );
                    }
                }
                self.clear_link_hover(cx);
                return;
            }
            self.mouse_capture = None;
        }
        if self.is_dragging_selection() {
            self.last_hover_cell = None;
            self.last_hover_pixel = None;
            let (row, col) = metrics.position(bounds, event.position);
            let inside = bounds.contains(&event.position);
            let history_top = self.history.as_ref().map(|h| h.top(self.visible_rows()));
            if let Some(selection) = self.selection.as_mut() {
                if let Some(top) = history_top {
                    selection.drag_to_history((top.saturating_add(usize::from(row)), col), inside);
                } else {
                    selection.drag_to_live((row, col), inside);
                }
            }
            self.update_drag_autoscroll(event.position, cx);
            cx.notify();
        } else if event.pressed_button.is_none()
            && let Some(cell) = hit_cell(bounds, metrics, event.position)
        {
            let pixel = hit_pixel(bounds, metrics, event.position);
            let hover_moved = if self.session.sgr_pixels_mouse(&self.pane) {
                self.last_hover_pixel != Some(pixel)
            } else {
                self.last_hover_cell != Some(cell)
            };
            if self.history.is_none()
                && matches!(
                    self.session.mouse_tracking(&self.pane),
                    Some((_, corvid_protocol::wire::MouseTrackingMode::Any))
                )
                && let Some(route @ (_, WheelTarget::Mouse(_))) =
                    self.session.wheel_target(&self.pane)
                && hover_moved
            {
                self.last_hover_cell = Some(cell);
                self.last_hover_pixel = Some(pixel);
                self.session.send_mouse(
                    &self.pane,
                    route,
                    MouseEventReport {
                        button: MouseButtonCode::Left,
                        action: MouseAction::Move,
                        cell,
                        pixel: Some(pixel),
                        modifiers: mouse_modifiers(event.modifiers),
                    },
                );
            }
            if let Some(displayed) = self.displayed.borrow().as_ref() {
                let remote_host = self.session.remote_host_label();
                if LinkHover::update(
                    &mut self.link_hover.borrow_mut(),
                    displayed,
                    metrics.grid(bounds),
                    remote_host.as_deref(),
                    cell,
                ) {
                    cx.notify();
                }
            }
        } else {
            self.last_hover_cell = None;
            self.last_hover_pixel = None;
            self.clear_link_hover(cx);
        }
    }

    pub(super) fn mouse_up(
        &mut self,
        button: MouseButton,
        event: &MouseUpEvent,
        inside: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(pending) = self.pending_pane_pointer.as_mut()
            && pending.button == button
        {
            pending.record_release(button, event.position, event.modifiers, inside);
            return;
        }
        if self
            .mouse_capture
            .is_some_and(|capture| capture.button == button)
        {
            let capture = self.mouse_capture.take().unwrap();
            let (cell, pixel) =
                self.surface
                    .get()
                    .map_or((capture.cell, capture.pixel), |(bounds, metrics)| {
                        (
                            metrics.position(bounds, event.position),
                            hit_pixel(bounds, metrics, event.position),
                        )
                    });
            self.session.send_mouse(
                &self.pane,
                capture.route,
                MouseEventReport {
                    button: capture.code,
                    action: MouseAction::Release,
                    cell,
                    pixel: Some(pixel),
                    modifiers: mouse_modifiers(event.modifiers),
                },
            );
            return;
        }
        if button == MouseButton::Left {
            let release = if inside {
                self.surface
                    .get()
                    .filter(|_| link_modifier(event.modifiers))
                    .and_then(|(bounds, metrics)| hit_cell(bounds, metrics, event.position))
            } else {
                None
            };
            self.end_selection(release, window, cx);
        }
    }

    pub(super) fn scroll_history(
        &mut self,
        event: &ScrollEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((bounds, metrics)) = self.surface.get() else {
            return;
        };
        if !bounds.contains(&event.position) {
            return;
        }
        let Some((epoch, live)) = self.session.wheel_target(&self.pane) else {
            return;
        };
        let owner = if self.history.is_some()
            || self.is_dragging_selection()
            || live == WheelTarget::LegacyScrollback
        {
            WheelTarget::Scrollback
        } else {
            live
        };
        let delta = -(event.delta.pixel_delta(metrics.row).y / metrics.row);
        let Some(rows) =
            self.gesture
                .rows(Instant::now(), event.touch_phase, (epoch, owner), delta)
        else {
            cx.stop_propagation();
            return;
        };
        self.cancel_link();
        if self.is_dragging_selection() {
            self.drag_pointer = Some(event.position);
            self.scroll_during_drag(rows, event.position, bounds, metrics, cx);
            cx.notify();
            cx.stop_propagation();
            return;
        }
        if self.history.is_some() {
            self.move_in_history(rows, self.visible_rows());
            if self.history.is_none() {
                self.gesture.finish_at_bottom();
            }
        } else if matches!(live, WheelTarget::Mouse(_) | WheelTarget::Cursor { .. }) {
            self.cancel_pending_wheel();
            let modifiers = mouse_modifiers(event.modifiers);
            self.session.send_wheel(
                &self.pane,
                (epoch, live),
                metrics.position(bounds, event.position),
                Some(hit_pixel(bounds, metrics, event.position)),
                rows,
                modifiers,
            );
            self.clear_selection();
        } else if self.pending_wheel_back > 0 {
            let back = self
                .pending_wheel_back
                .saturating_add_signed(-rows)
                .min(isize::MAX as usize);
            if back == 0 {
                self.cancel_pending_wheel();
                self.gesture.finish_at_bottom();
            } else {
                self.pending_wheel_back = back;
            }
        } else if rows < 0 {
            self.open_history(HistoryOpen::Wheel, -rows, cx);
        }
        cx.notify();
        cx.stop_propagation();
    }
}

pub(super) fn pointer_cursor_style(
    shape: corvid_protocol::wire::PointerShape,
) -> Option<CursorStyle> {
    use corvid_protocol::wire::PointerShape;
    match shape {
        PointerShape::Unspecified => None,
        PointerShape::Default => Some(CursorStyle::Arrow),
        PointerShape::Text => Some(CursorStyle::IBeam),
        PointerShape::Pointer => Some(CursorStyle::PointingHand),
        PointerShape::Move | PointerShape::Grabbing => Some(CursorStyle::ClosedHand),
        PointerShape::Grab => Some(CursorStyle::OpenHand),
        PointerShape::EwResize => Some(CursorStyle::ResizeLeftRight),
        PointerShape::NsResize => Some(CursorStyle::ResizeUpDown),
        PointerShape::NotAllowed | PointerShape::Wait => Some(CursorStyle::OperationNotAllowed),
        PointerShape::Crosshair => Some(CursorStyle::Crosshair),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouse_modifiers_encodes_shift_alt_and_control_bits() {
        assert_eq!(mouse_modifiers(Modifiers::none()), 0);
        assert_eq!(mouse_modifiers(Modifiers::shift()), 4);
        assert_eq!(mouse_modifiers(Modifiers::alt()), 8);
        assert_eq!(mouse_modifiers(Modifiers::control()), 16);
        assert_eq!(
            mouse_modifiers(Modifiers {
                control: true,
                alt: true,
                shift: true,
                ..Modifiers::none()
            }),
            28
        );
    }

    #[test]
    fn mouse_forward_target_respects_shift_links_and_history() {
        let mouse_route = Some((
            7,
            WheelTarget::Mouse(corvid_protocol::wire::WheelEncoding::Sgr),
        ));
        assert_eq!(
            mouse_forward_target(false, MouseButton::Left, Modifiers::none(), mouse_route),
            Some((
                (
                    7,
                    WheelTarget::Mouse(corvid_protocol::wire::WheelEncoding::Sgr)
                ),
                MouseButtonCode::Left,
            ))
        );
        assert_eq!(
            mouse_forward_target(false, MouseButton::Middle, Modifiers::alt(), mouse_route),
            Some((
                (
                    7,
                    WheelTarget::Mouse(corvid_protocol::wire::WheelEncoding::Sgr)
                ),
                MouseButtonCode::Middle,
            ))
        );
        assert_eq!(
            mouse_forward_target(false, MouseButton::Right, Modifiers::control(), mouse_route),
            Some((
                (
                    7,
                    WheelTarget::Mouse(corvid_protocol::wire::WheelEncoding::Sgr)
                ),
                MouseButtonCode::Right,
            ))
        );
        assert_eq!(
            mouse_forward_target(false, MouseButton::Left, Modifiers::shift(), mouse_route),
            None
        );
        assert_eq!(
            mouse_forward_target(false, MouseButton::Left, Modifiers::control(), mouse_route),
            None
        );
        if cfg!(target_os = "macos") {
            assert_eq!(
                mouse_forward_target(false, MouseButton::Left, Modifiers::command(), mouse_route),
                None
            );
        }
        assert_eq!(
            mouse_forward_target(true, MouseButton::Left, Modifiers::none(), mouse_route),
            None
        );
        assert_eq!(
            mouse_forward_target(
                false,
                MouseButton::Left,
                Modifiers::none(),
                Some((7, WheelTarget::Scrollback)),
            ),
            None
        );
    }

    #[test]
    fn pending_pane_pointer_tracks_moves_releases_and_expiry() {
        let bounds = Bounds::new(
            gpui::point(gpui::px(10.0), gpui::px(20.0)),
            gpui::size(gpui::px(200.0), gpui::px(100.0)),
        );
        let metrics = Metrics::for_test(gpui::px(8.0), gpui::px(16.0), 1.0);
        let mut pending = PendingPanePointer {
            button: MouseButton::Left,
            position: gpui::point(gpui::px(18.0), gpui::px(36.0)),
            modifiers: Modifiers::none(),
            surface: (bounds, metrics),
            latest_position: None,
            released: None,
            started: Instant::now(),
        };
        assert!(!pending.is_expired());

        // Dragging while the same button is held updates latest_position.
        let drag_pos = gpui::point(gpui::px(42.0), gpui::px(60.0));
        pending.record_move(drag_pos, Some(MouseButton::Left), Modifiers::shift(), true);
        assert_eq!(pending.latest_position, Some(drag_pos));
        assert!(pending.released.is_none());

        // Mismatched button release is ignored.
        pending.record_release(
            MouseButton::Right,
            gpui::point(gpui::px(50.0), gpui::px(60.0)),
            Modifiers::none(),
            true,
        );
        assert!(pending.released.is_none());

        // Matching release is recorded once; subsequent moves/releases are ignored.
        let release_pos = gpui::point(gpui::px(58.0), gpui::px(68.0));
        pending.record_release(MouseButton::Left, release_pos, Modifiers::alt(), true);
        let release = pending.released.expect("release recorded");
        assert_eq!(release.position, release_pos);
        assert_eq!(release.modifiers, Modifiers::alt());
        assert!(release.inside);

        pending.record_move(
            gpui::point(gpui::px(90.0), gpui::px(90.0)),
            Some(MouseButton::Left),
            Modifiers::none(),
            true,
        );
        assert_eq!(pending.latest_position, Some(drag_pos));

        // Move with pressed_button == None synthesizes release (e.g. released outside).
        let mut outside = PendingPanePointer {
            button: MouseButton::Middle,
            position: gpui::point(gpui::px(18.0), gpui::px(36.0)),
            modifiers: Modifiers::none(),
            surface: (bounds, metrics),
            latest_position: None,
            released: None,
            started: Instant::now() - Duration::from_secs(3),
        };
        assert!(outside.is_expired());
        outside.record_move(
            gpui::point(gpui::px(5.0), gpui::px(5.0)),
            None,
            Modifiers::control(),
            false,
        );
        let synth = outside.released.expect("synthesized release");
        assert_eq!(synth.modifiers, Modifiers::control());
        assert!(!synth.inside);
    }

    #[test]
    fn hit_pixel_scales_and_clamps_coordinates() {
        let bounds = Bounds::new(
            gpui::point(gpui::px(10.0), gpui::px(20.0)),
            gpui::size(gpui::px(200.0), gpui::px(100.0)),
        );
        let metrics = Metrics::for_test(gpui::px(8.0), gpui::px(16.0), 2.0);
        assert_eq!(
            hit_pixel(bounds, metrics, gpui::point(gpui::px(10.0), gpui::px(20.0))),
            (1, 1)
        );
        assert_eq!(
            hit_pixel(bounds, metrics, gpui::point(gpui::px(25.5), gpui::px(30.0))),
            (31, 20)
        );
    }
}
