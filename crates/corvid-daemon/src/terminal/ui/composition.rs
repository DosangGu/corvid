use std::fmt::Write;
use std::time::Instant;

use super::super::screen::{CellWidth, ScreenSnapshot};
use corvid_core::Viewport;
use corvid_core::layout::{Layout, Location};
use corvid_core::navigation::Rect;
use unicode_width::UnicodeWidthStr;
use uuid::Uuid;

use super::title_motion::{TitleMotion, window};
use super::{navigation, status::clip};
use crate::sync::metadata::DisplayLayout;

pub(in crate::terminal) struct Composition {
    outer: Viewport,
    pub(in crate::terminal) panes: Vec<(Uuid, Rect)>,
    pub(in crate::terminal) split: bool,
    pub(in crate::terminal) tabs: Vec<TabLabel>,
    workspace: Option<WorkspaceLabel>,
    pub(in crate::terminal) tab_mode: bool,
    exit_status: Option<corvid_protocol::wire::TerminalExitStatus>,
}

pub(in crate::terminal) struct TabLabel {
    pub(in crate::terminal) id: Uuid,
    pub(in crate::terminal) rect: Rect,
    number: String,
    title: String,
    active: bool,
    selected: bool,
}

struct WorkspaceLabel {
    id: Uuid,
    host: String,
    title: String,
    width: usize,
}

#[derive(Default)]
pub(in crate::terminal) struct HeaderMotion {
    workspace: TitleMotion,
    tab: TitleMotion,
}

impl TabLabel {
    fn decoration_width(&self) -> usize {
        self.number.len() + usize::from(self.active) * 2 + 1
    }

    fn title_only(&self) -> bool {
        self.selected
            && !self.title.is_empty()
            && usize::from(self.rect.width) <= self.decoration_width()
    }

    fn title_width(&self) -> usize {
        let width = usize::from(self.rect.width);
        if self.title_only() {
            return width;
        }
        width.saturating_sub(self.decoration_width())
    }

    fn paint(&self, ansi: &mut String, motion: Option<&TitleMotion>) {
        let (open, close) = if self.active { ("[", "]") } else { ("", "") };
        let color = if self.selected {
            "\x1b[0;1;7m"
        } else if self.active {
            "\x1b[0;1;36m"
        } else {
            "\x1b[0m"
        };
        let title = motion.map_or_else(
            || window(&self.title, self.title_width(), 0),
            |motion| motion.visible().to_owned(),
        );
        let label = if self.title_only() {
            title
        } else if self.title_width() == 0 || self.title.is_empty() {
            format!("{open}{}{close}", self.number)
        } else if self.active {
            let padding = self.title_width().saturating_sub(title.width());
            format!("{open}{} {title}{:padding$}{close}", self.number, "")
        } else {
            format!("{} {title}", self.number)
        };
        let _ = write!(
            ansi,
            "\x1b[1;{}H{color}{}",
            self.rect.x + 1,
            window(&label, usize::from(self.rect.width), 0),
        );
    }
}

impl Composition {
    pub(in crate::terminal) fn new(
        outer: Viewport,
        layout: &Layout,
        location: Location,
        selected_tab: Option<Uuid>,
        display: Option<&DisplayLayout>,
    ) -> Self {
        let outer = outer.fit_screen();
        let (panes, split) = Self::pane_layout(outer, layout, location);
        let exit_status =
            display.and_then(|display| display.exit_statuses.get(&location.pane).cloned());
        let (workspace, tabs) = top_row(
            layout,
            location,
            outer.cols.get(),
            selected_tab,
            display,
            exit_status.as_ref(),
        );
        Self {
            outer,
            panes,
            split,
            tabs,
            workspace,
            tab_mode: selected_tab.is_some(),
            exit_status,
        }
    }

    pub(in crate::terminal) fn show_tab(&mut self, layout: &Layout, location: Location) {
        (self.panes, self.split) = Self::pane_layout(self.outer, layout, location);
    }

    fn pane_layout(
        outer: Viewport,
        layout: &Layout,
        location: Location,
    ) -> (Vec<(Uuid, Rect)>, bool) {
        let top = u16::from(outer.rows.get() > 2);
        let usable = Rect {
            x: 0,
            y: top,
            width: outer.cols.get(),
            height: outer.rows.get() - top,
        };
        let mut panes = navigation::panes(layout, location, usable);
        let split = top != 0
            && panes.len() > 1
            && panes
                .iter()
                .all(|(_, pane)| pane.width >= 4 && pane.height >= 3);

        if !split {
            panes = vec![(location.pane, usable)];
        }
        (panes, split)
    }

