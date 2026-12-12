use std::cell::Cell;

pub(super) mod colors;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use unix::Tty;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::Tty;

#[derive(Default)]
pub(super) struct TtyResetState {
    kitty_graphics: Cell<bool>,
    kitty_dnd: Cell<bool>,
    kitty_keyboard: Cell<bool>,
    focus_events: Cell<bool>,
    pointer_shape: Cell<bool>,
    alternate_screen: Cell<bool>,
}

impl TtyResetState {
    pub(super) fn enable_kitty_graphics(&self) {
        self.kitty_graphics.set(true);
    }

    pub(super) fn enable_kitty_dnd(&self) {
        self.kitty_dnd.set(true);
    }

    pub(super) fn set_kitty_keyboard_active(&self, active: bool) {
        self.kitty_keyboard.set(active);
    }

    pub(super) fn set_focus_events_active(&self, active: bool) {
        self.focus_events.set(active);
    }

    pub(super) fn set_pointer_shape_active(&self, active: bool) {
        self.pointer_shape.set(active);
    }

    pub(super) fn set_alternate_screen_active(&self, active: bool) {
        self.alternate_screen.set(active);
    }

    pub(super) fn build_reset_sequence(&self) -> Vec<u8> {
        let mut reset = Vec::with_capacity(128);
        reset.extend_from_slice(b"\x1b\\\x1b[?2026l");
        if self.kitty_graphics.get() {
            reset.extend_from_slice(b"\x1b_Ga=d,d=a,q=2\x1b\\");
        }
        if self.kitty_dnd.get() {
            reset.extend_from_slice(b"\x1b]72;t=A\x1b\\");
        }
        if self.kitty_keyboard.get() {
            reset.extend_from_slice(b"\x1b[=0;1u");
        }
        if self.focus_events.get() {
            reset.extend_from_slice(b"\x1b[?1004l");
        }
        if self.pointer_shape.get() {
            reset.extend_from_slice(b"\x1b]22;\x1b\\");
        }
        reset.extend_from_slice(
            b"\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1015l\x1b[?1016l\x1b[?2004l\x1b[?1l\x1b>\x1b[0m\x1b[?25h\x1b[r",
        );
        if self.alternate_screen.get() {
            reset.extend_from_slice(b"\x1b[?1049l");
        }
        reset
    }
}
