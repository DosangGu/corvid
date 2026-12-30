use std::io::{ErrorKind, Read};

use anyhow::Result;
use base64::Engine as _;
use corvid_core::Viewport;
use corvid_protocol::wire::TerminalHistory;
use portable_pty::{CommandBuilder, ExitStatus};
use uuid::Uuid;

use super::{TerminalPty, TerminalScreen};
use corvid_vt::input::{InputQueue, WriteFailure};

pub(super) enum ReadState {
    Drained,
    Eof,
    BudgetUsed,
}

pub(super) struct TerminalSession {
    pty: TerminalPty,
    pub(super) screen: TerminalScreen,
    pub(super) input: InputQueue,
    exited: bool,
    pty_eof: bool,
}

impl TerminalSession {
    pub(super) fn start_with_cold_snapshot(
        mut command: CommandBuilder,
        viewport: Viewport,
        cold_seed: Option<crate::sync::cold_snapshots::ColdSnapshotSeed>,
    ) -> Result<Self> {
        let mut screen = match cold_seed {
            Some(seed) => match restore_cold_screen(viewport, &seed) {
                Ok(screen) => screen,
                Err(error) => {
                    eprintln!("corvid daemon: ignoring invalid cold snapshot: {error:#}");
                    TerminalScreen::new(viewport)?
                }
            },
            None => TerminalScreen::new(viewport)?,
        };
        let _ = screen.set_local_hostname(super::launch::local_hostname().map(str::to_owned));
        // Never inherit an outer terminal's OSC 7577 token or internal cold-snapshot seed vars.
        command.env_remove(corvid_vt::PROGRAM_RESUME_TOKEN_ENV);
        super::host::remove_cold_seed_env(&mut command);
        if should_issue_program_resume_token() {
            let token = generate_program_resume_token();
            command.env(corvid_vt::PROGRAM_RESUME_TOKEN_ENV, &token);
            screen.set_program_resume_token(Some(token));
        }
        Ok(Self {
            pty: TerminalPty::spawn(command, viewport)?,
            screen,
            input: InputQueue::default(),
            exited: false,
            pty_eof: false,
        })
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn from_adopted(pty: TerminalPty, mut screen: TerminalScreen) -> Self {
        let _ = screen.set_local_hostname(super::launch::local_hostname().map(str::to_owned));
        Self {
            pty,
            screen,
            input: InputQueue::default(),
            exited: false,
            pty_eof: false,
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn pty_raw_fd(&self) -> Option<std::os::fd::RawFd> {
        if self.exited || self.pty_eof {
            return None;
        }
        self.pty.raw_fd()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn try_clone_pty_fd(&self) -> Option<std::os::fd::OwnedFd> {
        if self.exited || self.pty_eof {
            return None;
        }
        self.pty.try_clone_io_fd()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn pty_is_adopted(&self) -> bool {
        self.pty.is_adopted()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn pty(&self) -> &TerminalPty {
        &self.pty
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn pty_mut(&mut self) -> &mut TerminalPty {
        &mut self.pty
    }

    pub(super) fn history(&mut self, shell_only: bool) -> Result<TerminalHistory> {
        if !shell_only {
            return self.screen.history();
        }
        if !self.screen.allows_shell_history()
            || (!self.exited
                && !self
                    .pty
                    .foreground_shell(self.screen.shell_prompt() == Some(true)))
        {
            return Ok(TerminalHistory {
                columns: self.screen.viewport().cols.get().into(),
                ..Default::default()
            });
        }
        let mut history = self.screen.history()?;
        history.shell_foreground = true;
        Ok(history)
    }

    pub(super) fn set_colors(
        &mut self,
        colors: &corvid_protocol::wire::TerminalColors,
    ) -> Result<()> {
        let replies = self.screen.set_colors(colors)?;
        if !self.exited {
            self.input.reply(replies)?;
        }
        Ok(())
    }

    pub(super) fn resize_with_cell_size(
        &mut self,
        viewport: Viewport,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Result<()> {
        if !self.exited {
            self.pty.resize(viewport, cell_width_px, cell_height_px)?;
        }
        let replies = self
            .screen
            .resize_with_cell_size(viewport, cell_width_px, cell_height_px)?;
        if !self.exited {
            self.input.reply(replies)?;
        }
        Ok(())
    }

    pub(super) fn read_output(&mut self) -> Result<(ReadState, bool)> {
        let mut bytes = [0; 8192];
        let mut output = false;
        for _ in 0..16 {
            match self.pty.read(&mut bytes) {
                Ok(0) => {
                    self.pty_eof = true;
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    self.pty.mark_eof();
                    return Ok((ReadState::Eof, output));
                }
                Ok(count) => {
                    self.input.reply(self.screen.process(&bytes[..count])?)?;
                    output = true;
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    if !output && self.input.is_idle() {
                        self.screen.compress_idle(std::time::Instant::now());
                    }
                    return Ok((ReadState::Drained, output));
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Ok((ReadState::BudgetUsed, output))
    }

    pub(super) fn flush_input(&mut self) -> Result<(), WriteFailure> {
        self.input.flush(&mut self.pty)
    }

    pub(super) fn fence_input(&mut self) -> Result<()> {
        if !self.exited {
            self.complete_input_write()?;
        }
        self.input.fence();
        Ok(())
    }

    pub(super) fn complete_input_write(&mut self) -> Result<()> {
        if self.exited {
            return Ok(());
        }
        #[cfg(windows)]
        if let Some(written) = self.pty.complete_write()? {
            self.input.record_written(written);
        }
        Ok(())
    }

    pub(super) fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        let exited = self.pty.try_wait()?;
        if exited.is_some() {
            self.exited = true;
        }
        Ok(exited)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn pid(&self) -> Option<u32> {
        self.pty.pid()
    }

    #[cfg(windows)]
    pub(super) fn pid(&self) -> Option<u32> {
        self.pty.process_key().map(|key| key.pid)
    }

    #[cfg(windows)]
    pub(super) fn process_key(&self) -> Option<crate::process::ProcessKey> {
        self.pty.process_key()
    }

    pub(super) fn stop(&mut self) -> Option<ExitStatus> {
        self.exited = true;
        self.pty.stop()
    }
}

fn restore_cold_screen(
    viewport: Viewport,
    seed: &crate::sync::cold_snapshots::ColdSnapshotSeed,
) -> Result<TerminalScreen> {
    let raw = crate::sync::cold_snapshots::decompress_cold_snapshot(
        &seed.gzip_payload,
        seed.max_uncompressed_bytes,
    )?;
    TerminalScreen::from_cold_snapshot(
        std::io::Cursor::new(raw),
        viewport,
        seed.kitty_policy,
        Some(&seed.banner_label),
    )
}

fn should_issue_program_resume_token() -> bool {
    #[cfg(unix)]
    {
        !nix::unistd::geteuid().is_root()
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn generate_program_resume_token() -> String {
    let mut bytes = [0u8; 32];
    bytes[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    bytes[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    const INITIAL_POWERSHELL_TIMEOUT: Duration = Duration::from_secs(45);
    const STEP_TIMEOUT: Duration = Duration::from_secs(15);

    fn wait_for(
        session: &mut TerminalSession,
        phase: &str,
        ready: impl Fn(&mut TerminalSession) -> bool,
    ) {
        wait_for_within(session, phase, STEP_TIMEOUT, ready);
    }

    fn wait_for_within(
        session: &mut TerminalSession,
        phase: &str,
        timeout: Duration,
        ready: impl Fn(&mut TerminalSession) -> bool,
    ) {
        let started = Instant::now();
        let until = started + timeout;
        let mut output_reads = 0usize;
        let mut budget_hits = 0usize;
        loop {
            let (read_state, output) = session.read_output().unwrap_or_else(|error| {
                panic!("reading ConPTY while waiting for {phase}: {error:#}")
            });
            if output {
                output_reads += 1;
            }
            if matches!(read_state, ReadState::BudgetUsed) {
                budget_hits += 1;
            }
            assert!(
                session.flush_input().is_ok(),
                "writing to ConPTY while waiting for {phase}"
            );
            if !session.input.is_idle() {
                let _ = session.complete_input_write();
                assert!(
                    session.flush_input().is_ok(),
                    "flushing ConPTY replies while waiting for {phase}"
                );
            }
            if ready(session) {
                return;
            }
            let exited = session.try_wait().unwrap();
            assert!(
                exited.is_none() && Instant::now() < until,
                "waiting for {phase} (elapsed={:?}, output_reads={output_reads}, budget_hits={budget_hits}, input_idle={}): exit={exited:?}, process={:?}, shell marker={:?}, shell foreground={}, screen={:?}",
                started.elapsed(),
                session.input.is_idle(),
                session.pty.process_key(),
                session.screen.shell_prompt(),
                session.history(true).unwrap().shell_foreground,
                session.screen.snapshot().unwrap().contents()
            );
            if !output && !matches!(read_state, ReadState::BudgetUsed) && session.input.is_idle() {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    fn screen_has_line(session: &TerminalSession, marker: &str) -> bool {
        session
            .screen
            .snapshot()
            .unwrap()
            .contents()
            .lines()
            .any(|line| line.trim() == marker)
    }

    #[test]
    fn wheel_history_stays_live_while_powershell_runs_a_console_program() {
        let system_root = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        let mut command =
            CommandBuilder::new(system_root.join("System32/WindowsPowerShell/v1.0/powershell.exe"));
        command.cwd(&system_root);
        command.args(["-NoLogo", "-NoProfile"]);
        let mut session = TerminalSession::start_with_cold_snapshot(
            command,
            Viewport::new(80, 24).unwrap(),
            None,
        )
        .unwrap();
        wait_for_within(
            &mut session,
            "the initial PowerShell prompt",
            INITIAL_POWERSHELL_TIMEOUT,
            |session| {
                session
                    .screen
                    .snapshot()
                    .unwrap()
                    .contents()
                    .lines()
                    .any(|line| {
                        line.trim_start().starts_with("PS ") && line.trim_end().ends_with('>')
                    })
            },
        );
        assert!(
            session.input.user(
                concat!(
                    "1..32 | ForEach-Object { [Console]::WriteLine(('HISTORY_' + $_)) }; ",
                    "[Console]::WriteLine(('SHELL_' + 'READY'))\r"
                )
                .as_bytes()
                .to_vec()
            )
        );
        wait_for(&mut session, "the PowerShell input probe", |session| {
            screen_has_line(session, "SHELL_READY")
        });
        wait_for(
            &mut session,
            "foreground PowerShell before cmd.exe",
            |session| session.history(true).unwrap().shell_foreground,
        );

        assert!(
            session.input.user(
                concat!(
                    "cmd.exe /d /q /c 'echo CHILD^_READY&set /p answer='; ",
                    "[Console]::WriteLine(('SHELL_' + 'RETURNED'))\r"
                )
                .as_bytes()
                .to_vec()
            )
        );
        wait_for(&mut session, "the foreground cmd.exe prompt", |session| {
            screen_has_line(session, "CHILD_READY")
        });
        wait_for(&mut session, "cmd.exe taking the foreground", |session| {
            !session.history(true).unwrap().shell_foreground
        });
        assert!(session.history(true).unwrap().lines.is_empty());
        assert!(
            session
                .history(false)
                .unwrap()
                .lines
                .iter()
                .any(|line| line.trim() == "HISTORY_1")
        );
        assert!(session.input.user(b"done\r".to_vec()));

        wait_for(&mut session, "the PowerShell return marker", |session| {
            screen_has_line(session, "SHELL_RETURNED")
        });
        wait_for(&mut session, "PowerShell after cmd.exe exits", |session| {
            session.history(true).unwrap().shell_foreground
        });
    }
}