    pub(in crate::terminal) fn body(&self, region: Rect) -> Rect {
        if !self.split {
            return region;
        }
        Rect {
            y: region.y + 1,
            height: region.height - 1,
            width: region.width - u16::from(region.x + region.width < self.outer.cols.get()),
            ..region
        }
    }

    pub(in crate::terminal) fn active_size(&self, location: Location) -> Viewport {
        let pane = self
            .panes
            .iter()
            .find(|(id, _)| *id == location.pane)
            .expect("active pane is present");
        let rect = self.body(pane.1);
        Viewport::new(rect.width, rect.height).expect("pane has a usable area")
    }

    fn animated_tab(&self) -> Option<&TabLabel> {
        self.tabs
            .iter()
            .find(|tab| tab.selected)
            .or_else(|| self.tabs.iter().find(|tab| tab.active))
    }

    pub(in crate::terminal) fn update_header(
        &self,
        motion: &mut HeaderMotion,
        now: Instant,
    ) -> bool {
        if self.panes[0].1.y == 0 && !self.tab_mode {
            return false;
        }
        let workspace = self
            .workspace
            .as_ref()
            .map(|name| (name.id, name.title.as_str(), name.width));
        let tab = self
            .animated_tab()
            .map(|tab| (tab.id, tab.title.as_str(), tab.title_width()));
        let workspace_changed = motion.workspace.update(workspace, now);
        motion.tab.update(tab, now) || workspace_changed
    }

    fn paint_header(&self, ansi: &mut String, motion: &HeaderMotion) {
        if self.panes[0].1.y == 0 && !self.tab_mode {
            return;
        }
        ansi.push_str("\x1b[1;1H\x1b[0m\x1b[2K");
        let workspace_width = if let Some(label) = &self.workspace {
            let _ = write!(
                ansi,
                "\x1b[0;2m{}{}",
                label.host,
                motion.workspace.visible()
            );
            label.host.width() as u16 + label.width as u16
        } else {
            0
        };
        let animated = self.animated_tab().map(|tab| tab.id);
        for tab in &self.tabs {
            tab.paint(ansi, (Some(tab.id) == animated).then_some(&motion.tab));
        }
        if self.tab_mode {
            return;
        }
        let available = self.outer.cols.get().saturating_sub(
            self.tabs
                .last()
                .map_or(workspace_width, |tab| tab.rect.x + tab.rect.width + 1)
                .max(workspace_width),
        );
        if let Some((color, hint)) = right_header_hint(self.exit_status.as_ref(), available) {
            let start = self.outer.cols.get() - hint.width() as u16;
            let _ = write!(ansi, "\x1b[1;{}H{color}{hint}", start + 1);
        }
    }

    pub(in crate::terminal) fn repaint_header(&self, motion: &HeaderMotion) -> String {
        // Preserve cursor state and keep a title in the rightmost column from wrapping.
        let mut ansi = String::from("\x1b7\x1b[?7l");
        self.paint_header(&mut ansi, motion);
        ansi.push_str("\x1b[0m\x1b[?7h\x1b8");
        ansi
    }

