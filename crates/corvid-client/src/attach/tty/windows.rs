use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{self, ErrorKind, IsTerminal, Write};
use std::os::windows::io::AsRawHandle;
use std::{
    future::poll_fn,
    os::windows::io::{AsHandle, OwnedHandle},
    pin::Pin,
    sync::Arc,
    task::Poll,
};

use anyhow::{Context, Result, ensure};
use corvid_core::Viewport;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, size};
use windows_sys::Win32::System::Console::{
    CONSOLE_SCREEN_BUFFER_INFO, ENABLE_EXTENDED_FLAGS, ENABLE_MOUSE_INPUT, ENABLE_PROCESSED_OUTPUT,
    ENABLE_QUICK_EDIT_MODE, ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
    FROM_LEFT_1ST_BUTTON_PRESSED, FlushConsoleInputBuffer, GetConsoleMode,
    GetConsoleScreenBufferInfo, GetNumberOfConsoleInputEvents, INPUT_RECORD, KEY_EVENT,
    KEY_EVENT_RECORD, LEFT_ALT_PRESSED, LEFT_CTRL_PRESSED, MOUSE_EVENT, MOUSE_EVENT_RECORD,
    RIGHT_ALT_PRESSED, RIGHT_CTRL_PRESSED, ReadConsoleInputW, SHIFT_PRESSED, SetConsoleMode,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_MENU;

use super::TtyResetState;

pub(crate) struct Tty {
    output_mode: u32,
    mouse: bool,
    input: RefCell<ConsoleInput>,
    input_handle: Arc<OwnedHandle>,
    input_wait: RefCell<Option<compio::runtime::Submit<WaitForConsoleInput>>>,
    reset: TtyResetState,
}

impl Tty {
    pub(crate) fn check() -> Result<Viewport> {
        ensure!(
            io::stdin().is_terminal() && io::stdout().is_terminal(),
            "attach requires a Windows console"
        );
        Self::viewport()
    }

    pub(crate) fn viewport() -> Result<Viewport> {
        let (cols, rows) = size()?;
        Viewport::new(cols, rows).with_context(|| format!("terminal reports {cols}×{rows} cells"))
    }

    pub(crate) fn viewport_with_cell_size() -> Result<(Viewport, u32, u32)> {
        Ok((Self::viewport()?, 0, 0))
    }

    pub(crate) fn enable_kitty_graphics(&self) {
        self.reset.enable_kitty_graphics();
    }

    pub(crate) fn enable_kitty_dnd(&self) {
        self.reset.enable_kitty_dnd();
    }

    pub(crate) fn set_kitty_keyboard_active(&self, active: bool) {
        self.reset.set_kitty_keyboard_active(active);
    }

    pub(crate) fn set_focus_events_active(&self, active: bool) {
        self.reset.set_focus_events_active(active);
    }

    pub(crate) fn set_pointer_shape_active(&self, active: bool) {
        self.reset.set_pointer_shape_active(active);
    }

    pub(crate) fn set_alternate_screen_active(&self, active: bool) {
        self.reset.set_alternate_screen_active(active);
    }

    pub(crate) fn enter(mouse: bool) -> Result<Self> {
        let input_handle = Arc::new(io::stdin().as_handle().try_clone_to_owned()?);
        let output = io::stdout().as_raw_handle();
        let mut output_mode = 0;
        // The output handle belongs to this process and the mode pointer is writable.
        checked(unsafe { GetConsoleMode(output, &mut output_mode) })?;
        checked(unsafe {
            SetConsoleMode(
                output,
                output_mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING,
            )
        })?;
        let tty = Self {
            output_mode,
            mouse,
            input: RefCell::new(ConsoleInput::default()),
            input_handle,
            input_wait: RefCell::new(None),
            reset: TtyResetState::default(),
        };
        enable_raw_mode()?;
        let input = io::stdin().as_raw_handle();
        let mut input_mode = 0;
        // Keep ConPTY's VT input boundaries, including bracketed paste markers.
        // Crossterm restores the original input mode when raw mode is disabled.
        checked(unsafe { GetConsoleMode(input, &mut input_mode) })?;
        input_mode |= ENABLE_VIRTUAL_TERMINAL_INPUT;
        if mouse {
            input_mode =
                (input_mode | ENABLE_EXTENDED_FLAGS | ENABLE_MOUSE_INPUT) & !ENABLE_QUICK_EDIT_MODE;
        }
        checked(unsafe { SetConsoleMode(input, input_mode) })?;
        tty.discard_input()?;
        Ok(tty)
    }

    pub(crate) fn discard_input(&self) -> Result<()> {
        // The standard input is a console handle, checked before entering raw mode.
        checked(unsafe { FlushConsoleInputBuffer(io::stdin().as_raw_handle()) })?;
        *self.input.borrow_mut() = ConsoleInput::default();
        Ok(())
    }

    pub(crate) async fn read(&self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.try_read(buffer) {
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    self.wait_for_input().await?;
                }
                result => return result,
            }
        }
    }

    async fn wait_for_input(&self) -> io::Result<()> {
        // Keep one console wait registered across unrelated events in the
        // attach loop. The operation keeps the duplicated handle alive.
        poll_fn(|context| {
            let mut pending = self.input_wait.borrow_mut();
            let operation = pending.get_or_insert_with(|| {
                compio::runtime::submit(WaitForConsoleInput(Arc::clone(&self.input_handle)))
            });
            let compio::BufResult(result, _) = std::task::ready!(Pin::new(operation).poll(context));
            pending.take();
            Poll::Ready(result.map(|_| ()))
        })
        .await
    }

    pub(crate) fn try_read(&self, buffer: &mut [u8]) -> io::Result<usize> {
        let handle = io::stdin().as_raw_handle();
        let mut input = self.input.borrow_mut();
        let mut count = 0;
        for _ in 0..64 {
            while count < buffer.len() {
                let Some(byte) = input.pending.pop_front() else {
                    break;
                };
                buffer[count] = byte;
                count += 1;
            }
            if count == buffer.len() {
                break;
            }
            let mut available = 0;
            // Only this TTY reader consumes the process's console input records.
            checked(unsafe { GetNumberOfConsoleInputEvents(handle, &mut available) })?;
            if available == 0 {
                break;
            }
            let mut record = INPUT_RECORD::default();
            let mut read = 0;
            // A record is available and both output pointers are writable.
            checked(unsafe { ReadConsoleInputW(handle, &mut record, 1, &mut read) })?;
            if read == 0 {
                continue;
            }
            // EventType identifies the active union member.
            if record.EventType == KEY_EVENT as u16 {
                input.key(unsafe { record.Event.KeyEvent });
            } else if self.mouse && record.EventType == MOUSE_EVENT as u16 {
                let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
                if unsafe { GetConsoleScreenBufferInfo(io::stdout().as_raw_handle(), &mut info) }
                    != 0
                {
                    input.mouse(unsafe { record.Event.MouseEvent }, info);
                }
            }
        }
        if count == 0 {
            return Err(ErrorKind::WouldBlock.into());
        }
        Ok(count)
    }

    pub(crate) async fn write_all(&self, bytes: &[u8]) -> io::Result<()> {
        let mut output = io::stdout().lock();
        output.write_all(bytes)?;
        output.flush()
    }
}

