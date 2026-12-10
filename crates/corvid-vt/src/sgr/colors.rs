use std::collections::VecDeque;

use corvid_protocol::DEFAULT_ANSI_PALETTE_16;
use corvid_protocol::wire::TerminalColors;

const FRAME_LIMIT: usize = 4096;

#[derive(Clone, Copy)]
pub(super) enum Event {
    Osc,
    Reset,
}

#[derive(Default)]
pub(super) struct DynamicColors {
    tail: VecDeque<u8>,
    awaiting_st: Option<ColorCommand>,
    base_colors: Option<TerminalColors>,
    foreground_rgb: Option<u32>,
    background_rgb: Option<u32>,
    cursor_rgb: Option<u32>,
    palette_overrides: [Option<u32>; 16],
}

enum ColorCommand {
    SetForeground(u32),
    SetBackground(u32),
    SetCursor(u32),
    SetPalette(usize, u32),
    ResetForeground,
    ResetBackground,
    ResetCursor,
    ResetPalette(Option<usize>),
}

impl DynamicColors {
    pub(super) fn from_handoff(
        base_colors: Option<TerminalColors>,
        effective_colors: Option<TerminalColors>,
    ) -> Self {
        let mut colors = Self {
            base_colors: base_colors.clone(),
            ..Default::default()
        };
        if let Some(effective) = effective_colors {
            if effective.foreground_rgb != base_colors.as_ref().and_then(|base| base.foreground_rgb)
            {
                colors.foreground_rgb = effective.foreground_rgb;
            }
            if effective.background_rgb != base_colors.as_ref().and_then(|base| base.background_rgb)
            {
                colors.background_rgb = effective.background_rgb;
            }
            if effective.cursor_rgb != base_colors.as_ref().and_then(|base| base.cursor_rgb) {
                colors.cursor_rgb = effective.cursor_rgb;
            }
            if effective.ansi_palette.len() == 16 {
                let base_palette = base_colors
                    .as_ref()
                    .filter(|base| base.ansi_palette.len() == 16)
                    .map_or(DEFAULT_ANSI_PALETTE_16.as_slice(), |base| {
                        base.ansi_palette.as_slice()
                    });
                for (index, rgb) in effective.ansi_palette.into_iter().enumerate() {
                    if rgb != base_palette[index] {
                        colors.palette_overrides[index] = Some(rgb);
                    }
                }
            }
        }
        colors
    }

    pub(super) fn base_colors(&self) -> Option<TerminalColors> {
        self.base_colors.clone()
    }

    pub(super) fn set_base_colors(&mut self, colors: &TerminalColors) {
        self.base_colors = Some(colors.clone());
    }

    pub(super) fn advance(&mut self, bytes: &[u8], event: Option<Event>) {
        if bytes.is_empty() {
            return;
        }
        if let Some(command) = self.awaiting_st.take()
            && bytes.first() == Some(&b'\\')
        {
            self.apply(command);
        }

        let bytes = &bytes[bytes.len().saturating_sub(FRAME_LIMIT)..];
        let excess = (self.tail.len() + bytes.len()).saturating_sub(FRAME_LIMIT);
        self.tail.drain(..excess);
        self.tail.extend(bytes);

        match event {
            Some(Event::Osc) => {
                let Some((command, complete)) = self.decode() else {
                    return;
                };
                if complete {
                    self.apply(command);
                } else {
                    self.awaiting_st = Some(command);
                }
            }
            Some(Event::Reset) => {
                self.awaiting_st = None;
                self.foreground_rgb = None;
                self.background_rgb = None;
                self.cursor_rgb = None;
                self.palette_overrides = [None; 16];
            }
            None => {}
        }
    }

    pub(super) fn effective_colors(&self) -> Option<TerminalColors> {
        let has_palette = self.palette_overrides.iter().any(Option::is_some);
        if self.foreground_rgb.is_none()
            && self.background_rgb.is_none()
            && self.cursor_rgb.is_none()
            && !has_palette
        {
            return None;
        }
        let ansi_palette = if has_palette {
            let base = self
                .base_colors
                .as_ref()
                .filter(|colors| colors.ansi_palette.len() == 16)
                .map_or(DEFAULT_ANSI_PALETTE_16.as_slice(), |colors| {
                    colors.ansi_palette.as_slice()
                });
            (0..16)
                .map(|index| self.palette_overrides[index].unwrap_or(base[index]))
                .collect()
        } else {
            Vec::new()
        };
        Some(TerminalColors {
            foreground_rgb: self
                .foreground_rgb
                .or_else(|| self.base_colors.as_ref().and_then(|c| c.foreground_rgb)),
            background_rgb: self
                .background_rgb
                .or_else(|| self.base_colors.as_ref().and_then(|c| c.background_rgb)),
            ansi_palette,
            dark_mode: self.base_colors.as_ref().and_then(|c| c.dark_mode),
            cursor_rgb: self
                .cursor_rgb
                .or_else(|| self.base_colors.as_ref().and_then(|c| c.cursor_rgb)),
        })
    }

