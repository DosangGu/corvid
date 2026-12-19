use std::collections::{HashMap, VecDeque};

use corvid_core::Viewport;
use corvid_ghostty_vt::screen::TrackedGridRef;
use corvid_ghostty_vt::terminal::{Point, PointCoordinate, PointSpace, Terminal};
use corvid_protocol::TERMINAL_HISTORY_MAX_COMMANDS;
use corvid_protocol::wire::{HistoryCommand, HistoryMark};

use super::super::sgr::ShellMarker;
use super::history::ColumnOffsets;

const MAX_HISTORY_MARKS: usize = 256;

#[derive(Default)]
pub(super) struct CommandTracker {
    // TrackedGridRefs hold non-owning pointers to `terminal` and must drop first.
    commands: VecDeque<TrackedCommand>,
    marks: VecDeque<TrackedMark>,
}

struct TrackedAnchor {
    grid: TrackedGridRef,
    inclusive: bool,
}

struct TrackedCommand {
    prompt: Option<TrackedGridRef>,
    output_start: Option<TrackedAnchor>,
    output_end: Option<TrackedAnchor>,
    finished: bool,
}

struct TrackedMark {
    grid: TrackedGridRef,
    label: Option<String>,
}

pub(super) struct ResolvedCommand {
    had_prompt: bool,
    prompt_y: Option<u32>,
    had_start: bool,
    start: Option<(u32, u16, bool)>,
    end: Option<(u32, u16, bool)>,
    finished: bool,
}

impl CommandTracker {
    pub(super) fn clear(&mut self) {
        self.commands.clear();
        self.marks.clear();
    }

    pub(super) fn record_marker(
        &mut self,
        terminal: &Terminal,
        viewport: Viewport,
        marker: ShellMarker,
    ) {
        let cols = viewport.cols.get();
        let rows = viewport.rows.get();
        let x = terminal.cursor_x().unwrap_or(0).min(cols.saturating_sub(1));
        let y = u32::from(terminal.cursor_y().unwrap_or(0).min(rows.saturating_sub(1)));
        let pending_wrap = terminal.is_cursor_pending_wrap().unwrap_or(false);
        let track = |terminal: &Terminal| {
            terminal
                .track_grid_ref(Point::Active(PointCoordinate { x, y }))
                .ok()
        };

        match marker {
            ShellMarker::PromptStart { continuation } => {
                if continuation {
                    return;
                }
                let scrollback =
                    u32::try_from(terminal.scrollback_rows().unwrap_or(0)).unwrap_or(u32::MAX);
                let current_screen_y = scrollback.saturating_add(y);
                if let Some(last) = self.commands.back_mut() {
                    if last.output_start.is_none()
                        && last
                            .prompt
                            .as_ref()
                            .and_then(|grid| grid.point(PointSpace::Screen).ok().flatten())
                            .is_some_and(|point| point.y >= current_screen_y)
                    {
                        last.prompt = track(terminal);
                        return;
                    }
                    if last.output_start.is_some() && last.output_end.is_none() {
                        last.output_end = track(terminal).map(|grid| TrackedAnchor {
                            grid,
                            inclusive: false,
                        });
                        last.finished = true;
                    }
                }
                self.push_command(TrackedCommand {
                    prompt: track(terminal),
                    output_start: None,
                    output_end: None,
                    finished: false,
                });
            }
            ShellMarker::PromptEnd | ShellMarker::Reset => {}
            ShellMarker::Mark { label } => {
                let Some(grid) = track(terminal) else {
                    return;
                };
                while self
                    .marks
                    .front()
                    .is_some_and(|mark| !mark.grid.has_value())
                {
                    self.marks.pop_front();
                }
                if self.marks.len() >= MAX_HISTORY_MARKS {
                    self.marks.pop_front();
                }
                self.marks.push_back(TrackedMark { grid, label });
            }
            ShellMarker::CommandStart => {
                let Some(grid) = track(terminal) else {
                    return;
                };
                let anchor = TrackedAnchor {
                    grid,
                    inclusive: pending_wrap,
                };
                if let Some(last) = self.commands.back_mut()
                    && last.output_start.is_none()
                {
                    last.output_start = Some(anchor);
                } else {
                    self.push_command(TrackedCommand {
                        prompt: None,
                        output_start: Some(anchor),
                        output_end: None,
                        finished: false,
                    });
                }
            }
            ShellMarker::CommandEnd => {
                if let Some(last) = self.commands.back_mut()
                    && last.output_start.is_some()
                    && last.output_end.is_none()
                {
                    last.output_end = track(terminal).map(|grid| TrackedAnchor {
                        grid,
                        inclusive: pending_wrap,
                    });
                    last.finished = true;
                }
            }
        }
    }

    fn push_command(&mut self, command: TrackedCommand) {
        while self
            .commands
            .front()
            .is_some_and(|cmd| !cmd.has_live_anchor())
        {
            self.commands.pop_front();
        }
        if self.commands.len() >= TERMINAL_HISTORY_MAX_COMMANDS {
            self.commands.pop_front();
        }
        self.commands.push_back(command);
    }

