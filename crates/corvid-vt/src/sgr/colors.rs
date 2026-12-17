pub const MAX_COLOR_STACK_DEPTH: usize = 10;

/// Snapshot of active terminal color overrides pushed onto the color stack.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ColorSnapshot {
    pub foreground_rgb: Option<u32>,
    pub background_rgb: Option<u32>,
    pub cursor_rgb: Option<u32>,
    pub palette_overrides: Vec<(u8, u32)>,
}

impl ColorSnapshot {
    pub fn is_empty(&self) -> bool {
        self.foreground_rgb.is_none()
            && self.background_rgb.is_none()
            && self.cursor_rgb.is_none()
            && self.palette_overrides.is_empty()
    }

    fn sanitized(self) -> Self {
        let mut by_index = [None; 256];
        for (index, rgb) in self.palette_overrides {
            if rgb <= 0x00ff_ffff {
                by_index[usize::from(index)] = Some(rgb);
            }
        }
        let palette_overrides: Vec<(u8, u32)> = by_index
            .into_iter()
            .enumerate()
            .filter_map(|(index, rgb)| rgb.map(|rgb| (index as u8, rgb)))
            .collect();
        Self {
            foreground_rgb: self.foreground_rgb.filter(|&rgb| rgb <= 0x00ff_ffff),
            background_rgb: self.background_rgb.filter(|&rgb| rgb <= 0x00ff_ffff),
            cursor_rgb: self.cursor_rgb.filter(|&rgb| rgb <= 0x00ff_ffff),
            palette_overrides,
        }
    }
}

/// Serializable representation of [`ColorStack`] across daemon handoffs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ColorStackHandoff {
    pub depth: u8,
    pub slots: Vec<(u8, ColorSnapshot)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ColorStackCommand {
    Push(Option<u8>),
    Pop(Option<u8>),
    Report,
    Reset,
}

impl ColorStackCommand {
    pub(in crate::sgr) fn from_csi(
        params: &vte::Params,
        intermediates: &[u8],
        ignore: bool,
        c: char,
    ) -> Option<Self> {
        if ignore || intermediates != b"#" {
            return None;
        }
        match c {
            'P' => parse_optional_stack_slot(params).map(Self::Push),
            'Q' => parse_optional_stack_slot(params).map(Self::Pop),
            'R' => is_empty_or_zero_param(params).then_some(Self::Report),
            _ => None,
        }
    }

    pub(in crate::sgr) fn from_osc(params: &[&[u8]]) -> Option<Self> {
        match params {
            [b"30001"] | [b"30001", b""] => Some(Self::Push(None)),
            [b"30101"] | [b"30101", b""] => Some(Self::Pop(None)),
            _ => None,
        }
    }
}

/// Bounded 10-slot terminal color stack supporting XTerm CSI and Kitty OSC sequences.
pub(crate) struct ColorStack {
    slots: [Option<ColorSnapshot>; MAX_COLOR_STACK_DEPTH],
    depth: usize,
}

impl Default for ColorStack {
    fn default() -> Self {
        Self {
            slots: std::array::from_fn(|_| None),
            depth: 0,
        }
    }
}

impl ColorStack {
    pub(crate) fn push(&mut self, slot: Option<u8>, snapshot: ColorSnapshot) {
        match slot {
            None => {
                if self.depth < MAX_COLOR_STACK_DEPTH {
                    self.slots[self.depth] = Some(snapshot);
                    self.depth += 1;
                } else {
                    self.slots.rotate_left(1);
                    self.slots[MAX_COLOR_STACK_DEPTH - 1] = Some(snapshot);
                }
            }
            Some(slot) if (1..=MAX_COLOR_STACK_DEPTH as u8).contains(&slot) => {
                self.slots[usize::from(slot - 1)] = Some(snapshot);
            }
            Some(_) => {}
        }
    }

    pub(crate) fn pop(&mut self, slot: Option<u8>) -> Option<ColorSnapshot> {
        match slot {
            None => {
                if self.depth == 0 {
                    return None;
                }
                self.depth -= 1;
                self.slots[self.depth].take()
            }
            Some(slot) if (1..=MAX_COLOR_STACK_DEPTH as u8).contains(&slot) => {
                self.slots[usize::from(slot - 1)].clone()
            }
            Some(_) => None,
        }
    }

    pub(crate) fn format_report(&self) -> String {
        format!("\x1b[{}#Q", self.depth)
    }

    pub(crate) fn reset(&mut self) {
        self.slots = std::array::from_fn(|_| None);
        self.depth = 0;
    }

    pub(crate) fn export_handoff(&self) -> ColorStackHandoff {
        let slots = self
            .slots
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                entry
                    .as_ref()
                    .map(|snapshot| (index as u8, snapshot.clone()))
            })
            .collect();
        ColorStackHandoff {
            depth: self.depth as u8,
            slots,
        }
    }

    pub(crate) fn from_handoff(handoff: ColorStackHandoff) -> Self {
        let mut stack = Self {
            depth: usize::from(handoff.depth).min(MAX_COLOR_STACK_DEPTH),
            ..Self::default()
        };
        for (slot, snapshot) in handoff.slots {
            if let Some(target) = stack.slots.get_mut(usize::from(slot)) {
                *target = Some(snapshot.sanitized());
            }
        }
        stack
    }
}

fn parse_optional_stack_slot(params: &vte::Params) -> Option<Option<u8>> {
    let mut iter = params.iter();
    let Some(group) = iter.next() else {
        return Some(None);
    };
    if iter.next().is_some() {
        return None;
    }
    match *group {
        [0] => Some(None),
        [slot] if slot >= 1 && usize::from(slot) <= MAX_COLOR_STACK_DEPTH => Some(Some(slot as u8)),
        _ => None,
    }
}

fn is_empty_or_zero_param(params: &vte::Params) -> bool {
    let mut iter = params.iter();
    match iter.next() {
        None => true,
        Some([0]) => iter.next().is_none(),
        Some(_) => false,
    }
}
