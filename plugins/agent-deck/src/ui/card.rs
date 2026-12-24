use super::*;
use corvid_agent_deck_ui::deck_core::model::DeckRun;
use gpui::{Animation, AnimationExt, TextRun, linear_color_stop, linear_gradient, svg};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;

impl DeckView {
    pub(super) fn focus_action(
        &self,
        snapshot: &Arc<Snapshot>,
        _slot: Option<&DeckSlot>,
        run: Option<&DeckRun>,
    ) -> Option<FocusAction> {
        if !self.ready(snapshot) {
            return None;
        }
        let run = run?;
        let key = snapshot.live_key(run)?;
        snapshot.desktop_run_target(key)?;
        Some(FocusAction(snapshot.clone(), key.clone()))
    }

    pub(super) fn card(
        &self,
        snapshot: &Arc<Snapshot>,
        slot: &DeckSlot,
        index: usize,
        width: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        self.run_card(
            snapshot,
            slot.run.as_ref(),
            Some(slot),
            index,
            width,
            window,
            cx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_card(
        &self,
        snapshot: &Arc<Snapshot>,
        run: Option<&DeckRun>,
        slot: Option<&DeckSlot>,
        index: usize,
        width: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let colors = self.colors;
        let cached = snapshot.generation().is_none();
        let action = self.focus_action(snapshot, slot, run);
        let height = if self.window.expanded {
            width
        } else {
            crate::shell::KEY_HEIGHT
        };
        let face = colors.card_face(
            run,
            cached,
            self.selected == index,
            index,
            width,
            height,
            window,
        );
        let card_id = run
            .and_then(|run| run.key.as_ref())
            .map(|key| {
                ElementId::Name(SharedString::from(format!(
                    "agent-{index}-{}-{}-{}",
                    key.host_id, key.remote_epoch, key.terminal_id
                )))
            })
            .unwrap_or_else(|| ElementId::from(("agent", index)));
        let mut card = self.attach_card_action(face, card_id, index, action, cx);
        if let Some(run) = run {
            if let Some(key) = run.key.clone() {
                card = card.on_hover(cx.listener(move |view, hovered: &bool, window, cx| {
                    if *hovered {
                        view.hover_card(key.clone(), window, cx);
                    } else {
                        view.unhover_card(&key, cx);
                    }
                }));
            }
            let mut captured = slot.cloned().unwrap_or_else(|| DeckSlot {
                run: Some(run.clone()),
                ..Default::default()
            });
            captured.run = Some(run.clone());
            let snapshot = snapshot.clone();
            card = card.on_mouse_down(
                MouseButton::Right,
                cx.listener(move |view, _, _, cx| {
                    view.held.cancel();
                    view.hover.clear();
                    view.menu = Some((snapshot.clone(), captured.clone()));
                    cx.notify();
                }),
            );
        }
        card
    }

    pub(super) fn attach_card_action(
        &self,
        face: Div,
        card_id: ElementId,
        index: usize,
        action: Option<FocusAction>,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let colors = self.colors;
        let mut card = face.id(card_id);
        if let Some(action) = action {
            card = card
                .cursor_pointer()
                .when(self.selected != index, |card| {
                    card.hover(|style| style.border_color(colors.muted))
                })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |view, _, _, cx| {
                        view.selected = index;
                        view.hover.dismiss_visible();
                        view.held.press(Input::Pointer, index, action.clone());
                        cx.notify();
                    }),
                )
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(move |view, _, _, cx| {
                        if let Some(action) = view.held.release(Input::Pointer, index) {
                            view.activate(action);
                        }
                        cx.notify();
                    }),
                );
        }
        card
    }
}

impl Colors {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn card_face(
        self,
        run: Option<&DeckRun>,
        cached: bool,
        selected: bool,
        index: usize,
        width: f32,
        height: f32,
        window: &Window,
    ) -> Div {
        let status = run.map(|run| status(run, cached).1);
        let color = status.map(|status| self.status(status));
        let face = div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(4.))
            .rounded_lg()
            .border_color(color.unwrap_or(self.border))
            .when(run.is_none(), |face| face.border_1())
            .when_some(color, |face, color| {
                let (top, bottom) = if status == Some(StatusColor::Muted) {
                    (0.118, 0.047)
                } else {
                    (0.227, 0.075)
                };
                face.border_2().bg(linear_gradient(
                    180.,
                    linear_color_stop(gpui::Rgba { a: top, ..color }, 0.),
                    linear_color_stop(gpui::Rgba { a: bottom, ..color }, 1.),
                ))
            })
            .when_some(run, |face, run| {
                let muted = status == Some(StatusColor::Muted);
                let title_color = if muted { self.muted } else { self.text };
                let title = card_title(run);
                let font_size = if height <= crate::shell::KEY_HEIGHT + 1.0 {
                    px(11.)
                } else {
                    px(12.)
                };
                let available_width = (width - 18.0).max(20.0);
                let mut hasher = DefaultHasher::new();
                index.hash(&mut hasher);
                title.hash(&mut hasher);
                available_width.to_bits().hash(&mut hasher);
                let anim_seed = hasher.finish();
                face.child(
                    svg()
                        .path(status.map(status_icon).unwrap_or(chrome::STATUS_IDLE))
                        .size(px((width.min(height) * 0.42).clamp(26., 68.)))
                        .text_color(title_color),
                )
                .child(self.marquee_title(
                    &title,
                    anim_seed,
                    available_width,
                    font_size,
                    title_color,
                    window,
                ))
            });

