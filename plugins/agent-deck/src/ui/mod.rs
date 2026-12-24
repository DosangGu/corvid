use crate::app::Session;
use crate::app::signal::Presentation;
use corvid_agent_deck_ui::deck_core::model::{
    DeckRunKey, DeckSlot, Display, RunKey, Snapshot, now_ms,
};
use corvid_agent_deck_ui::deck_core::provider::run_display_name as provider;
use corvid_agent_deck_ui::deck_core::status::{
    StatusColor, card_title, connection_text, observation_age, observation_age_next_refresh,
    placement_label, sanitize_display_text, short_id, status,
};
use corvid_agent_deck_ui::deck_core::{
    actions::{Actions, FocusAction},
    gesture::{Gesture, Input},
};
use gpui::{
    Context, Div, ElementId, FocusHandle, FontWeight, KeyDownEvent, KeyUpEvent, MouseButton,
    Render, SharedString, Stateful, Window, div, prelude::*, px, rgba,
};
use std::rc::Rc;
use std::sync::Arc;
use uuid::Uuid;

mod card;
mod chrome;
mod colors;
mod deck;
mod floating;
mod hover;
mod sections;
pub(crate) use chrome::DeckAssets;
use colors::Colors;
use deck::{column, row};

pub(crate) struct DeckView {
    session: Rc<Session>,
    focus: FocusHandle,
    theme_cache: colors::ThemeCache,
    colors: Colors,
    held: Gesture,
    hover: hover::HoverDetail,
    selected: usize,
    menu: Option<(std::sync::Arc<Snapshot>, DeckSlot)>,
    view: Display,
    section: Section,
    page: u32,
    actions: Actions,
    catalog_view: crate::runtime::catalog::View,
    deck_order: Vec<RunKey>,
    queue_waiting: usize,
    window: crate::shell::Window,
    window_ready: bool,
    presentation: Option<Presentation>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Section {
    #[default]
    Slots,
    Overflow,
    Hosts,
}

impl DeckView {
    pub(crate) fn new(
        session: Rc<Session>,
        preferences: crate::shell::Window,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let weak = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            weak.update(cx, |view, cx| {
                if view
                    .session
                    .background
                    .view
                    .borrow()
                    .capabilities
                    .status_icon
                    .ready()
                {
                    view.hide_window(window, cx);
                    view.session.signal.notify();
                    false
                } else {
                    true
                }
            })
            .unwrap_or(true)
        });
        let activation = cx.observe_window_activation(window, |view, window, cx| {
            if !window.is_window_active() {
                view.held.cancel();
            }
            view.update(window, cx);
        });
        activation.detach();
        #[cfg(target_os = "macos")]
        cx.observe_window_appearance(window, |_, _, cx| cx.notify())
            .detach();
        let mut theme_cache = colors::ThemeCache::new(&session.state_dir);
        let initial_colors = Colors::for_window(window, theme_cache.theme());
        let mut result = Self {
            session,
            theme_cache,
            colors: initial_colors,
            view: Display::default(),
            section: Section::Slots,
            page: 0,
            actions: Actions::default(),
            catalog_view: Default::default(),
            deck_order: Vec::new(),
            queue_waiting: 0,
            window: preferences,
            window_ready: !cfg!(target_os = "linux"),
            presentation: None,
            focus,
            held: Gesture::default(),
            hover: hover::HoverDetail::default(),
            selected: 0,
            menu: None,
        };
        result.refresh_view();
        // Let X11 present its initial frame before the window manager changes
        // decorations. Changing them during mapping can suppress that frame.
        #[cfg(target_os = "linux")]
        {
            let view = cx.weak_entity();
            window.on_next_frame(move |window, cx| {
                let _ = view.update(cx, |view, cx| {
                    view.window_ready = true;
                    view.update(window, cx);
                });
            });
        }
        #[cfg(not(target_os = "linux"))]
        cx.defer_in(window, |view, window, cx| view.update(window, cx));
        result
    }

    fn refresh_view(&mut self) {
        self.catalog_view = self.session.catalog.views.borrow().clone();
        while let Some(completion) = self.session.catalog.try_completion() {
            self.actions.complete(completion);
        }
        let next = self
            .catalog_view
            .hosts
            .values()
            .next()
            .map_or_else(Display::default, |host| Display {
                link: host.link,
                snapshot: host.pages.first().cloned(),
            });
        self.view = next;
        self.refresh_deck_order();
        self.actions.expire();
        if self.page >= self.queue_pages() {
            self.set_page(self.queue_pages() - 1);
        }
    }

    fn submit(&mut self, snapshot: &Arc<Snapshot>, action: crate::runtime::catalog::DeckAction) {
        self.actions
            .send(|id| self.session.catalog.submit(id, snapshot.clone(), action));
        self.session.signal.notify();
    }

    fn set_page(&mut self, page: u32) {
        if self.page != page {
            self.hover.clear();
        }
        self.page = page;
    }

    pub(super) fn is_run_displayed(&self, key: &DeckRunKey) -> bool {
        let tiles = if !self.window.expanded || self.section == Section::Slots {
            self.mini_tiles()
        } else if self.section == Section::Overflow {
            self.queue_tiles()
        } else {
            return false;
        };
        tiles
            .into_iter()
            .any(|tile| tile.run().and_then(|run| run.key.as_ref()) == Some(key))
    }

    pub(super) fn hover_card(
        &mut self,
        key: DeckRunKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.menu.is_some()
            || window.last_input_was_keyboard()
            || !pointer_can_hover_window(window)
        {
            return;
        }
        let Some(generation) = self.hover.begin(key, window.mouse_position()) else {
            return;
        };
        let weak = cx.weak_entity();
        let task = window.spawn(cx, async move |cx| {
            cx.background_executor()
                .timer(hover::HOVER_SHOW_DELAY)
                .await;
            let _ = cx.update(|window, cx| {
                let _ = weak.update(cx, |view, cx| {
                    view.reveal_hover(generation, window, cx);
                });
            });
        });
        self.hover.set_timer(task);
    }

    fn reveal_hover(&mut self, generation: u64, window: &Window, cx: &mut Context<Self>) {
        let Some(key) = self.hover.pending_key(generation).cloned() else {
            return;
        };
        if self.menu.is_some()
            || window.last_input_was_keyboard()
            || !pointer_can_hover_window(window)
            || !self.is_run_displayed(&key)
        {
            self.hover.clear();
            return;
        }
        let viewport = gpui::Bounds::new(gpui::Point::default(), window.viewport_size());
        let live_anchor = window.mouse_position();
        let anchor = viewport.contains(&live_anchor).then_some(live_anchor);
        if self.hover.reveal(generation, anchor) {
            cx.notify();
        }
    }

    pub(super) fn unhover_card(&mut self, key: &DeckRunKey, cx: &mut Context<Self>) {
        if self.hover.leave(key) {
            cx.notify();
        }
    }

    fn ready(&self, snapshot: &Snapshot) -> bool {
        !self.actions.is_pending()
            && self
                .catalog_view
                .hosts
                .get(&snapshot.host)
                .is_some_and(|host| host.accepts(snapshot))
    }

    fn focus_run(&mut self, snapshot: Arc<Snapshot>, key: DeckRunKey, require_card: bool) {
        self.actions
            .send(|id| self.session.catalog.focus(id, snapshot, key, require_card));
        self.session.signal.notify();
    }

    pub(crate) fn next_refresh_delay(&self) -> Option<std::time::Duration> {
        if !self.window.is_visible() {
            return None;
        }
        let mut best: Option<std::time::Duration> = None;
        let mut consider = |delay: std::time::Duration| {
            best = Some(best.map_or(delay, |prev| prev.min(delay)));
        };
        if let Some(expiry) = self.actions.next_expiry() {
            consider(expiry.saturating_duration_since(std::time::Instant::now()));
        }
        let now = now_ms();
        for host in self.catalog_view.hosts.values() {
            for page in &host.pages {
                for slot in &page.data.slots {
                    if let Some(observed) =
                        slot.run.as_ref().and_then(|run| run.last_observed_unix_ms)
                        && let Some(delay) = observation_age_next_refresh(observed, now)
                    {
                        consider(delay);
                    }
                }
                for run in &page.data.overflow {
                    if let Some(observed) = run.last_observed_unix_ms
                        && let Some(delay) = observation_age_next_refresh(observed, now)
                    {
                        consider(delay);
                    }
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        consider(std::time::Duration::from_secs(5));
        best
    }

    pub(crate) fn refresh(
        &mut self,
        presentation: Option<Presentation>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(presentation) = presentation {
            self.presentation = Some(presentation);
        }
        if presentation == Some(Presentation::Open) && !cfg!(target_os = "macos") {
            self.window.expanded = false;
            self.section = Section::Slots;
            self.held.cancel();
            self.hover.clear();
            self.menu = None;
            self.set_page(0);
        }
        self.update(window, cx);
    }

    fn update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.held.active() && self.menu.is_none() {
            self.refresh_view();
        }
        let tray = self
            .session
            .background
            .view
            .borrow()
            .capabilities
            .can_start_hidden();
        if self.window_ready {
            self.window
                .update(window, tray, self.presentation.take(), cx);
        }
        cx.notify();
    }

    fn activate(&mut self, action: FocusAction) {
        if self.actions.is_pending() {
            return;
        }
        let FocusAction(snapshot, key) = action;
        self.focus_run(snapshot, key, true);
    }

    pub(super) fn hide_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.held.cancel();
        self.hover.clear();
        self.window.hide(window);
        window.defer(cx, clear_pointer_hover);
    }

    fn expand(&mut self, section: Section, window: &mut Window, cx: &mut Context<Self>) {
        self.switch_view(true, section, window, cx);
    }

    fn switch_view(
        &mut self,
        expanded: bool,
        section: Section,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.held.cancel();
        self.hover.clear();
        self.menu = None;
        self.section = section;
        self.window.expanded = expanded;
        self.set_page(0);
        self.update(window, cx);
    }
}