    pub(in crate::terminal) fn paint(
        &self,
        location: Location,
        selected: Option<Uuid>,
        display: &DisplayLayout,
        header: &HeaderMotion,
        mut screen: impl FnMut(Uuid) -> Option<std::sync::Arc<ScreenSnapshot>>,
    ) -> String {
        let mut ansi = String::from("\x1b[?6l\x1b[r\x1b[?7l\x1b[?25l\x1b[0m");
        if self.panes[0].1.y != 0 {
            self.paint_header(&mut ansi, header);
        }
        let mut input = None;
        for (ordinal, &(id, region)) in self.panes.iter().enumerate() {
            let body = self.body(region);
            if self.split {
                let active = id == location.pane;
                let (marker, color) = if Some(id) == selected {
                    ("› ", "\x1b[0;1;7m")
                } else if active {
                    ("● ", "\x1b[0;1;36m")
                } else {
                    ("  ", "\x1b[0;2m")
                };
                let fallback = format!("Pane {}", ordinal + 1);
                let title = display
                    .titles
                    .get(&id)
                    .map_or(fallback.as_str(), String::as_str);
                let status = pane_status(display, id);
                let dir = corvid_protocol::execution_context::format_execution_context(
                    display.execution_contexts.get(&id),
                    display.reported_directories.get(&id),
                    host_name(),
                    28,
                )
                .filter(|formatted| !title.contains(formatted.as_str()));
                let vars = display
                    .user_vars
                    .get(&id)
                    .and_then(|vars| corvid_protocol::user_vars::format_user_vars(vars));
                let mut label_parts = Vec::new();
                if let Some(status) = status {
                    label_parts.push(status);
                }
                label_parts.push(title.to_owned());
                if let Some(dir) = dir {
                    label_parts.push(dir);
                }
                if let Some(vars) = vars {
                    label_parts.push(vars);
                }
                let label = format!("{marker}{}", label_parts.join(" · "));
                let label = clip(&label, usize::from(region.width));
                let _ = write!(
                    ansi,
                    "\x1b[{};{}H{color}{label}",
                    region.y + 1,
                    region.x + 1
                );
                let remaining = usize::from(region.width).saturating_sub(label.width());
                if remaining > 0 {
                    let _ = write!(ansi, "\x1b[0m\x1b[{remaining}X");
                }
                if body.width < region.width {
                    for row in body.y..body.y + body.height {
                        let _ = write!(
                            ansi,
                            "\x1b[{};{}H\x1b[0;2m│",
                            row + 1,
                            body.x + body.width + 1
                        );
                    }
                }
            }
            if let Some(screen) = screen(id) {
                draw(&mut ansi, &screen, body);
                if id == location.pane {
                    let (row, col) = screen.cursor_position();
                    let cursor = if screen.application_cursor() {
                        'h'
                    } else {
                        'l'
                    };
                    let keypad = if screen.application_keypad() {
                        '='
                    } else {
                        '>'
                    };
                    let show = if !screen.hide_cursor() && selected.is_none() && !self.tab_mode {
                        'h'
                    } else {
                        'l'
                    };
                    input = Some(format!(
                        "\x1b[?1{cursor}\x1b{keypad}\x1b[{};{}H\x1b[?25{show}",
                        body.y + row.min(body.height - 1) + 1,
                        body.x + col.min(body.width - 1) + 1
                    ));
                }
            } else {
                for row in 0..body.height {
                    let _ = write!(
                        ansi,
                        "\x1b[{};{}H\x1b[0m\x1b[{}X",
                        body.y + row + 1,
                        body.x + 1,
                        body.width
                    );
                }
            }
        }
        if self.panes[0].1.y == 0 && self.tab_mode {
            self.paint_header(&mut ansi, header);
        }
        ansi.push_str("\x1b[0m\x1b[?7h\x1b[?2004h\x1b[?1000h\x1b[?1006h");
        if let Some(input) = input {
            ansi.push_str(&input);
        }
        ansi
    }
}