        // Selection surrounds the status border instead of replacing its color.
        div()
            .w(px(width))
            .h(px(height))
            .flex_shrink_0()
            .p(px(2.))
            .rounded(px(11.))
            .border_1()
            .border_color(if selected && run.is_some() {
                self.text
            } else {
                rgba(0x00000000)
            })
            .bg(if run.is_some() {
                self.panel
            } else {
                self.empty_card
            })
            .child(face)
    }

    fn marquee_title(
        self,
        title: &str,
        anim_seed: u64,
        available_width: f32,
        font_size: gpui::Pixels,
        color: gpui::Rgba,
        window: &Window,
    ) -> Div {
        let run = TextRun {
            len: title.len(),
            font: card_font(window),
            color: color.into(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let line = window.text_system().shape_line(
            SharedString::from(title.to_owned()),
            font_size,
            &[run],
            None,
        );
        let overflow = (f32::from(line.width) - available_width).max(0.0);
        if overflow <= 0.5 {
            return div()
                .w_full()
                .px(px(4.))
                .flex()
                .justify_center()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(font_size)
                .text_color(color)
                .child(title.to_owned());
        }
        let label = div()
            .whitespace_nowrap()
            .flex_shrink_0()
            .text_size(font_size)
            .text_color(color)
            .child(title.to_owned())
            .with_animation(
                ElementId::Name(SharedString::from(format!("card-title-{anim_seed:x}"))),
                Animation::new(marquee_duration(overflow)).repeat(),
                move |el, delta| el.ml(px(-marquee_offset(delta, overflow))),
            );
        div()
            .w_full()
            .px(px(4.))
            .overflow_hidden()
            .flex()
            .items_center()
            .child(label)
    }

    pub(super) fn describe(
        self,
        run: &DeckRun,
        cached: bool,
        resolved_provider: Option<&str>,
    ) -> Div {
        let (label, color) = status(run, cached);
        let title = run
            .session_title
            .as_deref()
            .map(sanitize_display_text)
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "Untitled session".to_owned());
        let provider_label = sanitize_display_text(provider(run, resolved_provider));
        let mut view = column()
            .child(div().truncate().child(title))
            .child(div().text_color(self.status(color)).child(label))
            .child(self.muted(provider_label))
            .child(self.muted(format!(
                "{} pending · {} unverified · {} unseen",
                run.pending_requests, run.unverified_requests, run.unseen_attention
            )));
        if let Some(status) = &run.program_status {
            view = view.child(self.muted(sanitize_display_text(
                &corvid_agent_deck_ui::deck_core::status::program_status_detail(status),
            )));
        }
        if let Some(age) = run.last_observed_unix_ms.and_then(observation_age) {
            view = view.child(self.muted(format!("Observed {age} ago")));
        }
        view
    }
}

const MARQUEE_PAUSE_SECS: f32 = 1.2;
const MARQUEE_SPEED_PX_PER_SEC: f32 = 30.0;
const MARQUEE_MIN_TRAVEL_SECS: f32 = 0.6;

#[cfg(target_os = "macos")]
fn card_font(window: &Window) -> gpui::Font {
    window.text_style().font()
}

#[cfg(not(target_os = "macos"))]
fn card_font(window: &Window) -> gpui::Font {
    let mut font = window.text_style().font();
    font.family = "Segoe UI".into();
    font
}

fn marquee_duration(overflow: f32) -> Duration {
    let travel = (overflow.max(0.0) / MARQUEE_SPEED_PX_PER_SEC).max(MARQUEE_MIN_TRAVEL_SECS);
    Duration::from_secs_f32(2.0 * MARQUEE_PAUSE_SECS + 2.0 * travel)
}