    pub(super) fn resolve_live_commands(&mut self) -> Vec<ResolvedCommand> {
        while self
            .commands
            .front()
            .is_some_and(|cmd| !cmd.has_live_anchor())
        {
            self.commands.pop_front();
        }
        self.commands.iter().map(TrackedCommand::resolve).collect()
    }

    pub(super) fn export_marks(&mut self, base_y: u32) -> Vec<HistoryMark> {
        while self
            .marks
            .front()
            .is_some_and(|mark| !mark.grid.has_value())
        {
            self.marks.pop_front();
        }
        let mut out = Vec::new();
        for mark in &self.marks {
            if let Some(point) = mark.grid.point(PointSpace::Screen).ok().flatten()
                && let Some(row) = point.y.checked_sub(base_y)
            {
                out.push(HistoryMark {
                    row,
                    label: mark.label.clone(),
                });
            }
        }
        out
    }
}

impl TrackedAnchor {
    fn resolve(&self) -> Option<(u32, u16, bool)> {
        let point = self.grid.point(PointSpace::Screen).ok().flatten()?;
        Some((point.y, point.x, self.inclusive))
    }
}

impl TrackedCommand {
    fn has_live_anchor(&self) -> bool {
        self.prompt.as_ref().is_some_and(TrackedGridRef::has_value)
            || self
                .output_start
                .as_ref()
                .is_some_and(|anchor| anchor.grid.has_value())
            || self
                .output_end
                .as_ref()
                .is_some_and(|anchor| anchor.grid.has_value())
    }

    fn resolve(&self) -> ResolvedCommand {
        ResolvedCommand {
            had_prompt: self.prompt.is_some(),
            prompt_y: self
                .prompt
                .as_ref()
                .and_then(|grid| grid.point(PointSpace::Screen).ok().flatten())
                .map(|point| point.y),
            had_start: self.output_start.is_some(),
            start: self.output_start.as_ref().and_then(TrackedAnchor::resolve),
            end: self.output_end.as_ref().and_then(TrackedAnchor::resolve),
            finished: self.finished,
        }
    }
}

impl ResolvedCommand {
    pub(super) fn needed_rows(commands: &[Self]) -> HashMap<u32, ColumnOffsets> {
        let mut needed_rows = HashMap::<u32, ColumnOffsets>::new();
        for cmd in commands {
            if let Some((y, _, _)) = cmd.start {
                needed_rows.entry(y).or_insert_with(|| ColumnOffsets {
                    starts: Vec::new(),
                    ends: Vec::new(),
                });
            }
            if let Some((y, _, _)) = cmd.end {
                needed_rows.entry(y).or_insert_with(|| ColumnOffsets {
                    starts: Vec::new(),
                    ends: Vec::new(),
                });
            }
        }
        needed_rows
    }

    pub(super) fn export(
        self,
        base_y: u32,
        offsets: &HashMap<u32, ColumnOffsets>,
    ) -> Option<HistoryCommand> {
        if let Some((end_y, _, _)) = self.end
            && end_y < base_y
        {
            return None;
        }
        if !self.had_start && self.prompt_y.is_none_or(|prompt_y| prompt_y < base_y) {
            return None;
        }

        let prompt_row = self.prompt_y.and_then(|y| y.checked_sub(base_y));
        let mut truncated = self.had_prompt && prompt_row.is_none();

        let (output_start_row, output_start_offset) = if self.had_start {
            match self.start {
                Some((y, x, inclusive)) if y >= base_y => {
                    let row = y - base_y;
                    let offset = resolve_offset(offsets.get(&y), x, inclusive);
                    (Some(row), Some(offset))
                }
                _ => {
                    truncated = true;
                    (Some(0), Some(0))
                }
            }
        } else {
            (None, None)
        };

        let (output_end_row, output_end_offset) = if let Some((y, x, inclusive)) = self.end {
            if let (Some(sr), Some(so)) = (output_start_row, output_start_offset) {
                let row = y.checked_sub(base_y)?;
                let offset = resolve_offset(offsets.get(&y), x, inclusive);
                if (row, offset) < (sr, so) {
                    (Some(sr), Some(so))
                } else {
                    (Some(row), Some(offset))
                }
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

        Some(HistoryCommand {
            prompt_row,
            output_start_row,
            output_start_offset,
            output_end_row,
            output_end_offset,
            finished: self.finished,
            truncated,
        })
    }
}

fn resolve_offset(offsets: Option<&ColumnOffsets>, x: u16, inclusive: bool) -> u32 {
    let Some(offsets) = offsets else {
        return 0;
    };
    let slice = if inclusive {
        &offsets.ends
    } else {
        &offsets.starts
    };
    slice
        .get(usize::from(x))
        .copied()
        .unwrap_or_else(|| slice.last().copied().unwrap_or(0)) as u32
}
