use std::io::{Read, Write};
use std::path::Path;

use anyhow::{Result, bail, ensure};
use corvid_async::mpsc;
use corvid_core::Viewport;
use corvid_vt::{KittyGraphicsPolicy, TerminalScreen};
use portable_pty::{
    Child, ChildKiller, CommandBuilder, ExitStatus, MasterPty, PtySize, native_pty_system,
};
use uuid::Uuid;

use super::super::model::{Destination, Grid};

pub(super) enum PtyEvent {
    Output(String, Vec<u8>),
    Eof(String),
    ChildExited(String, Option<corvid_protocol::wire::TerminalExitStatus>),
}

pub(super) const EXIT_DRAIN: std::time::Duration = std::time::Duration::from_millis(100);

pub(super) struct DirectPane {
    pub(super) pane_id: String,
    pub(super) terminal_id: String,
    pub(super) title: String,
    pub(super) master: Option<Box<dyn MasterPty + Send>>,
    writer_tx: std::sync::mpsc::SyncSender<Vec<u8>>,
    killer: Option<Box<dyn ChildKiller + Send + Sync>>,
    eof: bool,
    pending_exit: Option<(
        Option<corvid_protocol::wire::TerminalExitStatus>,
        std::time::Instant,
    )>,
    pub(super) exit_status: Option<corvid_protocol::wire::TerminalExitStatus>,
    pub(super) screen: TerminalScreen,
    pub(super) grid: Grid,
}

impl DirectPane {
    pub(super) fn spawn(
        pane_id: &str,
        grid: Grid,
        destination: &Destination,
        directory: Option<&str>,
        terminal_colors: Option<&corvid_protocol::wire::TerminalColors>,
        events_tx: &mpsc::Sender<PtyEvent>,
    ) -> Result<Self> {
        let pty = native_pty_system();
        let pair = pty.openpty(pty_size(grid))?;
        let mut reader = pair.master.try_clone_reader()?;
        let mut writer = pair.master.take_writer()?;
        let (writer_tx, writer_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(1024);
        std::thread::Builder::new()
            .name("corvid-direct-pty-write".into())
            .spawn(move || {
                while let Ok(bytes) = writer_rx.recv() {
                    if writer.write_all(&bytes).is_err() || writer.flush().is_err() {
                        break;
                    }
                }
            })?;
        let id = pane_id.to_owned();
        let tx = events_tx.clone();
        std::thread::Builder::new()
            .name("corvid-direct-pty".into())
            .spawn(move || {
                let mut buffer = [0u8; 8192];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) | Err(_) => {
                            let _ = tx.send_blocking(PtyEvent::Eof(id));
                            break;
                        }
                        Ok(n) => {
                            if tx
                                .send_blocking(PtyEvent::Output(id.clone(), buffer[..n].to_vec()))
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                }
            })?;

        let command = build_command(destination, directory)?;
        let mut child: Box<dyn Child + Send + Sync> = pair.slave.spawn_command(command)?;
        drop(pair.slave);
        let killer = child.clone_killer();
        let mut fail_killer = child.clone_killer();
        let wait_id = pane_id.to_owned();
        let wait_tx = events_tx.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("corvid-direct-pty-wait".into())
            .spawn(move || {
                let status = child
                    .wait()
                    .ok()
                    .and_then(|status| abnormal_exit_status(&status));
                let _ = wait_tx.send_blocking(PtyEvent::ChildExited(wait_id, status));
            })
        {
            let _ = fail_killer.kill();
            return Err(error.into());
        }

        let title = match destination {
            Destination::DirectSsh(alias) => format!("ssh {}", alias.as_str()),
            #[cfg(windows)]
            Destination::DirectWsl(distribution) => format!("wsl {}", distribution.as_str()),
            _ => "Shell".into(),
        };
        let viewport = Viewport::new(grid.cols.get(), grid.rows.get())?;
        let mut screen = TerminalScreen::new(viewport)?;
        if grid.cell_width_px > 0 && grid.cell_height_px > 0 {
            let _ =
                screen.resize_with_cell_size(viewport, grid.cell_width_px, grid.cell_height_px)?;
        }
        screen.set_kitty_graphics_policy(KittyGraphicsPolicy {
            enabled: true,
            allow_file_transfer: matches!(
                destination,
                Destination::Local | Destination::DirectLocal
            ),
        })?;
        screen.configure_clipboard(true, true);
        if let Some(colors) = terminal_colors {
            let _ = screen.set_colors(colors);
        }
        Ok(Self {
            pane_id: pane_id.to_owned(),
            terminal_id: Uuid::new_v4().to_string(),
            title,
            master: Some(pair.master),
            writer_tx,
            killer: Some(killer),
            eof: false,
            pending_exit: None,
            exit_status: None,
            screen,
            grid,
        })
    }