    fn decode(&mut self) -> Option<(ColorCommand, bool)> {
        let (terminator, body) = self.tail.make_contiguous().split_last()?;
        let complete = match terminator {
            b'\x07' => true,
            b'\x1b' => false,
            _ => return None,
        };
        let start = body.iter().rposition(|byte| *byte == b'\x1b')?;
        let body = body[start..].strip_prefix(b"\x1b]")?;
        if body.len() + 4 > FRAME_LIMIT {
            return None;
        }
        let raw = std::str::from_utf8(body).ok()?;
        let command = parse_color_command(raw)?;
        Some((command, complete))
    }

    fn apply(&mut self, command: ColorCommand) {
        match command {
            ColorCommand::SetForeground(rgb) => self.foreground_rgb = Some(rgb),
            ColorCommand::SetBackground(rgb) => self.background_rgb = Some(rgb),
            ColorCommand::SetCursor(rgb) => self.cursor_rgb = Some(rgb),
            ColorCommand::SetPalette(index, rgb) => {
                if let Some(slot) = self.palette_overrides.get_mut(index) {
                    *slot = Some(rgb);
                }
            }
            ColorCommand::ResetForeground => self.foreground_rgb = None,
            ColorCommand::ResetBackground => self.background_rgb = None,
            ColorCommand::ResetCursor => self.cursor_rgb = None,
            ColorCommand::ResetPalette(Some(index)) => {
                if let Some(slot) = self.palette_overrides.get_mut(index) {
                    *slot = None;
                }
            }
            ColorCommand::ResetPalette(None) => self.palette_overrides = [None; 16],
        }
    }
}

fn parse_color_command(raw: &str) -> Option<ColorCommand> {
    if let Some(spec) = raw.strip_prefix("10;") {
        return (spec != "?")
            .then(|| parse_osc_rgb(spec))
            .flatten()
            .map(ColorCommand::SetForeground);
    }
    if let Some(spec) = raw.strip_prefix("11;") {
        return (spec != "?")
            .then(|| parse_osc_rgb(spec))
            .flatten()
            .map(ColorCommand::SetBackground);
    }
    if let Some(spec) = raw.strip_prefix("12;") {
        return (spec != "?")
            .then(|| parse_osc_rgb(spec))
            .flatten()
            .map(ColorCommand::SetCursor);
    }
    if let Some(rest) = raw.strip_prefix("4;") {
        let (index, spec) = rest.split_once(';')?;
        let index: usize = index.parse().ok()?;
        if index >= 16 || spec == "?" {
            return None;
        }
        return parse_osc_rgb(spec).map(|rgb| ColorCommand::SetPalette(index, rgb));
    }
    if raw == "110" || raw.starts_with("110;") {
        return Some(ColorCommand::ResetForeground);
    }
    if raw == "111" || raw.starts_with("111;") {
        return Some(ColorCommand::ResetBackground);
    }
    if raw == "112" || raw.starts_with("112;") {
        return Some(ColorCommand::ResetCursor);
    }
    if raw == "104" {
        return Some(ColorCommand::ResetPalette(None));
    }
    if let Some(rest) = raw.strip_prefix("104;") {
        if rest.is_empty() {
            return Some(ColorCommand::ResetPalette(None));
        }
        let index: usize = rest.parse().ok()?;
        return (index < 16).then_some(ColorCommand::ResetPalette(Some(index)));
    }
    None
}

fn parse_osc_rgb(spec: &str) -> Option<u32> {
    if let Some(rgb) = spec.strip_prefix("rgb:") {
        let mut parts = rgb.split('/');
        let r = scale_channel(parts.next()?)?;
        let g = scale_channel(parts.next()?)?;
        let b = scale_channel(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }
        return Some((r << 16) | (g << 8) | b);
    }
    if let Some(hex) = spec.strip_prefix('#') {
        return match hex.len() {
            3 => {
                let r = u32::from_str_radix(&hex[0..1], 16).ok()? * 0x11;
                let g = u32::from_str_radix(&hex[1..2], 16).ok()? * 0x11;
                let b = u32::from_str_radix(&hex[2..3], 16).ok()? * 0x11;
                Some((r << 16) | (g << 8) | b)
            }
            6 => u32::from_str_radix(hex, 16).ok(),
            12 => {
                let r = u32::from_str_radix(&hex[0..4], 16).ok()? >> 8;
                let g = u32::from_str_radix(&hex[4..8], 16).ok()? >> 8;
                let b = u32::from_str_radix(&hex[8..12], 16).ok()? >> 8;
                Some((r << 16) | (g << 8) | b)
            }
            _ => None,
        };
    }
    None
}

fn scale_channel(hex: &str) -> Option<u32> {
    if !(1..=4).contains(&hex.len()) {
        return None;
    }
    let value = u32::from_str_radix(hex, 16).ok()?;
    Some(match hex.len() {
        1 => value * 0x11,
        2 => value,
        3 => value >> 4,
        4 => value >> 8,
        _ => unreachable!(),
    })
}