struct WaitForConsoleInput(Arc<OwnedHandle>);

// SAFETY: The operation owns its wait handle for its whole lifetime. Completion
// only reports readiness and does not touch memory through the OVERLAPPED.
unsafe impl compio::driver::OpCode for WaitForConsoleInput {
    type Control = ();

    fn op_type(&self, _: &Self::Control) -> compio::driver::OpType {
        compio::driver::OpType::Event(self.0.as_raw_handle() as compio::driver::RawFd)
    }

    unsafe fn operate(
        &mut self,
        _: &mut Self::Control,
        _: *mut windows_sys::Win32::System::IO::OVERLAPPED,
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(Ok(0))
    }
}

impl Drop for Tty {
    fn drop(&mut self) {
        let reset = self.reset.build_reset_sequence();
        let mut output = io::stdout().lock();
        let _ = output.write_all(&reset);
        let _ = output.flush();
        // The output handle remains owned by this process.
        let _ = unsafe { SetConsoleMode(io::stdout().as_raw_handle(), self.output_mode) };
        let _ = disable_raw_mode();
    }
}

#[derive(Default)]
struct ConsoleInput {
    pending: VecDeque<u8>,
    surrogate: Option<u16>,
    left_down: bool,
}

impl ConsoleInput {
    fn mouse(&mut self, mouse: MOUSE_EVENT_RECORD, info: CONSOLE_SCREEN_BUFFER_INFO) {
        if mouse.dwEventFlags != 0 {
            return;
        }
        let pressed = mouse.dwButtonState & FROM_LEFT_1ST_BUTTON_PRESSED != 0;
        if pressed == std::mem::replace(&mut self.left_down, pressed) {
            return;
        }
        let x = i32::from(mouse.dwMousePosition.X) - i32::from(info.srWindow.Left) + 1;
        let y = i32::from(mouse.dwMousePosition.Y) - i32::from(info.srWindow.Top) + 1;
        if x > 0 && y > 0 {
            let end = if pressed { 'M' } else { 'm' };
            self.pending.extend(format!("\x1b[<0;{x};{y}{end}").bytes());
        }
    }