fn marquee_offset(progress: f32, overflow: f32) -> f32 {
    if overflow <= 0.0 {
        return 0.0;
    }
    let progress = progress.clamp(0.0, 1.0);
    let travel = (overflow / MARQUEE_SPEED_PX_PER_SEC).max(MARQUEE_MIN_TRAVEL_SECS);
    let total = 2.0 * MARQUEE_PAUSE_SECS + 2.0 * travel;
    let elapsed = progress * total;
    if elapsed <= MARQUEE_PAUSE_SECS {
        0.0
    } else if elapsed <= MARQUEE_PAUSE_SECS + travel {
        overflow * ((elapsed - MARQUEE_PAUSE_SECS) / travel)
    } else if elapsed <= 2.0 * MARQUEE_PAUSE_SECS + travel {
        overflow
    } else {
        let back = elapsed - (2.0 * MARQUEE_PAUSE_SECS + travel);
        overflow * (1.0 - back / travel).clamp(0.0, 1.0)
    }
}

pub(super) fn status_icon(status: StatusColor) -> &'static str {
    match status {
        StatusColor::Working => chrome::STATUS_WORKING,
        StatusColor::Attention => chrome::STATUS_ATTENTION,
        StatusColor::Response => chrome::STATUS_RESPONSE,
        StatusColor::Error => chrome::STATUS_ERROR,
        StatusColor::Muted => chrome::STATUS_IDLE,
    }
}

impl DeckView {
    pub(super) fn hover_detail_view(&self, window: &Window) -> Option<gpui::AnyElement> {
        if self.menu.is_some() {
            return None;
        }
        let (key, anchor) = self.hover.visible()?;
        let host = self
            .catalog_view
            .hosts
            .get(&Uuid::parse_str(&key.host_id).ok()?)?;
        let (snapshot, run) = host.runs().find(|(_, run)| run.key.as_ref() == Some(key))?;
        let slot = snapshot
            .data
            .slots
            .iter()
            .find(|slot| slot.run.as_ref() == Some(run));
        let resolved_provider = self
            .session
            .ai_agents
            .provider_display_name(run.provider_id.as_deref());
        let colors = self.colors;
        let panel = colors
            .describe(run, false, resolved_provider.as_deref())
            .child(colors.muted(host.label.clone()))
            .child(colors.muted(placement_label(slot)))
            .w(window.viewport_size().width.min(px(280.)))
            .p(px(12.))
            .bg(colors.panel)
            .text_color(colors.text)
            .text_size(px(12.))
            .border_1()
            .border_color(colors.border)
            .rounded_md();
        Some(
            gpui::deferred(
                gpui::anchored()
                    .position(anchor + gpui::point(px(1.), px(1.)))
                    .child(panel),
            )
            .with_priority(1)
            .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AssetSource, SvgRenderer};

    #[test]
    fn status_icons_load_and_rasterize_assets() {
        let renderer = SvgRenderer::new(Arc::new(chrome::DeckAssets));
        for (color, asset) in [
            (StatusColor::Working, chrome::STATUS_WORKING),
            (StatusColor::Attention, chrome::STATUS_ATTENTION),
            (StatusColor::Response, chrome::STATUS_RESPONSE),
            (StatusColor::Error, chrome::STATUS_ERROR),
            (StatusColor::Muted, chrome::STATUS_IDLE),
        ] {
            assert_eq!(status_icon(color), asset);
            let bytes = AssetSource::load(&chrome::DeckAssets, asset)
                .unwrap()
                .unwrap();
            let image = renderer
                .render_single_frame(bytes.as_ref(), 1.0)
                .expect("status SVG should rasterize");
            let size = image.size(0);
            assert!(i32::from(size.width) > 0 && i32::from(size.height) > 0);
        }
    }

    #[test]
    fn marquee_ping_pongs_across_pause_and_travel_phases() {
        let overflow = 60.0;
        let duration = marquee_duration(overflow);
        assert!((duration.as_secs_f32() - 6.4).abs() < 1e-4);
        assert_eq!(marquee_offset(0.0, overflow), 0.0);
        assert_eq!(marquee_offset(0.1, overflow), 0.0);
        let mid_forward = marquee_offset(0.343_75, overflow);
        assert!((mid_forward - 30.0).abs() < 0.5);
        assert_eq!(marquee_offset(0.5, overflow), overflow);
        assert_eq!(marquee_offset(0.6, overflow), overflow);
        let mid_back = marquee_offset(0.843_75, overflow);
        assert!((mid_back - 30.0).abs() < 0.5);
        assert!(marquee_offset(1.0, overflow).abs() < 1e-4);
        assert_eq!(marquee_offset(0.5, 0.0), 0.0);
    }
}
