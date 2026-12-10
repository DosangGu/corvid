use std::cell::Cell;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, IsTerminal, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use compio::runtime::fd::PollFd as TtyFd;
use corvid_core::Viewport;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, size};
use nix::libc::{O_NOCTTY, O_NONBLOCK, STDOUT_FILENO, TIOCGWINSZ, ioctl, winsize};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::termios::{FlushArg, tcflush};

pub(crate) struct Tty {
    input: TtyFd<File>,
    output: TtyFd<File>,
    kitty_graphics: Cell<bool>,
    kitty_dnd: Cell<bool>,
    kitty_keyboard: Cell<bool>,
    focus_events: Cell<bool>,
    pointer_shape: Cell<bool>,
    alternate_screen: Cell<bool>,
}

impl Tty {
    pub(crate) fn check() -> Result<Viewport> {
        ensure!(
            io::stdin().is_terminal() && io::stdout().is_terminal(),
            "attach requires a TTY"
        );
        Self::viewport()
    }

    pub(crate) fn viewport() -> Result<Viewport> {
        let (cols, rows) = size()?;
        Viewport::new(cols, rows).with_context(|| format!("terminal reports {cols}×{rows} cells"))
    }

    pub(crate) fn viewport_with_cell_size() -> Result<(Viewport, u32, u32)> {
        let mut ws = winsize {
            ws_row: 0,
            ws_col: 0,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // Safety: `ws` is a valid, stack-allocated `winsize` struct passed to `TIOCGWINSZ`.
        let rc = unsafe { ioctl(STDOUT_FILENO, TIOCGWINSZ, &mut ws) };
        if rc == 0 && ws.ws_col > 0 && ws.ws_row > 0 {
            let viewport = Viewport::new(ws.ws_col, ws.ws_row)
                .with_context(|| format!("terminal reports {}×{} cells", ws.ws_col, ws.ws_row))?;
            let cell_width_px = if ws.ws_xpixel > 0 {
                u32::from(ws.ws_xpixel) / u32::from(ws.ws_col)
            } else {
                0
            };
            let cell_height_px = if ws.ws_ypixel > 0 {
                u32::from(ws.ws_ypixel) / u32::from(ws.ws_row)
            } else {
                0
            };
            return Ok((viewport, cell_width_px, cell_height_px));
        }
        Ok((Self::viewport()?, 0, 0))
    }

    pub(crate) fn enable_kitty_graphics(&self) {
        self.kitty_graphics.set(true);
    }

    pub(crate) fn enable_kitty_dnd(&self) {
        self.kitty_dnd.set(true);
    }

    pub(crate) fn set_kitty_keyboard_active(&self, active: bool) {
        self.kitty_keyboard.set(active);
    }

    pub(crate) fn set_focus_events_active(&self, active: bool) {
        self.focus_events.set(active);
    }

    pub(crate) fn set_pointer_shape_active(&self, active: bool) {
        self.pointer_shape.set(active);
    }

    pub(crate) fn set_alternate_screen_active(&self, active: bool) {
        self.alternate_screen.set(active);
    }

    pub(crate) fn enter(_mouse: bool) -> Result<Self> {
        // Reopen the devices so nonblocking mode does not affect the inherited descriptors.
        #[cfg(target_os = "linux")]
        let (input_path, output_path) = ("/proc/self/fd/0".into(), "/proc/self/fd/1".into());
        #[cfg(target_os = "macos")]
        let (input_path, output_path) = (
            nix::unistd::ttyname(std::io::stdin())?,
            nix::unistd::ttyname(std::io::stdout())?,
        );
        let input_path: std::path::PathBuf = input_path;
        let output_path: std::path::PathBuf = output_path;
        let input = OpenOptions::new()
            .read(true)
            .custom_flags(O_NOCTTY | O_NONBLOCK)
            .open(input_path)?;
        let output = OpenOptions::new()
            .write(true)
            .custom_flags(O_NOCTTY | O_NONBLOCK)
            .open(output_path)?;
        let (input, output) = (TtyFd::new(input)?, TtyFd::new(output)?);
        enable_raw_mode()?;
        let tty = Self {
            input,
            output,
            kitty_graphics: Cell::new(false),
            kitty_dnd: Cell::new(false),
            kitty_keyboard: Cell::new(false),
            focus_events: Cell::new(false),
            pointer_shape: Cell::new(false),
            alternate_screen: Cell::new(false),
        };
        tty.discard_input()?;
        Ok(tty)
    }

    pub(crate) fn discard_input(&self) -> Result<()> {
        tcflush(self.input_file(), FlushArg::TCIFLUSH)?;
        Ok(())
    }

    pub(crate) fn try_read(&self, buffer: &mut [u8]) -> io::Result<usize> {
        self.input_file().read(buffer)
    }

    pub(crate) async fn read(&self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            match self.try_read(buffer) {
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    self.input.read_ready().await?;
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                result => return result,
            }
        }
    }

    pub(crate) async fn write_all(&self, mut bytes: &[u8]) -> io::Result<()> {
        while !bytes.is_empty() {
            match self.output_file().write(bytes) {
                Ok(0) => {
                    return Err(io::Error::new(
                        ErrorKind::WriteZero,
                        "terminal write stopped",
                    ));
                }
                Ok(written) => bytes = &bytes[written..],
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    self.output.write_ready().await?;
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn input_file(&self) -> &File {
        &self.input
    }

    fn output_file(&self) -> &File {
        &self.output
    }
}

impl Drop for Tty {
    fn drop(&mut self) {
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
        let mut output = self.output_file();
        let mut remaining = reset.as_slice();
        let deadline = Instant::now() + Duration::from_millis(500);
        while !remaining.is_empty() {
            match output.write(remaining) {
                Ok(0) => break,
                Ok(written) => remaining = &remaining[written..],
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                        break;
                    };
                    let millis = left.as_millis().min(u16::MAX as u128) as u16;
                    let mut fds = [PollFd::new(output.as_fd(), PollFlags::POLLOUT)];
                    match poll(&mut fds, PollTimeout::from(millis)) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
                Err(_) => break,
            }
        }
        let _ = disable_raw_mode();
    }
}