fn top_row(
    layout: &Layout,
    location: Location,
    width: u16,
    selected_tab: Option<Uuid>,
    display: Option<&DisplayLayout>,
    exit_status: Option<&corvid_protocol::wire::TerminalExitStatus>,
) -> (Option<WorkspaceLabel>, Vec<TabLabel>) {
    let Some(workspace) = layout
        .workspaces
        .iter()
        .find(|ws| ws.id == location.workspace)
    else {
        return (None, Vec::new());
    };
    let reserved_right = if selected_tab.is_some() {
        0
    } else if let Some(status) = exit_status {
        let badge = corvid_protocol::format_exit_badge(status);
        if width >= 72 {
            ((badge.width() + " · Ctrl+] p x close".width() + 1) as u16).min(width / 2)
        } else if width >= 48 {
            ((badge.width() + 1) as u16).min(width / 3)
        } else {
            0
        }
    } else if width >= 48 {
        16
    } else {
        0
    };
    let limit = width.saturating_sub(reserved_right);
    let workspace_label = (width >= 16).then(|| {
        let budget = usize::from(width / 3);
        let host = if width >= 72 {
            host_name()
                .map(|name| format!("{} / ", clip(name, usize::from(width / 8))))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let title = corvid_core::layout::clean_title(&workspace.label);
        let width = title.width().min(budget.saturating_sub(host.width()));
        WorkspaceLabel {
            id: workspace.id,
            host,
            title,
            width,
        }
    });
    let start = workspace_label
        .as_ref()
        .map_or(0, |label| (label.host.width() + label.width + 2) as u16);
    let label_width = usize::from(limit.saturating_sub(start)).clamp(1, 20);
    let mut tabs: Vec<_> = workspace
        .tabs
        .iter()
        .enumerate()
        .map(|(index, tab)| {
            let number = (index + 1).to_string();
            let mut title = corvid_core::layout::clean_title(&tab.label);
            let active = tab.id == location.tab;
            if let Some(display) = display {
                let panes = || {
                    display
                        .layout
                        .locations()
                        .filter(|location| location.tab == tab.id)
                };
                let focused = active || Some(tab.id) == selected_tab;
                let pending =
                    panes().find(|location| display.pending_input_panes.contains(&location.pane));
                let status = if let Some(pending) = pending {
                    if focused {
                        pane_status(display, pending.pane)
                    } else {
                        Some("Needs input".to_owned())
                    }
                } else {
                    panes()
                        .filter_map(|location| display.program_statuses.get(&location.pane))
                        .max_by_key(|status| status.summary_priority())
                        .map(|status| {
                            if focused {
                                status.detail()
                            } else {
                                status.summary()
                            }
                        })
                        .or_else(|| {
                            panes()
                                .find_map(|location| display.exit_statuses.get(&location.pane))
                                .map(corvid_protocol::format_exit_badge)
                        })
                };
                if let Some(status) = status {
                    title = format!("{status} · {title}");
                }
            }
            let size = number.len() + usize::from(active) * 2 + 1 + title.width();
            TabLabel {
                id: tab.id,
                rect: Rect {
                    x: 0,
                    y: 0,
                    width: size.min(label_width) as u16,
                    height: 1,
                },
                number,
                title,
                active,
                selected: Some(tab.id) == selected_tab,
            }
        })
        .collect();
    let anchor = tabs
        .iter()
        .position(|tab| tab.selected)
        .or_else(|| tabs.iter().position(|tab| tab.active))
        .unwrap_or(0);
    let mut first = anchor;
    let mut remaining = limit
        .saturating_sub(start)
        .saturating_sub(tabs.get(anchor).map_or(0, |tab| tab.rect.width));
    while first > 0 {
        let required = tabs[first - 1].rect.width + 2;
        if remaining < required {
            break;
        }
        remaining -= required;
        first -= 1;
    }
    let mut x = start;
    tabs.drain(..first);
    tabs.retain_mut(|tab| {
        if x >= limit {
            return false;
        }
        tab.rect.x = x;
        tab.rect.width = tab.rect.width.min(limit - x);
        x += tab.rect.width + 2;
        true
    });
    (workspace_label, tabs)
}

pub(in crate::terminal) fn pane_status(display: &DisplayLayout, pane: Uuid) -> Option<String> {
    if let Some(exit) = display.exit_statuses.get(&pane) {
        return Some(corvid_protocol::format_exit_badge(exit));
    }
    let status = display.program_statuses.get(&pane);
    if display.pending_input_panes.contains(&pane) {
        return Some(status.map_or_else(
            || "Needs input".to_owned(),
            |status| format!("Needs input · {}", status.detail()),
        ));
    }
    status.map(|status| status.detail())
}

fn right_header_hint(
    exit_status: Option<&corvid_protocol::wire::TerminalExitStatus>,
    available: u16,
) -> Option<(&'static str, String)> {
    let available = usize::from(available);
    if let Some(status) = exit_status {
        let badge = corvid_protocol::format_exit_badge(status);
        let full = format!("{badge} · Ctrl+] p x close");
        if full.width() <= available {
            return Some(("\x1b[0;1;33m", full));
        }
        let compact = format!("{badge} · ^]px");
        if compact.width() <= available {
            return Some(("\x1b[0;1;33m", compact));
        }
        if badge.width() <= available {
            return Some(("\x1b[0;1;33m", badge));
        }
        return None;
    }
    let hint = "Ctrl+] commands";
    (hint.width() <= available).then(|| ("\x1b[0;2m", hint.to_owned()))
}

fn host_name() -> Option<&'static str> {
    static HOST: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    HOST.get_or_init(|| {
        #[cfg(unix)]
        let name = nix::unistd::gethostname()
            .ok()
            .map(|name| name.to_string_lossy().into_owned());
        #[cfg(windows)]
        let name = std::env::var("COMPUTERNAME").ok();
        name.map(|name| corvid_core::layout::clean_title(&name))
            .filter(|name| !name.is_empty())
    })
    .as_deref()
}