    fn key(&mut self, key: KEY_EVENT_RECORD) {
        let ctrl = (key.dwControlKeyState & (LEFT_CTRL_PRESSED | RIGHT_CTRL_PRESSED)) != 0;
        let alt = (key.dwControlKeyState & (LEFT_ALT_PRESSED | RIGHT_ALT_PRESSED)) != 0;
        let shift = (key.dwControlKeyState & SHIFT_PRESSED) != 0;
        if key.bKeyDown != 0
            && ctrl
            && shift
            && !alt
            && (0x41..=0x5a).contains(&key.wVirtualKeyCode)
        {
            let lower = (key.wVirtualKeyCode as u8) + 32;
            let seq = format!("\x1b[{lower};6u");
            for _ in 0..key.wRepeatCount {
                self.pending.extend(seq.bytes());
            }
            return;
        }
        // ReadConsoleInputW supplies the Unicode member of this union.
        let unit = unsafe { key.uChar.UnicodeChar };
        // ConPTY can deliver non-BMP text as Alt-code key-up events.
        let text_event = key.bKeyDown != 0 || (key.wVirtualKeyCode == VK_MENU && unit != 0);
        if text_event && (unit != 0 || key.wVirtualKeyCode == 0) {
            for _ in 0..key.wRepeatCount {
                self.push(unit);
            }
        }
    }

    fn push(&mut self, unit: u16) {
        if let Some(high) = self.surrogate.take() {
            if (0xdc00..=0xdfff).contains(&unit) {
                let scalar =
                    0x10000 + ((u32::from(high) - 0xd800) << 10) + (u32::from(unit) - 0xdc00);
                self.character(char::from_u32(scalar).unwrap());
                return;
            }
            self.character(char::REPLACEMENT_CHARACTER);
        }
        if (0xd800..=0xdbff).contains(&unit) {
            self.surrogate = Some(unit);
        } else {
            self.character(char::from_u32(u32::from(unit)).unwrap_or(char::REPLACEMENT_CHARACTER));
        }
    }

    fn character(&mut self, character: char) {
        self.pending
            .extend(character.encode_utf8(&mut [0; 4]).bytes());
    }
}