    pub(super) fn write_bytes(&self, bytes: Vec<u8>) {
        if self.exit_status.is_none() && !bytes.is_empty() {
            let _ = self.writer_tx.try_send(bytes);
        }
    }

    pub(super) fn resize(&mut self, grid: Grid) -> Result<()> {
        if self.grid == grid {
            return Ok(());
        }
        if self.exit_status.is_none()
            && let Some(master) = &self.master
        {
            master.resize(pty_size(grid))?;
        }
        let viewport = Viewport::new(grid.cols.get(), grid.rows.get())?;
        let replies =
            self.screen
                .resize_with_cell_size(viewport, grid.cell_width_px, grid.cell_height_px)?;
        if self.exit_status.is_none() && !replies.is_empty() {
            self.write_bytes(replies);
        }
        self.grid = grid;
        Ok(())
    }

    pub(super) fn note_output(&mut self) {
        if let Some((_, at)) = &mut self.pending_exit {
            *at = std::time::Instant::now();
        }
    }

    pub(super) fn note_eof(&mut self) -> Option<Option<corvid_protocol::wire::TerminalExitStatus>> {
        self.eof = true;
        self.pending_exit.take().map(|(status, _)| status)
    }

    pub(super) fn note_child_exit(
        &mut self,
        status: Option<corvid_protocol::wire::TerminalExitStatus>,
    ) -> Option<Option<corvid_protocol::wire::TerminalExitStatus>> {
        self.killer = None;
        if self.exit_status.is_some() {
            return None;
        }
        if self.eof {
            return Some(status);
        }
        self.pending_exit = Some((status, std::time::Instant::now()));
        None
    }

    pub(super) fn exit_drain_deadline(&self) -> Option<std::time::Instant> {
        self.pending_exit.as_ref().map(|(_, at)| *at + EXIT_DRAIN)
    }

    pub(super) fn take_ready_exit(
        &mut self,
        now: std::time::Instant,
    ) -> Option<Option<corvid_protocol::wire::TerminalExitStatus>> {
        let ready = self
            .pending_exit
            .as_ref()
            .is_some_and(|(_, at)| now.duration_since(*at) >= EXIT_DRAIN);
        if !ready {
            return None;
        }
        self.pending_exit.take().map(|(status, _)| status)
    }

    pub(super) fn close_master(&mut self) {
        self.master = None;
    }

    pub(super) fn kill(&mut self) {
        self.master = None;
        if let Some(mut killer) = self.killer.take() {
            let _ = killer.kill();
        }
    }

    pub(super) fn reap_exited(&mut self) {
        self.master = None;
        self.killer = None;
    }
}

fn abnormal_exit_status(status: &ExitStatus) -> Option<corvid_protocol::wire::TerminalExitStatus> {
    if status.success() {
        return None;
    }
    let signal = status.signal().and_then(|raw| {
        let mut cleaned = corvid_core::layout::clean_title(raw);
        if cleaned.len() > 64 {
            let mut end = 64;
            while end > 0 && !cleaned.is_char_boundary(end) {
                end -= 1;
            }
            cleaned.truncate(end);
        }
        (!cleaned.is_empty()).then_some(cleaned)
    });
    Some(corvid_protocol::wire::TerminalExitStatus {
        exit_code: status.exit_code(),
        signal,
    })
}

impl Drop for DirectPane {
    fn drop(&mut self) {
        self.kill();
    }
}

pub(super) fn pty_size(grid: Grid) -> PtySize {
    let viewport = Viewport {
        cols: grid.cols,
        rows: grid.rows,
    };
    corvid_vt::shell::pty_size(viewport, grid.cell_width_px, grid.cell_height_px)
}