fn draw(ansi: &mut String, screen: &ScreenSnapshot, body: Rect) {
    let (rows, cols) = screen.size();
    let width = cols.get().min(body.width);
    for row in 0..rows.get().min(body.height) {
        let mut style = None;
        let mut active_link = None;
        let _ = write!(ansi, "\x1b[{};{}H\x1b[0m", body.y + row + 1, body.x + 1);
        for col in 0..width {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            if cell.width == CellWidth::Continuation {
                continue;
            }
            let next_link = cell.hyperlink();
            if next_link != active_link {
                write_osc8(ansi, next_link);
                active_link = next_link;
            }
            let attrs = cell.style;
            if style != Some(attrs) {
                attrs.paint(ansi);
                style = Some(attrs);
            }
            if cell.has_contents() && (cell.width == CellWidth::Single || col + 1 < width) {
                ansi.extend(
                    cell.contents()
                        .chars()
                        .filter(|ch| !super::super::screen::is_bidi_control(*ch)),
                );
            } else {
                ansi.push(' ');
            }
        }
        if active_link.is_some() {
            write_osc8(ansi, None);
        }
        if width < body.width {
            let _ = write!(ansi, "\x1b[0m\x1b[{}X", body.width - width);
        }
    }
    for row in rows.get().min(body.height)..body.height {
        let _ = write!(
            ansi,
            "\x1b[{};{}H\x1b[0m\x1b[{}X",
            body.y + row + 1,
            body.x + 1,
            body.width
        );
    }
}

fn write_osc8(out: &mut String, link: Option<&corvid_protocol::ansi_screen::Hyperlink>) {
    match link {
        None => out.push_str("\x1b]8;;\x1b\\"),
        Some(link) => {
            out.push_str("\x1b]8;");
            if let Some(id) = &link.id {
                out.push_str("id=");
                out.push_str(id);
            }
            out.push(';');
            out.push_str(&link.uri);
            out.push_str("\x1b\\");
        }
    }
}

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use super::super::handle::PreviewSnapshotReply;

struct WatchedPreview {
    rx: corvid_async::watch::Receiver<u64>,
    seen: Option<u64>,
    last_fetch: Option<std::time::Instant>,
}

pub(in crate::terminal) struct CompositionCache {
    pub(in crate::terminal) header_motion: HeaderMotion,
    pub(in crate::terminal) picker_motion: super::title_motion::TitleMotion,
    pub(in crate::terminal) layout: Option<DisplayLayout>,
    pub(in crate::terminal) visible: Option<Composition>,
    pub(in crate::terminal) pending_layout: Option<Composition>,
    pub(in crate::terminal) active_body: Option<corvid_core::navigation::Rect>,
    pub(in crate::terminal) size: Option<Viewport>,
    pub(in crate::terminal) active: Option<Arc<super::super::screen::ScreenSnapshot>>,
    pub(in crate::terminal) screens: HashMap<Uuid, Arc<super::super::screen::ScreenSnapshot>>,
    watched: HashMap<Uuid, WatchedPreview>,
    pending: Option<(Uuid, std::time::Instant, PreviewSnapshotReply)>,
}

