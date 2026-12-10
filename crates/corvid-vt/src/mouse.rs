use corvid_protocol::wire::WheelEncoding;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButtonCode {
    Left,
    Middle,
    Right,
}

impl MouseButtonCode {
    pub fn code(self) -> u8 {
        match self {
            Self::Left => 0,
            Self::Middle => 1,
            Self::Right => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseAction {
    Press,
    Drag,
    Move,
    Release,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MouseEventReport {
    pub button: MouseButtonCode,
    pub action: MouseAction,
    pub cell: (u16, u16),
    pub pixel: Option<(u16, u16)>,
    pub modifiers: u8,
}

/// Encodes a 1-based `(x, y)` mouse sequence using the active protocol mode.
///
/// When `clamp_bounds` is `true`, out-of-range Legacy (>223) and Utf8 (>2015)
/// coordinates are clamped; otherwise `None` is returned.
pub fn encode_raw_mouse_event(
    encoding: WheelEncoding,
    cb: u8,
    press: bool,
    x: u32,
    y: u32,
    clamp_bounds: bool,
) -> Option<Vec<u8>> {
    match encoding {
        WheelEncoding::Disabled => None,
        WheelEncoding::Sgr => {
            let suffix = if press { 'M' } else { 'm' };
            Some(format!("\x1b[<{cb};{x};{y}{suffix}").into_bytes())
        }
        WheelEncoding::Legacy => {
            let (x, y) = if clamp_bounds {
                (x.min(223), y.min(223))
            } else if x > 223 || y > 223 {
                return None;
            } else {
                (x, y)
            };
            Some(vec![
                0x1b,
                b'[',
                b'M',
                cb.saturating_add(32),
                (x + 32) as u8,
                (y + 32) as u8,
            ])
        }
        WheelEncoding::Utf8 => {
            let (x, y) = if clamp_bounds {
                (x.min(2015), y.min(2015))
            } else if x > 2015 || y > 2015 {
                return None;
            } else {
                (x, y)
            };
            let cb = char::from(cb.saturating_add(32));
            let x = char::from_u32(x + 32)?;
            let y = char::from_u32(y + 32)?;
            Some(format!("\x1b[M{cb}{x}{y}").into_bytes())
        }
    }
}

fn coords_for_report(
    encoding: WheelEncoding,
    sgr_pixels: bool,
    (row, col): (u16, u16),
    pixel: Option<(u16, u16)>,
) -> (u32, u32) {
    if encoding == WheelEncoding::Sgr
        && sgr_pixels
        && let Some((px_x, px_y)) = pixel
    {
        return (u32::from(px_x.max(1)), u32::from(px_y.max(1)));
    }
    (u32::from(col) + 1, u32::from(row) + 1)
}

pub fn encode_mouse_report(
    encoding: WheelEncoding,
    sgr_pixels: bool,
    report: MouseEventReport,
) -> Option<Vec<u8>> {
    let (x, y) = coords_for_report(encoding, sgr_pixels, report.cell, report.pixel);
    let mods = report.modifiers & (4 | 8 | 16);
    let (cb, press) = match (encoding, report.action) {
        (WheelEncoding::Sgr, MouseAction::Press) => (report.button.code() | mods, true),
        (WheelEncoding::Sgr, MouseAction::Drag) => (report.button.code() | 32 | mods, true),
        (WheelEncoding::Sgr, MouseAction::Move) => (35 | mods, true),
        (WheelEncoding::Sgr, MouseAction::Release) => (report.button.code() | mods, false),
        (_, MouseAction::Press) => (report.button.code() | mods, true),
        (_, MouseAction::Drag) => (report.button.code() | 32 | mods, true),
        (_, MouseAction::Move) => (35 | mods, true),
        (_, MouseAction::Release) => (3 | mods, false),
    };
    encode_raw_mouse_event(encoding, cb, press, x, y, false)
}

pub fn encode_wheel_report(
    encoding: WheelEncoding,
    sgr_pixels: bool,
    cell: (u16, u16),
    pixel: Option<(u16, u16)>,
    rows: isize,
    modifiers: u8,
) -> Option<Vec<u8>> {
    let mods = modifiers & (4 | 8 | 16);
    let button = (if rows < 0 { 64 } else { 65 }) | mods;
    let (x, y) = coords_for_report(encoding, sgr_pixels, cell, pixel);
    let single = encode_raw_mouse_event(encoding, button, true, x, y, true)?;
    Some(single.repeat(rows.unsigned_abs().min(32)))
}
