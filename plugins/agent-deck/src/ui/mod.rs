use crate::app::Session;
use crate::app::signal::Presentation;
use corvid_agent_deck_ui::deck_core::notifications::{Notice, now_ms};
use corvid_agent_deck_ui::deck_core::provider::run_display_name as provider;
use corvid_agent_deck_ui::deck_core::status::{
    StatusColor, binding_label, card_title, connection_text, evidence_label, observation_age,
    placement_label, safe_code, sanitize_display_text, short_id, status,
    working_with_unverified_input,
};
use corvid_agent_deck_ui::deck_core::{
    actions::{Actions, FocusAction},
    gesture::{Gesture, Input},
};
use corvid_companion::RunKey;
use corvid_presentation::ipc::{Display, Link};
use corvid_presentation::model::Snapshot;
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    PresentedBinding, PresentedRun, PresentedRunKey, PresentedSlot, RunAvailability,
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
#[cfg(windows)]
mod pairing;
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
    selected: usize,
    menu: Option<(std::sync::Arc<Snapshot>, PresentedSlot)>,
    view: Display,
    binding: Option<PresentedBinding>,
    section: Section,
    page: u32,
    actions: Actions,
    notifications_seen: u64,
    selected_notice: Option<Notice>,
    catalog_view: crate::runtime::catalog::View,
    deck_order: Vec<RunKey>,
    queue_waiting: usize,
    window: crate::shell::Window,
    window_ready: bool,
    presentation: Option<Presentation>,
    #[cfg(windows)]
    pairing: pairing::Pairing,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Section {
    #[default]
    Slots,
    Overflow,
    History,
    Notifications,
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
            weak.update(cx, |view, _| {
                if view
                    .session
                    .background
                    .view
                    .borrow()
                    .capabilities
                    .status_icon
                    .ready()
                {
                    view.window.hide(window);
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
            binding: None,
            section: Section::Slots,
            page: 0,
            actions: Actions::default(),
            notifications_seen: 0,
            selected_notice: None,
            catalog_view: Default::default(),
            deck_order: Vec::new(),
            queue_waiting: 0,
            window: preferences,
            window_ready: !cfg!(target_os = "linux"),
            presentation: None,
            focus,
            held: Gesture::default(),
            selected: 0,
            menu: None,
            #[cfg(windows)]
            pairing: pairing::Pairing::default(),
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
        let host = self.session.catalog.current_host;
        self.catalog_view = self.session.catalog.views.borrow().clone();
        while let Some(completion) = self.session.catalog.try_completion() {
            self.actions.complete(completion);
        }
        let next = self
            .catalog_view
            .hosts
            .get(&host)
            .or_else(|| {
                host.is_nil()
                    .then(|| self.catalog_view.hosts.values().next())
                    .flatten()
            })
            .map_or_else(Display::default, |host| Display {
                link: host.link,
                snapshot: host.pages.first().cloned(),
                ..Default::default()
            });
        while let Some(completion) = self.session.background.try_completion() {
            self.actions.complete(completion);
        }
        match (&self.view.snapshot, &next.snapshot) {
            (Some(previous), Some(current))
                if next.link == Link::Online
                    && previous.link == current.link
                    && previous.generation() == current.generation() =>
            {
                self.binding
                    .take_if(|binding| !current.contains_binding(binding));
            }
            _ => {
                self.binding = None;
                #[cfg(windows)]
                self.pairing.close();
            }
        }
        self.view = next;
        self.refresh_deck_order();
        let background = self.session.background.view.borrow().clone();
        if background.notifications_open != self.notifications_seen {
            self.notifications_seen = background.notifications_open;
            self.selected_notice = background.selected;
            self.section = Section::Notifications;
            self.window.expanded = true;
        }
        self.actions.expire();
        if self.page >= self.queue_pages() {
            self.set_page(self.queue_pages() - 1);
        }
    }

    fn submit(&mut self, snapshot: &Arc<Snapshot>, body: Body) {
        self.actions
            .send(|id| self.session.catalog.submit(id, snapshot.clone(), body));
    }

    fn set_page(&mut self, page: u32) {
        self.page = page;
    }

    fn ready(&self, snapshot: &Snapshot) -> bool {
        !self.actions.is_pending()
            && self
                .catalog_view
                .hosts
                .get(&snapshot.host)
                .is_some_and(|host| host.accepts(snapshot))
    }

    fn notification_target(&self, key: &PresentedRunKey) -> Option<&Arc<Snapshot>> {
        let host = Uuid::parse_str(&key.host_id).ok()?;
        let snapshot = self.catalog_view.hosts.get(&host)?.pages.first()?;
        snapshot.desktop_run_target(key)?;
        self.ready(snapshot).then_some(snapshot)
    }

    fn focus_run(&mut self, snapshot: Arc<Snapshot>, key: PresentedRunKey, require_card: bool) {
        self.actions
            .send(|id| self.session.catalog.focus(id, snapshot, key, require_card));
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
            self.menu = None;
            self.set_page(0);
        }
        self.update(window, cx);
    }

    fn update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.session.background.view.borrow().notifications_open != self.notifications_seen {
            self.held.cancel();
            self.menu = None;
        }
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
        #[cfg(windows)]
        self.pairing.poll();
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
        match action {
            FocusAction::Desktop(snapshot, key) => self.focus_run(snapshot, key, true),
            FocusAction::Companion(snapshot, body) => {
                self.submit(&snapshot, *body);
            }
        }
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
        self.menu = None;
        self.section = section;
        self.window.expanded = expanded;
        self.set_page(0);
        self.update(window, cx);
    }
}

impl Render for DeckView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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
                if event.keystroke.key == "escape" {
                    view.held.cancel();
                    #[cfg(windows)]
                    if view.pairing.is_open() {
                        view.pairing.close();
                        cx.notify();
                        return;
                    }
                    let menu_closed = view.menu.take().is_some();
                    if menu_closed {
                        view.refresh_view();
                    } else if cfg!(target_os = "macos") {
                        view.window.hide(window);
                    }
                    cx.notify();
                    return;
                }
                #[cfg(windows)]
                if view.pairing.is_open() {
                    view.pairing.key(event, cx);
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
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|view, _, _, cx| {
                    view.held.cancel();
                    cx.notify();
                }),
            )
            .child(content)
            .children(self.menu_view(cx))
    }
}