impl CompositionCache {
    pub(in crate::terminal) fn new() -> Self {
        Self {
            header_motion: HeaderMotion::default(),
            picker_motion: super::title_motion::TitleMotion::default(),
            layout: None,
            visible: None,
            pending_layout: None,
            active_body: None,
            size: None,
            active: None,
            screens: HashMap::new(),
            watched: HashMap::new(),
            pending: None,
        }
    }
    pub(in crate::terminal) fn previews(
        &mut self,
        view: &Composition,
        scope: &super::super::launch::LaunchScope,
        location: Location,
        shown_tab: Uuid,
    ) -> bool {
        const PREVIEW_COALESCE: Duration = Duration::from_millis(33);

        let pane_body = |pane| {
            view.panes
                .iter()
                .find(|(id, _)| *id == pane)
                .map(|(_, rect)| view.body(*rect))
        };
        let before = self.screens.len();
        self.screens.retain(|pane, screen| {
            pane_body(*pane).is_some_and(|body| {
                let (rows, cols) = screen.size();
                cols.get() <= body.width && rows.get() <= body.height
            })
        });
        let mut changed = before != self.screens.len();
        if !view.split && shown_tab == location.tab {
            self.pending = None;
            self.watched.clear();
            return changed;
        }
        if let Some((pane, until, mut pending)) = self.pending.take()
            && let Some(body) = pane_body(pane)
        {
            match pending.try_recv() {
                Ok(Ok((viewport, screen))) => {
                    // Each cached preview occupies at most its rendered area.
                    // Reading a wider preview neither resizes nor retains a full copy of that PTY.
                    let cols = viewport.cols.get().min(body.width);
                    let rows = viewport.rows.get().min(body.height);
                    let clip = Viewport::new(cols, rows).expect("composition has a usable body");
                    let screen = if clip != viewport {
                        Arc::new(screen.clipped(clip))
                    } else {
                        screen
                    };
                    if self
                        .screens
                        .get(&pane)
                        .is_none_or(|previous| !screen.matches(previous))
                    {
                        self.screens.insert(pane, screen);
                        changed = true;
                    }
                }
                Err(corvid_async::oneshot::error::TryRecvError::Empty)
                    if std::time::Instant::now() < until =>
                {
                    self.pending = Some((pane, until, pending))
                }
                _ => {
                    changed |= self.screens.remove(&pane).is_some();
                }
            }
        }
        if let Some(mut handles) = scope
            .registry
            .request(move |registry| registry.preview_handles(location, shown_tab))
        {
            handles.retain(|(pane, _)| pane_body(*pane).is_some());
            let before = self.screens.len();
            self.screens
                .retain(|pane, _| handles.iter().any(|(id, _)| id == pane));
            changed |= before != self.screens.len();
            self.watched
                .retain(|pane, _| handles.iter().any(|(id, _)| id == pane));
            for (pane, handle) in &handles {
                self.watched.entry(*pane).or_insert_with(|| WatchedPreview {
                    rx: handle.screen_version(),
                    seen: None,
                    last_fetch: None,
                });
            }
            if self.pending.is_none() {
                let now = std::time::Instant::now();
                let next = handles.into_iter().find(|(pane, _)| {
                    self.watched.get(pane).is_some_and(|entry| {
                        let current = *entry.rx.borrow();
                        entry.seen != Some(current)
                            && entry
                                .last_fetch
                                .is_none_or(|last| now.duration_since(last) >= PREVIEW_COALESCE)
                    })
                });
                if let Some((pane, handle)) = next
                    && let Some(reply) = handle.try_preview_snapshot()
                {
                    if let Some(entry) = self.watched.get_mut(&pane) {
                        entry.seen = Some(*entry.rx.borrow());
                        entry.last_fetch = Some(now);
                    }
                    self.pending = Some((pane, now + corvid_protocol::COMMAND_TIMEOUT, reply));
                }
            }
        }
        changed
    }
}