impl Render for DeckView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let keep_hover = self.menu.is_none()
            && !window.last_input_was_keyboard()
            && pointer_can_hover_window(window)
            && self
                .hover
                .active_key()
                .is_none_or(|key| self.is_run_displayed(key));
        if !keep_hover {
            self.hover.clear();
        }
        self.colors = Colors::for_window(window, self.theme_cache.theme());
        let content = if self.window.expanded {
            self.expanded(window, cx)
        } else {
            self.floating(window, cx)
        };
        column()
            .id("agent-deck")
            .size_full()
            .relative()
            .bg(self.colors.background)
            .text_color(self.colors.text)
            .text_size(px(13.))
            .line_height(gpui::relative(1.2))
            .when(!cfg!(target_os = "macos"), |view| {
                view.font_family("Segoe UI")
            })
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                view.hover.clear();
                if event.keystroke.key == "escape" {
                    view.held.cancel();
                    let menu_closed = view.menu.take().is_some();
                    if menu_closed {
                        view.refresh_view();
                    } else if cfg!(target_os = "macos") {
                        view.hide_window(window, cx);
                    }
                    cx.notify();
                    return;
                }
                let actions = view.keyboard_actions();
                if actions.is_empty() || view.menu.is_some() {
                    return;
                }
                view.selected = view.selected.min(actions.len() - 1);
                match event.keystroke.key.as_str() {
                    "left" | "up" => {
                        view.held.cancel();
                        view.selected = view.selected.saturating_sub(1);
                    }
                    "right" | "down" | "tab" => {
                        view.held.cancel();
                        view.selected = (view.selected + 1) % actions.len();
                    }
                    "enter" | "space" => {
                        if let Some(Some(action)) = actions.get(view.selected) {
                            view.held
                                .press(Input::Keyboard, view.selected, action.clone());
                        }
                    }
                    _ => {}
                }
                cx.notify();
            }))
            .on_key_up(cx.listener(|view, event: &KeyUpEvent, _, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space")
                    && let Some(action) = view.held.release(Input::Keyboard, view.selected)
                {
                    view.activate(action);
                }
                cx.notify();
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|view, _, _, cx| {
                    view.held.cancel();
                    cx.notify();
                }),
            )
            .on_mouse_exit(cx.listener(|view, _: &gpui::MouseExitEvent, window, cx| {
                if view.hover.clear() {
                    cx.notify();
                }
                window.defer(cx, clear_pointer_hover);
            }))
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|view, _, _, cx| {
                    view.held.cancel();
                    cx.notify();
                }),
            )
            .child(content)
            .children(self.hover_detail_view(window))
            .children(self.menu_view(cx))
    }
}

fn pointer_can_hover_window(window: &Window) -> bool {
    // On macOS, `Window::is_window_hovered` aliases `is_window_active`, which
    // would suppress hover details in an unfocused floating panel.
    cfg!(target_os = "macos") || window.is_window_hovered()
}

// Temporary GPUI 0.3.0 workaround; tracked for removal by the TODO in crates/corvid-desktop/src/platform/windows_hover.rs.
fn clear_pointer_hover(window: &mut Window, cx: &mut gpui::App) {
    let viewport = gpui::Bounds::new(gpui::Point::default(), window.viewport_size());
    if !viewport.contains(&window.mouse_position()) {
        return;
    }
    window.dispatch_event(
        gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
            position: gpui::point(px(-10_000.), px(-10_000.)),
            pressed_button: None,
            modifiers: window.modifiers(),
        }),
        cx,
    );
    window.refresh();
}