pub(super) fn build_command(
    destination: &Destination,
    directory: Option<&str>,
) -> Result<CommandBuilder> {
    let mut command = match destination {
        Destination::DirectLocal => {
            return Ok(corvid_vt::shell::default_shell_command(
                directory.map(Path::new),
            ));
        }
        Destination::DirectSsh(alias) => {
            ensure!(
                !alias.as_str().starts_with('-'),
                "SSH host alias cannot begin with '-'"
            );
            let mut cmd = CommandBuilder::new("ssh");
            cmd.arg(alias.as_str());
            cmd
        }
        #[cfg(windows)]
        Destination::DirectWsl(distribution) => {
            ensure!(
                !distribution.as_str().starts_with('-'),
                "WSL distribution name cannot begin with '-'"
            );
            let mut cmd = CommandBuilder::new("wsl.exe");
            cmd.arg("--distribution");
            cmd.arg(distribution.as_str());
            let target_dir = directory
                .map(str::trim)
                .filter(|dir| !dir.is_empty())
                .unwrap_or("~");
            cmd.arg("--cd");
            cmd.arg(target_dir);
            cmd
        }
        _ => bail!("direct backend requires a direct destination"),
    };
    command.env_remove(corvid_vt::PROGRAM_RESUME_TOKEN_ENV);
    command.env("TERM", "xterm-256color");
    command.env("COLORTERM", "truecolor");
    command.env("TERM_PROGRAM", "ghostty");
    command.env("TERM_PROGRAM_VERSION", corvid_vt::GHOSTTY_COMPAT_VERSION);
    Ok(command)
}

#[cfg(all(test, windows))]
mod tests {
    use std::ffi::OsStr;

    use corvid_client::WslDistribution;

    use super::*;

    #[test]
    fn direct_wsl_build_command_sets_distribution_cd_and_terminal_env() {
        let distro = WslDistribution::new("Ubuntu".into()).expect("valid distro");
        let cmd = build_command(&Destination::DirectWsl(distro), Some("/home/user/proj"))
            .expect("build_command");
        let argv: Vec<&OsStr> = cmd.get_argv().iter().map(|s| s.as_os_str()).collect();
        assert_eq!(
            argv,
            vec![
                OsStr::new("wsl.exe"),
                OsStr::new("--distribution"),
                OsStr::new("Ubuntu"),
                OsStr::new("--cd"),
                OsStr::new("/home/user/proj"),
            ]
        );
        assert_eq!(cmd.get_env("TERM"), Some(OsStr::new("xterm-256color")));
        assert_eq!(cmd.get_env("COLORTERM"), Some(OsStr::new("truecolor")));
        assert_eq!(cmd.get_env("TERM_PROGRAM"), Some(OsStr::new("ghostty")));
        assert_eq!(
            cmd.get_env("TERM_PROGRAM_VERSION"),
            Some(OsStr::new(corvid_vt::GHOSTTY_COMPAT_VERSION))
        );
        assert_eq!(cmd.get_env(corvid_vt::PROGRAM_RESUME_TOKEN_ENV), None);
    }

    #[test]
    fn direct_wsl_build_command_handles_empty_whitespace_and_trimmed_directories() {
        let distro = WslDistribution::new("Debian".into()).expect("valid distro");
        for dir in [None, Some(""), Some("   ")] {
            let cmd = build_command(&Destination::DirectWsl(distro.clone()), dir)
                .expect("build_command empty dir");
            let argv: Vec<&OsStr> = cmd.get_argv().iter().map(|s| s.as_os_str()).collect();
            assert_eq!(argv.last().copied(), Some(OsStr::new("~")));
        }

        let trimmed = build_command(&Destination::DirectWsl(distro), Some("  /srv/app  "))
            .expect("build_command trimmed dir");
        let argv: Vec<&OsStr> = trimmed.get_argv().iter().map(|s| s.as_os_str()).collect();
        assert_eq!(argv.last().copied(), Some(OsStr::new("/srv/app")));
    }

    #[test]
    fn direct_wsl_rejects_leading_dash_and_non_direct_destination() {
        assert!(WslDistribution::new("-Ubuntu".into()).is_err());
        assert!(WslDistribution::new("--exec".into()).is_err());
        assert!(build_command(&Destination::Local, None).is_err());
    }
}
