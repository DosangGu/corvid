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
            width: region.width - u16::from(region.x + region.width < self.outer.cols.get()),
            height: region.height - u16::from(region.y + region.height < self.outer.rows.get()),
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
        hide_cursor: bool,
        display: &DisplayLayout,
        header: &HeaderMotion,
        mut screen: impl FnMut(Uuid) -> Option<std::sync::Arc<ScreenSnapshot>>,
    ) -> String {
        let mut ansi = String::from("\x1b[?6l\x1b[r\x1b[?7l\x1b[?25l\x1b[0m");
        if self.panes[0].1.y != 0 {
            self.paint_header(&mut ansi, header);
        }
        let focused_pane = selected.or_else(|| {
            self.panes
                .iter()
                .any(|(id, _)| *id == location.pane)
                .then_some(location.pane)
        });
        let mut input = None;
        for &(id, region) in &self.panes {
            let body = self.body(region);
            let dimmed = self.split && focused_pane.is_some_and(|focused| focused != id);
            if let Some(screen) = screen(id) {
                draw(&mut ansi, &screen, body, dimmed);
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
                    let show = if !screen.hide_cursor()
                        && !hide_cursor
                        && selected.is_none()
                        && !self.tab_mode
                    {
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
            } else if let Some(spec) = display.layout.plugin_pane(Location {
                pane: id,
                ..location
            }) {
                paint_plugin_pane_placeholder(&mut ansi, body, spec, id == location.pane, dimmed);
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
        if self.split {
            self.paint_dividers(&mut ansi, selected);
            if let Some(target_id) = selected {
                self.paint_pane_mode_badge(&mut ansi, target_id, display);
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

    fn paint_dividers(&self, ansi: &mut String, selected: Option<Uuid>) {
        let cols = usize::from(self.outer.cols.get());
        let rows = usize::from(self.outer.rows.get());
        let mut divider = vec![false; cols * rows];
        for &(_, region) in &self.panes {
            let body = self.body(region);
            if body.width < region.width {
                let x = usize::from(body.x + body.width);
                for y in usize::from(region.y)..usize::from(region.y + region.height) {
                    divider[y * cols + x] = true;
                }
            }
            if body.height < region.height {
                let y = usize::from(body.y + body.height);
                for x in usize::from(region.x)..usize::from(region.x + region.width) {
                    divider[y * cols + x] = true;
                }
            }
        }
        let selected_body = selected.and_then(|target| {
            self.panes
                .iter()
                .find(|(id, _)| *id == target)
                .map(|(_, region)| self.body(*region))
        });
        let has_divider = |x: usize, y: usize| divider[y * cols + x];
        let mut current_color = "";
        let mut cursor: Option<(usize, usize)> = None;
        for y in 0..rows {
            for x in 0..cols {
                if !has_divider(x, y) {
                    continue;
                }
                let up = y > 0 && has_divider(x, y - 1);
                let down = y + 1 < rows && has_divider(x, y + 1);
                let left = x > 0 && has_divider(x - 1, y);
                let right = x + 1 < cols && has_divider(x + 1, y);
                let glyph = box_drawing_glyph(up, down, left, right);
                let touches_selected = selected_body.is_some_and(|body| {
                    let min_x = usize::from(body.x).saturating_sub(1);
                    let max_x = usize::from(body.x + body.width);
                    let min_y = usize::from(body.y).saturating_sub(1);
                    let max_y = usize::from(body.y + body.height);
                    (min_x..=max_x).contains(&x) && (min_y..=max_y).contains(&y)
                });
                let color = if touches_selected {
                    "\x1b[0;1;36m"
                } else {
                    "\x1b[0;2m"
                };
                if cursor != Some((x, y)) {
                    let _ = write!(ansi, "\x1b[{};{}H", y + 1, x + 1);
                }
                if color != current_color {
                    ansi.push_str(color);
                    current_color = color;
                }
                ansi.push(glyph);
                cursor = Some((x + 1, y));
            }
        }
    }

    fn paint_pane_mode_badge(&self, ansi: &mut String, target_id: Uuid, display: &DisplayLayout) {
        let Some((ordinal, &(_, region))) = self
            .panes
            .iter()
            .enumerate()
            .find(|(_, (id, _))| *id == target_id)
        else {
            return;
        };
        let body = self.body(region);
        let title = display
            .titles
            .get(&target_id)
            .map(|raw| corvid_core::layout::clean_title(raw))
            .filter(|title| !title.is_empty());
        let label = match title {
            Some(title) => format!(" › Pane {} · {title} ", ordinal + 1),
            None => format!(" › Pane {} ", ordinal + 1),
        };
        let badge = clip(&label, usize::from(body.width));
        let _ = write!(
            ansi,
            "\x1b[{};{}H\x1b[0;1;7m{badge}\x1b[0m",
            body.y + 1,
            body.x + 1
        );
    }
}

fn box_drawing_glyph(up: bool, down: bool, left: bool, right: bool) -> char {
    match (up, down, left, right) {
        (true, true, true, true) => '┼',
        (true, true, true, false) => '┤',
        (true, true, false, true) => '├',
        (true, false, true, true) => '┴',
        (false, true, true, true) => '┬',
        (true, false, true, false) => '┘',
        (true, false, false, true) => '└',
        (false, true, true, false) => '┐',
        (false, true, false, true) => '┌',
        (true, _, false, false) | (false, true, false, false) => '│',
        (false, false, true, _) | (false, false, false, true) => '─',
        (false, false, false, false) => '│',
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
                let exit_badge = display
                    .layout
                    .locations()
                    .filter(|location| location.tab == tab.id)
                    .find_map(|location| display.exit_statuses.get(&location.pane))
                    .map(corvid_protocol::format_exit_badge);
                if let Some(badge) = exit_badge {
                    title = format!("{badge} · {title}");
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

pub(in crate::terminal) fn pane_exit_status(display: &DisplayLayout, pane: Uuid) -> Option<String> {
    display
        .exit_statuses
        .get(&pane)
        .map(corvid_protocol::format_exit_badge)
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

fn draw(ansi: &mut String, screen: &ScreenSnapshot, body: Rect, dimmed: bool) {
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
            let mut attrs = cell.style;
            if dimmed {
                attrs.dim = true;
                attrs.bold = false;
            }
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
                || !Arc::ptr_eq(&old.exit_statuses, &display.exit_statuses)
                || (matches!(self.overlay, Some(super::navigation::Overlay::Panes(_)))
                    && !Arc::ptr_eq(&old.titles, &display.titles))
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
                true,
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
                    self.palette_shortcut_hint.as_deref(),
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
        let hide_cursor = self.naming.is_some()
            || self.overlay.is_some()
            || self.leader.is_some()
            || self.notice.is_some();
        let mut ansi = view.paint(
            self.location,
            selected,
            hide_cursor,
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
                self.palette_shortcut_hint.as_deref(),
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

pub(crate) fn render_plugin_tui_frame(
    outer: Viewport,
    location: Location,
    display: &DisplayLayout,
    sibling_screens: &std::collections::HashMap<Uuid, std::sync::Arc<ScreenSnapshot>>,
) -> Vec<u8> {
    let view = Composition::new(outer, &display.layout, location, None, Some(display));
    let header = HeaderMotion::default();
    view.paint(location, None, true, display, &header, |id| {
        sibling_screens.get(&id).cloned()
    })
    .into_bytes()
}

fn paint_plugin_pane_placeholder(
    ansi: &mut String,
    body: Rect,
    spec: &corvid_core::layout::PluginPaneSpec,
    focused: bool,
    dimmed: bool,
) {
    for row in 0..body.height {
        let _ = write!(
            ansi,
            "\x1b[{};{}H\x1b[0m\x1b[{}X",
            body.y + row + 1,
            body.x + 1,
            body.width
        );
    }
    let width = usize::from(body.width);
    let height = usize::from(body.height);
    if width < 4 || height == 0 {
        return;
    }
    let title = spec
        .title
        .as_deref()
        .filter(|t| !t.is_empty())
        .unwrap_or(spec.view_kind.as_str());
    let title = corvid_core::layout::clean_title(title);
    let subtitle = format!("{} · {}", spec.plugin_id, spec.view_kind);
    let status_summary = spec
        .status_summary
        .as_deref()
        .map(corvid_core::layout::clean_title)
        .filter(|s| !s.is_empty());
    let mut lines: Vec<(&str, String)> = Vec::with_capacity(5);
    let title_style = if dimmed { "\x1b[0;2m" } else { "\x1b[0;1;36m" };
    let muted_style = "\x1b[0;2m";
    let status_style = if dimmed { "\x1b[0;2m" } else { "\x1b[0m" };
    lines.push((title_style, title));
    if height >= 2 {
        lines.push((muted_style, subtitle));
    }
    if height >= 3
        && let Some(summary) = status_summary
    {
        lines.push((status_style, summary));
    }
    if height >= 4 {
        lines.push((
            muted_style,
            "Plugin pane · rendered in Corvid Desktop".to_owned(),
        ));
    }
    if focused && height >= 5 {
        lines.push((
            muted_style,
            "Ctrl+] p switch/close · Ctrl+] t tabs · Ctrl+] q detach".to_owned(),
        ));
    }
    let start_row = height.saturating_sub(lines.len()) / 2;
    for (idx, (style, text)) in lines.iter().enumerate() {
        let row = start_row + idx;
        if row >= height {
            break;
        }
        let clipped = clip(text, width);
        let col = width.saturating_sub(clipped.width()) / 2;
        let _ = write!(
            ansi,
            "\x1b[{};{}H{style}{clipped}\x1b[0m",
            body.y as usize + row + 1,
            body.x as usize + col + 1,
        );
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
            false,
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
            processes: Default::default(),
        };
        let motion = HeaderMotion::default();
        let mut terminal = vt100::Parser::new(outer.rows, outer.cols, 0);
        terminal.process(b"\x1b[3;1Hstale-row-3\x1b[5;1Hstale-row-5");

        let ansi = view.paint(location, None, false, &display, &motion, |_| None);
        assert!(!ansi.contains("\x1b[2J"));
        terminal.process(ansi.as_bytes());
        assert!(!terminal.screen().contents().contains("stale"));
    }

    #[test]
    fn split_composition_draws_dividers_without_pane_headers_and_dims_inactive_panes() {
        let outer = Viewport::new(40, 9).unwrap();
        let mut layout = Layout::empty_terminal();
        let first = layout.primary().unwrap();
        let second = layout
            .split_pane(first, corvid_core::layout::Axis::Horizontal)
            .unwrap();
        let third = layout
            .split_pane(second, corvid_core::layout::Axis::Vertical)
            .unwrap();
        let mut titles = std::collections::HashMap::new();
        titles.insert(first.pane, "Editor".to_owned());
        titles.insert(second.pane, "Server".to_owned());
        titles.insert(third.pane, "Logs".to_owned());
        let display = DisplayLayout {
            layout: std::sync::Arc::new(layout.clone()),
            titles: std::sync::Arc::new(titles),
            program_statuses: Default::default(),
            exit_statuses: Default::default(),
            program_resumes: Default::default(),
            reported_directories: Default::default(),
            execution_contexts: Default::default(),
            user_vars: Default::default(),
            processes: Default::default(),
        };
        let motion = HeaderMotion::default();
        let view = Composition::new(outer, &layout, second, None, Some(&display));

        assert_eq!(
            view.panes,
            vec![
                (
                    first.pane,
                    Rect {
                        x: 0,
                        y: 1,
                        width: 20,
                        height: 8,
                    },
                ),
                (
                    second.pane,
                    Rect {
                        x: 20,
                        y: 1,
                        width: 20,
                        height: 4,
                    },
                ),
                (
                    third.pane,
                    Rect {
                        x: 20,
                        y: 5,
                        width: 20,
                        height: 4,
                    },
                ),
            ]
        );
        // Bodies reserve only internal divider columns/rows, with no top header row or outer borders.
        assert_eq!(
            view.body(view.panes[0].1),
            Rect {
                x: 0,
                y: 1,
                width: 19,
                height: 8,
            }
        );
        assert_eq!(
            view.body(view.panes[1].1),
            Rect {
                x: 20,
                y: 1,
                width: 20,
                height: 3,
            }
        );
        assert_eq!(
            view.body(view.panes[2].1),
            Rect {
                x: 20,
                y: 5,
                width: 20,
                height: 4,
            }
        );

        let left_screen = Arc::new(ScreenSnapshot::from_ansi(
            Viewport::new(19, 8).unwrap(),
            b"\x1b[1mLEFT\x1b[0m",
            None,
        ));
        let top_right_screen = Arc::new(ScreenSnapshot::from_ansi(
            Viewport::new(20, 3).unwrap(),
            b"\x1b[1mTOP\x1b[0m",
            None,
        ));
        let bottom_right_screen = Arc::new(ScreenSnapshot::from_ansi(
            Viewport::new(20, 4).unwrap(),
            b"BOT",
            None,
        ));

        let ansi = view.paint(second, None, false, &display, &motion, |id| {
            if id == first.pane {
                Some(Arc::clone(&left_screen))
            } else if id == second.pane {
                Some(Arc::clone(&top_right_screen))
            } else {
                Some(Arc::clone(&bottom_right_screen))
            }
        });
        assert!(!ansi.contains("Editor"));
        assert!(!ansi.contains("Server"));
        assert!(!ansi.contains("Logs"));
        // Inactive panes emit SGR dim without bold; active pane preserves bold without dim.
        assert!(ansi.contains("\x1b[2;1H\x1b[0m\x1b[0;2mL"));
        assert!(ansi.contains("\x1b[2;21H\x1b[0m\x1b[0;1mT"));
        assert!(ansi.contains("\x1b[6;21H\x1b[0m\x1b[0;2mB"));

        let mut terminal = vt100::Parser::new(outer.rows, outer.cols, 0);
        terminal.process(ansi.as_bytes());
        let rows: Vec<String> = terminal
            .screen()
            .contents()
            .lines()
            .map(str::to_owned)
            .collect();
        // Divider col 19 has │, and junction at (col 19, row 4) has ├ connecting to ─ across cols 20..39.
        assert_eq!(rows[1].chars().nth(19), Some('│'));
        assert_eq!(rows[4].chars().nth(19), Some('├'));
        assert_eq!(rows[4].chars().nth(20), Some('─'));
        assert_eq!(rows[4].chars().nth(39), Some('─'));
        assert_eq!(rows[5].chars().nth(19), Some('│'));

        // Pane mode highlights adjacent dividers around the selected pane and paints its badge.
        let pane_mode_ansi = view.paint(second, Some(third.pane), false, &display, &motion, |id| {
            if id == first.pane {
                Some(Arc::clone(&left_screen))
            } else if id == second.pane {
                Some(Arc::clone(&top_right_screen))
            } else {
                Some(Arc::clone(&bottom_right_screen))
            }
        });
        assert!(pane_mode_ansi.contains("\x1b[0;1;36m"));
        assert!(pane_mode_ansi.contains("\x1b[6;21H\x1b[0;1;7m › Pane 3 · Logs \x1b[0m"));
        // Selected pane becomes undimmed while active-but-unselected pane is dimmed.
        assert!(pane_mode_ansi.contains("\x1b[2;21H\x1b[0m\x1b[0;2mT"));
        assert!(!pane_mode_ansi.contains("\x1b[6;21H\x1b[0m\x1b[0;2mB"));

        // Previewing another split tab keeps all panes in that tab undimmed.
        let mut preview_layout = layout;
        let other = preview_layout
            .add_tab(first.workspace, "Other".into())
            .unwrap();
        let other_view = Composition::new(
            outer,
            &preview_layout,
            first,
            Some(other.tab),
            Some(&display),
        );
        let preview_ansi = other_view.paint(other, None, false, &display, &motion, |id| {
            if id == first.pane {
                Some(Arc::clone(&left_screen))
            } else {
                None
            }
        });
        assert!(preview_ansi.contains("\x1b[2;1H\x1b[0m\x1b[0;1mL"));
    }

    #[test]
    fn split_composition_renders_cross_junction_for_2x2_grid() {
        let outer = Viewport::new(20, 9).unwrap();
        let mut layout = Layout::empty_terminal();
        let top_left = layout.primary().unwrap();
        let bottom_left = layout
            .split_pane(top_left, corvid_core::layout::Axis::Vertical)
            .unwrap();
        let top_right = layout
            .split_pane(top_left, corvid_core::layout::Axis::Horizontal)
            .unwrap();
        let _bottom_right = layout
            .split_pane(bottom_left, corvid_core::layout::Axis::Horizontal)
            .unwrap();
        let display = DisplayLayout {
            layout: std::sync::Arc::new(layout.clone()),
            titles: Default::default(),
            program_statuses: Default::default(),
            exit_statuses: Default::default(),
            program_resumes: Default::default(),
            reported_directories: Default::default(),
            execution_contexts: Default::default(),
            user_vars: Default::default(),
            processes: Default::default(),
        };
        let view = Composition::new(outer, &layout, top_right, None, Some(&display));
        let ansi = view.paint(
            top_right,
            None,
            false,
            &display,
            &HeaderMotion::default(),
            |_| None,
        );
        let mut terminal = vt100::Parser::new(outer.rows, outer.cols, 0);
        terminal.process(ansi.as_bytes());
        let rows: Vec<String> = terminal
            .screen()
            .contents()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(rows[4].chars().nth(9), Some('┼'));
        assert_eq!(rows[1].chars().nth(9), Some('│'));
        assert_eq!(rows[4].chars().next(), Some('─'));
        assert_eq!(rows[4].chars().nth(19), Some('─'));
        assert_eq!(rows[8].chars().nth(9), Some('│'));
    }

    #[test]
    fn composition_paint_hides_cursor_when_overlay_hides_it() {
        let outer = Viewport::new(20, 6).unwrap();
        let layout = Layout::empty_terminal();
        let location = layout.primary().unwrap();
        let view = Composition::new(outer, &layout, location, None, None);
        let screen = Arc::new(ScreenSnapshot::from_ansi(
            Viewport::new(20, 5).unwrap(),
            b"prompt> ",
            None,
        ));
        assert!(!screen.hide_cursor());
        let display = DisplayLayout {
            layout: std::sync::Arc::new(layout),
            titles: Default::default(),
            program_statuses: Default::default(),
            exit_statuses: Default::default(),
            program_resumes: Default::default(),
            reported_directories: Default::default(),
            execution_contexts: Default::default(),
            user_vars: Default::default(),
            processes: Default::default(),
        };
        let motion = HeaderMotion::default();

        let visible = view.paint(location, None, false, &display, &motion, |_| {
            Some(Arc::clone(&screen))
        });
        assert!(visible.contains("\x1b[?25h"));

        let hidden = view.paint(location, None, true, &display, &motion, |_| {
            Some(Arc::clone(&screen))
        });
        assert!(!hidden.contains("\x1b[?25h"));
        assert!(hidden.contains("\x1b[?25l"));
    }

    #[test]
    fn composition_tab_and_pane_headers_ignore_program_status_and_show_exit_badge() {
        let outer = Viewport::new(60, 6).unwrap();
        let layout = Layout::empty_terminal();
        let location = layout.primary().unwrap();
        let mut program_statuses = std::collections::HashMap::new();
        program_statuses.insert(
            location.pane,
            corvid_protocol::wire::ProgramStatus {
                phase: corvid_protocol::wire::ProgramPhase::Working as i32,
                app: "claude".into(),
                ..Default::default()
            },
        );
        let running_display = DisplayLayout {
            layout: Arc::new(layout.clone()),
            titles: Default::default(),
            program_statuses: Arc::new(program_statuses),
            exit_statuses: Default::default(),
            program_resumes: Default::default(),
            reported_directories: Default::default(),
            execution_contexts: Default::default(),
            user_vars: Default::default(),
            processes: Default::default(),
        };
        let running_view = Composition::new(outer, &layout, location, None, Some(&running_display));
        assert_eq!(running_view.tabs[0].title, "Shell");
        assert_eq!(pane_exit_status(&running_display, location.pane), None);

        let mut exit_statuses = std::collections::HashMap::new();
        exit_statuses.insert(
            location.pane,
            corvid_protocol::wire::TerminalExitStatus {
                exit_code: 7,
                signal: None,
            },
        );
        let exited_display = DisplayLayout {
            exit_statuses: Arc::new(exit_statuses),
            ..running_display
        };
        let exited_view = Composition::new(outer, &layout, location, None, Some(&exited_display));
        assert_eq!(exited_view.tabs[0].title, "Exited (7) · Shell");
        assert_eq!(
            pane_exit_status(&exited_display, location.pane).as_deref(),
            Some("Exited (7)")
        );
    }

    #[test]
    fn composition_paints_plugin_pane_placeholder_standalone_and_split() {
        let spec = corvid_core::layout::PluginPaneSpec {
            plugin_id: "corvid.code-reader".into(),
            view_kind: "code_reader".into(),
            title: Some("Code Reader".into()),
            state_json: None,
            status_summary: Some("Reading src/lib.rs · Step 2/4".into()),
        };
        let mut layout = Layout::empty_terminal();
        let term_loc = layout.primary().unwrap();
        let plugin_loc = layout
            .split_plugin_pane(term_loc, corvid_core::layout::Axis::Horizontal, spec)
            .unwrap();
        let display = DisplayLayout {
            layout: Arc::new(layout.clone()),
            titles: Default::default(),
            program_statuses: Default::default(),
            exit_statuses: Default::default(),
            program_resumes: Default::default(),
            reported_directories: Default::default(),
            execution_contexts: Default::default(),
            user_vars: Default::default(),
            processes: Default::default(),
        };
        let outer = Viewport::new(100, 12).unwrap();
        let view = Composition::new(outer, &layout, plugin_loc, None, Some(&display));
        let screen = Arc::new(ScreenSnapshot::from_ansi(
            Viewport::new(50, 11).unwrap(),
            b"agent>",
            None,
        ));
        let ansi = view.paint(
            plugin_loc,
            None,
            false,
            &display,
            &HeaderMotion::default(),
            |id| (id == term_loc.pane).then(|| Arc::clone(&screen)),
        );
        assert!(ansi.contains("Code Reader"));
        assert!(ansi.contains("corvid.code-reader"));
        assert!(ansi.contains("Reading src/lib.rs · Step 2/4"));
        assert!(ansi.contains("rendered in Corvid Desktop"));
        assert!(ansi.contains("Ctrl+] p"));
        assert!(ansi.contains("\x1b[?25l"));

        // Standalone plugin tab renders cleanly as well.
        let mut solo = Layout::empty_terminal();
        let solo_ws = solo.primary().unwrap().workspace;
        let solo_plugin = solo
            .add_plugin_tab(
                solo_ws,
                "Viewer".into(),
                None,
                corvid_core::layout::PluginPaneSpec {
                    plugin_id: "corvid.file-viewer".into(),
                    view_kind: "file_viewer".into(),
                    title: None,
                    state_json: None,
                    status_summary: None,
                },
            )
            .unwrap();
        let solo_display = DisplayLayout {
            layout: Arc::new(solo.clone()),
            ..display
        };
        let solo_view = Composition::new(outer, &solo, solo_plugin, None, Some(&solo_display));
        let solo_ansi = solo_view.paint(
            solo_plugin,
            None,
            false,
            &solo_display,
            &HeaderMotion::default(),
            |_| None,
        );
        assert!(solo_ansi.contains("file_viewer"));
        assert!(solo_ansi.contains("corvid.file-viewer"));
    }
}