fn checked(result: i32) -> io::Result<()> {
    if result == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_alt_code_key_up_text_without_duplicating_normal_key_releases() {
        let mut input = ConsoleInput::default();
        for unit in "🐦".encode_utf16() {
            let mut key = KEY_EVENT_RECORD {
                wVirtualKeyCode: VK_MENU,
                wRepeatCount: 1,
                ..Default::default()
            };
            key.uChar.UnicodeChar = unit;
            input.key(key);
        }
        let mut release = KEY_EVENT_RECORD {
            wVirtualKeyCode: 65,
            wRepeatCount: 1,
            ..Default::default()
        };
        release.uChar.UnicodeChar = u16::from(b'a');
        input.key(release);
        assert_eq!(
            input.pending.into_iter().collect::<Vec<_>>(),
            "🐦".as_bytes()
        );
    }

    #[test]
    fn console_input_preserves_vt_boundaries_and_split_surrogate_pairs() {
        let mut input = ConsoleInput::default();
        let text = "\x1b[200~한글 🦀\r\x1b[201~\x1d\0";
        for unit in text.encode_utf16() {
            input.push(unit);
        }
        assert_eq!(
            input.pending.into_iter().collect::<Vec<_>>(),
            text.as_bytes()
        );
    }

    #[test]
    fn malformed_surrogate_does_not_consume_the_next_control_character() {
        let mut input = ConsoleInput::default();
        input.push(0xd800);
        input.push(0x1b);
        input.push(0xdc00);
        assert_eq!(
            input.pending.into_iter().collect::<Vec<_>>(),
            "\u{fffd}\x1b\u{fffd}".as_bytes(),
        );
    }

    #[test]
    fn console_input_mouse_emits_sgr_with_window_offset_dedups_and_filters_flags() {
        use windows_sys::Win32::System::Console::{COORD, SMALL_RECT};

        let mut input = ConsoleInput::default();
        let info = CONSOLE_SCREEN_BUFFER_INFO {
            srWindow: SMALL_RECT {
                Left: 5,
                Top: 10,
                Right: 84,
                Bottom: 33,
            },
            ..Default::default()
        };

        // Left press at (7, 13) -> cell (3, 4).
        input.mouse(
            MOUSE_EVENT_RECORD {
                dwMousePosition: COORD { X: 7, Y: 13 },
                dwButtonState: FROM_LEFT_1ST_BUTTON_PRESSED,
                dwControlKeyState: 0,
                dwEventFlags: 0,
            },
            info,
        );
        // Duplicate left press -> ignored.
        input.mouse(
            MOUSE_EVENT_RECORD {
                dwMousePosition: COORD { X: 7, Y: 13 },
                dwButtonState: FROM_LEFT_1ST_BUTTON_PRESSED,
                dwControlKeyState: 0,
                dwEventFlags: 0,
            },
            info,
        );
        // Non-zero dwEventFlags -> ignored.
        for flag in [1, 4] {
            input.mouse(
                MOUSE_EVENT_RECORD {
                    dwMousePosition: COORD { X: 8, Y: 13 },
                    dwButtonState: 0,
                    dwControlKeyState: 0,
                    dwEventFlags: flag,
                },
                info,
            );
        }
        // Out-of-bounds position (x == 0) -> ignored, though left_down updates.
        input.mouse(
            MOUSE_EVENT_RECORD {
                dwMousePosition: COORD { X: 4, Y: 10 },
                dwButtonState: 0,
                dwControlKeyState: 0,
                dwEventFlags: 0,
            },
            info,
        );
        // Re-press and release at (9, 14) -> cell (5, 5).
        input.mouse(
            MOUSE_EVENT_RECORD {
                dwMousePosition: COORD { X: 9, Y: 14 },
                dwButtonState: FROM_LEFT_1ST_BUTTON_PRESSED,
                dwControlKeyState: 0,
                dwEventFlags: 0,
            },
            info,
        );
        input.mouse(
            MOUSE_EVENT_RECORD {
                dwMousePosition: COORD { X: 9, Y: 14 },
                dwButtonState: 0,
                dwControlKeyState: 0,
                dwEventFlags: 0,
            },
            info,
        );
        // Duplicate release -> ignored.
        input.mouse(
            MOUSE_EVENT_RECORD {
                dwMousePosition: COORD { X: 9, Y: 14 },
                dwButtonState: 0,
                dwControlKeyState: 0,
                dwEventFlags: 0,
            },
            info,
        );

        let bytes: Vec<u8> = input.pending.into_iter().collect();
        assert_eq!(bytes, b"\x1b[<0;3;4M\x1b[<0;5;5M\x1b[<0;5;5m");
    }

    #[test]
    fn emits_csi_u_for_ctrl_shift_letters_and_preserves_plain_ctrl_letters() {
        let mut input = ConsoleInput::default();
        let mut ctrl_shift_p = KEY_EVENT_RECORD {
            bKeyDown: 1,
            wRepeatCount: 1,
            wVirtualKeyCode: u16::from(b'P'),
            dwControlKeyState: LEFT_CTRL_PRESSED | SHIFT_PRESSED,
            ..Default::default()
        };
        ctrl_shift_p.uChar.UnicodeChar = 0x10;
        input.key(ctrl_shift_p);

        let mut ctrl_p = KEY_EVENT_RECORD {
            bKeyDown: 1,
            wRepeatCount: 1,
            wVirtualKeyCode: u16::from(b'P'),
            dwControlKeyState: LEFT_CTRL_PRESSED,
            ..Default::default()
        };
        ctrl_p.uChar.UnicodeChar = 0x10;
        input.key(ctrl_p);

        let bytes: Vec<u8> = input.pending.into_iter().collect();
        assert_eq!(bytes, b"\x1b[112;6u\x10");
    }
}