impl super::super::lease::Lease {
    pub(in crate::terminal) fn paint_composition(
        &mut self,
        terminal: &mut super::super::worker::Running,
        scope: &super::super::launch::LaunchScope,
        now: std::time::Instant,
    ) -> anyhow::Result<Option<(String, super::super::lease::LastFrame)>> {
        let cache = self.composition.as_mut().expect("composition enabled");
        let display = scope.metadata.display();
        let selected_tab = match self.overlay {
            Some(super::navigation::Overlay::Tabs(id)) => Some(id),
            _ => None,
        };
        let mut view = Composition::new(
            self.viewport.outer,
            &display.layout,
            self.location,
            selected_tab,
            Some(&display),
        );
        let size = view.active_size(self.location);
        let preview = selected_tab
            .filter(|tab| *tab != self.location.tab)
            .and_then(|tab| {
                display
                    .layout
                    .locate(Some(self.location.workspace), Some(tab))
            });
        if let Some(location) = preview {
            view.show_tab(&display.layout, location);
        }
        let layout_changed = cache.layout.as_ref().is_none_or(|old| {
            !Arc::ptr_eq(&old.layout, &display.layout)
                || !Arc::ptr_eq(&old.program_statuses, &display.program_statuses)
                || !Arc::ptr_eq(&old.exit_statuses, &display.exit_statuses)
                || !Arc::ptr_eq(&old.reported_directories, &display.reported_directories)
                || !Arc::ptr_eq(&old.execution_contexts, &display.execution_contexts)
                || !Arc::ptr_eq(&old.user_vars, &display.user_vars)
                || !Arc::ptr_eq(&old.pending_input_panes, &display.pending_input_panes)
        });
        if cache.size != Some(size) && !terminal.session.paste_pending() && self.paste.is_none() {
            terminal.resize(size)?;
            cache.size = Some(size);
            terminal.dirty = true;
        }
        let shown_tab = preview.map_or(self.location.tab, |location| location.tab);
        let preview_changed = cache.previews(&view, scope, self.location, shown_tab);
        if let Some(editor) = &self.naming {
            self.navigation_dirty |= editor.dirty;
        }
        let header_changed = view.update_header(&mut cache.header_motion, now);
        let picker = self.overlay.as_ref();
        let picker_target =
            picker.and_then(|overlay| overlay.title_target(&display.layout, self.viewport.outer));
        let picker_changed = cache.picker_motion.update(picker_target, now);
        if let Some(history) = &self.history {
            if !self.navigation_dirty
                && !layout_changed
                && matches!(self.previous, Some(super::super::lease::LastFrame::History))
            {
                return Ok(None);
            }
            let rect = view
                .panes
                .iter()
                .find(|(pane, _)| *pane == self.location.pane)
                .map(|(_, rect)| view.body(*rect))
                .unwrap_or_else(|| corvid_core::navigation::Rect {
                    x: 0,
                    y: 0,
                    width: self.viewport.outer.cols.get(),
                    height: self.viewport.outer.rows.get(),
                });
            let mut ansi = view.paint(
                self.location,
                None,
                &display,
                &cache.header_motion,
                |pane| {
                    if pane == self.location.pane {
                        cache.active.clone()
                    } else {
                        cache.screens.get(&pane).cloned()
                    }
                },
            );
            ansi.push_str(&history.paint(rect));
            cache.layout = Some(display);
            cache.pending_layout = Some(view);
            self.navigation_dirty = false;
            return Ok(Some((ansi, super::super::lease::LastFrame::History)));
        }
        if !terminal.dirty
            && !layout_changed
            && !preview_changed
            && !self.navigation_dirty
            && self.previous.is_some()
        {
            let mut ansi = if header_changed {
                view.repaint_header(&cache.header_motion)
            } else {
                String::new()
            };
            if picker_changed && let Some(overlay) = picker {
                let plugin_commands = scope.plugin_commands();
                let recent_commands = scope.metadata.recent_commands();
                ansi.push_str(&overlay.paint(
                    &display.layout,
                    self.location,
                    self.keymap,
                    &plugin_commands,
                    &recent_commands,
                    self.viewport.outer,
                    &cache.picker_motion,
                ));
            }
            return Ok(
                (!ansi.is_empty()).then_some((ansi, super::super::lease::LastFrame::Composition))
            );
        }
        if terminal.dirty || cache.active.is_none() {
            let (ansi, snapshot) = terminal.session.render(None, size, None)?;
            cache.active = Some(Arc::from(snapshot.unwrap_or_else(|| {
                Box::new(super::super::screen::ScreenSnapshot::from_ansi(
                    size,
                    ansi.as_bytes(),
                    None,
                ))
            })));
        }
        let selected = match &self.overlay {
            Some(super::navigation::Overlay::Panes(id)) => Some(*id),
            _ => None,
        };
        let mut ansi = view.paint(
            self.location,
            selected,
            &display,
            &cache.header_motion,
            |pane| {
                if pane == self.location.pane {
                    cache.active.clone()
                } else {
                    cache.screens.get(&pane).cloned()
                }
            },
        );
        if let Some(editor) = &mut self.naming {
            ansi.push_str(&editor.paint(self.viewport.outer));
            editor.dirty = false;
        } else if let Some(overlay) = &self.overlay {
            let plugin_commands = scope.plugin_commands();
            let recent_commands = scope.metadata.recent_commands();
            ansi.push_str(&overlay.paint(
                &display.layout,
                self.location,
                self.keymap,
                &plugin_commands,
                &recent_commands,
                self.viewport.outer,
                &cache.picker_motion,
            ));
        } else if self.leader.is_some() {
            let parts: Vec<String> = corvid_core::navigation::leader_summary_hints()
                .iter()
                .map(|hint| format!("{} {}", hint.keys, hint.label))
                .collect();
            ansi.push_str(&super::navigation::paint_lines(
                self.viewport.outer,
                &[parts.join(" · ")],
            ));
        } else if let Some(notice) = &self.notice {
            ansi.push_str(&super::navigation::paint_lines(
                self.viewport.outer,
                std::slice::from_ref(&notice.text),
            ));
        }
        cache.layout = Some(display);
        cache.pending_layout = Some(view);
        cache.active_body = if preview.is_some() {
            None
        } else {
            cache.pending_layout.as_ref().and_then(|layout| {
                layout
                    .panes
                    .iter()
                    .find(|(pane, _)| *pane == self.location.pane)
                    .map(|(_, rect)| layout.body(*rect))
            })
        };
        self.navigation_dirty = false;
        Ok(Some((ansi, super::super::lease::LastFrame::Composition)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn header_motion_preserves_the_tab_hitboxes_and_terminal_cursor() {
        let outer = Viewport::new(44, 12).unwrap();
        let mut layout = Layout::empty_terminal();
        let location = layout.primary().unwrap();
        layout.workspaces[0].label = "workspace-review-WEST".into();
        layout.workspaces[0].tabs[0].label = "shared-prefix-한글-TAIL".into();
        layout.add_tab(location.workspace, "Run".into()).unwrap();
        let view = Composition::new(outer, &layout, location, None, None);
        let start = Instant::now();
        let mut motion = HeaderMotion::default();
        assert!(view.update_header(&mut motion, start));
        let mut terminal = vt100::Parser::new(outer.rows, outer.cols, 0);
        let mut frame = String::from("\x1b[?7l");
        view.paint_header(&mut frame, &motion);
        frame.push_str("\x1b[?7h\x1b[3;4H\x1b[31m");
        terminal.process(frame.as_bytes());
        let hitboxes = view
            .tabs
            .iter()
            .map(|tab| (tab.id, tab.rect))
            .collect::<Vec<_>>();
        let before = terminal.screen().contents();
        assert!(before.contains("[1 shared-prefix"));

        assert!(view.update_header(&mut motion, start + Duration::from_millis(2000)));
        let patch = view.repaint_header(&motion);
        assert!(!patch.contains("\x1b[2J"));
        terminal.process(patch.as_bytes());
        assert!(terminal.screen().contents().contains("TAIL]"));
        assert_eq!(terminal.screen().cursor_position(), (2, 3));
        assert_eq!(terminal.screen().fgcolor(), vt100::Color::Idx(1));
        assert_eq!(
            hitboxes,
            view.tabs
                .iter()
                .map(|tab| (tab.id, tab.rect))
                .collect::<Vec<_>>(),
        );
    }

    #[test]
    fn draw_emits_and_closes_osc8_hyperlinks_at_row_boundaries() {
        let viewport = Viewport::new(8, 2).unwrap();
        let screen = ScreenSnapshot::from_ansi(
            viewport,
            b"\x1b]8;id=p1;https://example.test\x1b\\linktext\r\nplain",
            None,
        );
        let mut ansi = String::new();
        draw(
            &mut ansi,
            &screen,
            Rect {
                x: 0,
                y: 0,
                width: 6,
                height: 2,
            },
        );
        assert!(
            ansi.contains("\x1b]8;id=p1;https://example.test\x1b\\\x1b[0mlinkte\x1b]8;;\x1b\\")
        );
    }

    #[test]
    fn composition_paint_clears_stale_pane_content_without_clear_screen() {
        let outer = Viewport::new(20, 6).unwrap();
        let layout = Layout::empty_terminal();
        let location = layout.primary().unwrap();
        let view = Composition::new(outer, &layout, location, None, None);
        let display = DisplayLayout {
            layout: std::sync::Arc::new(layout),
            titles: Default::default(),
            program_statuses: Default::default(),
            exit_statuses: Default::default(),
            program_resumes: Default::default(),
            reported_directories: Default::default(),
            execution_contexts: Default::default(),
            user_vars: Default::default(),
            pending_input_panes: Default::default(),
        };
        let motion = HeaderMotion::default();
        let mut terminal = vt100::Parser::new(outer.rows, outer.cols, 0);
        terminal.process(b"\x1b[3;1Hstale-row-3\x1b[5;1Hstale-row-5");

        let ansi = view.paint(location, None, &display, &motion, |_| None);
        assert!(!ansi.contains("\x1b[2J"));
        terminal.process(ansi.as_bytes());
        assert!(!terminal.screen().contents().contains("stale"));
    }
}
