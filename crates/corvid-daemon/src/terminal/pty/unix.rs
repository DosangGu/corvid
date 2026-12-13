use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use corvid_core::Viewport;
use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl};
#[cfg(target_os = "linux")]
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::pty::{Winsize, openpty};
use nix::sys::signal::{Signal, kill, killpg};
use nix::unistd::{Pid, User, geteuid, tcgetpgrp};
use portable_pty::{CommandBuilder, ExitStatus};

pub struct TerminalPty {
    owner: PtyOwner,
    io: File,
    disarmed: bool,
}

enum PtyOwner {
    Owned {
        child: Child,
    },
    Adopted {
        child_pid: u32,
        child_birth: Option<u64>,
        #[cfg(target_os = "linux")]
        pidfd: Option<OwnedFd>,
        exited: bool,
    },
}

impl TerminalPty {
    pub fn spawn(command: CommandBuilder, viewport: Viewport) -> Result<Self> {
        let pty_size = corvid_vt::shell::pty_size(viewport, 0, 0);
        let winsize = Winsize {
            ws_row: pty_size.rows,
            ws_col: pty_size.cols,
            ws_xpixel: pty_size.pixel_width,
            ws_ypixel: pty_size.pixel_height,
        };
        let pair = openpty(Some(&winsize), None)?;
        let _ = fcntl(&pair.slave, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC));
        let io = configure_pty_file(pair.master)?;

        let shell = command.get_shell();
        let mut cmd = if command.is_default_prog() {
            let mut cmd = Command::new(&shell);
            let basename = shell.rsplit('/').next().unwrap_or(&shell);
            cmd.arg0(format!("-{basename}"));
            cmd
        } else {
            let argv = command.get_argv();
            let program = argv.first().context("missing terminal command program")?;
            let mut cmd = Command::new(program);
            cmd.args(&argv[1..]);
            cmd
        };

        if let Some(dir) = command.get_cwd().map(Path::new).filter(|dir| dir.is_dir()) {
            cmd.current_dir(dir);
        } else if let Some(home) = command
            .get_env("HOME")
            .map(Path::new)
            .filter(|dir| dir.is_dir())
        {
            cmd.current_dir(home);
        } else if let Ok(Some(user)) = User::from_uid(geteuid())
            && user.dir.is_dir()
        {
            cmd.current_dir(user.dir);
        }

        cmd.env_clear();
        cmd.env("SHELL", &shell);
        let mut env_keys: BTreeSet<OsString> = std::env::vars_os().map(|(key, _)| key).collect();
        env_keys.extend(
            command
                .iter_full_env_as_str()
                .map(|(key, _)| OsString::from(key)),
        );
        for key in env_keys {
            if let Some(value) = command.get_env(&key) {
                cmd.env(&key, value);
            }
        }

        let stdin = File::from(pair.slave.try_clone()?);
        let stdout = File::from(pair.slave.try_clone()?);
        let stderr = File::from(pair.slave);
        cmd.stdin(Stdio::from(stdin))
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::from(stderr));

        let controlling_tty = command.get_controlling_tty();
        unsafe {
            cmd.pre_exec(move || {
                for signo in [
                    nix::libc::SIGCHLD,
                    nix::libc::SIGHUP,
                    nix::libc::SIGINT,
                    nix::libc::SIGQUIT,
                    nix::libc::SIGTERM,
                    nix::libc::SIGALRM,
                ] {
                    nix::libc::signal(signo, nix::libc::SIG_DFL);
                }
                let mut empty_set: nix::libc::sigset_t = std::mem::zeroed();
                nix::libc::sigemptyset(&raw mut empty_set);
                nix::libc::sigprocmask(
                    nix::libc::SIG_SETMASK,
                    &raw const empty_set,
                    std::ptr::null_mut(),
                );
                if nix::libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                if controlling_tty && nix::libc::ioctl(0, nix::libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let child = cmd.spawn()?;
        Ok(Self {
            owner: PtyOwner::Owned { child },
            io,
            disarmed: false,
        })
    }

    pub fn adopt(
        master_fd: OwnedFd,
        child_pid: u32,
        child_birth: Option<u64>,
        #[cfg(target_os = "linux")] pidfd: Option<OwnedFd>,
    ) -> Result<Self> {
        let io = configure_pty_file(master_fd)?;
        #[cfg(target_os = "linux")]
        if let Some(pidfd) = &pidfd {
            let _ = fcntl(pidfd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC));
        }
        Ok(Self {
            owner: PtyOwner::Adopted {
                child_pid,
                child_birth,
                #[cfg(target_os = "linux")]
                pidfd,
                exited: false,
            },
            io,
            disarmed: false,
        })
    }

    pub fn clone_master_fd(&self) -> Result<OwnedFd> {
        Ok(self.io.as_fd().try_clone_to_owned()?)
    }

    pub fn child_identity(&self) -> Option<(u32, Option<u64>)> {
        match &self.owner {
            PtyOwner::Owned { child } => {
                let pid = child.id();
                Some((pid, crate::process::birth_token(pid)))
            }
            PtyOwner::Adopted {
                child_pid,
                child_birth,
                ..
            } => Some((*child_pid, *child_birth)),
        }
    }

    #[cfg(target_os = "linux")]
    pub fn open_pidfd(&self) -> Option<OwnedFd> {
        match &self.owner {
            PtyOwner::Owned { child } => open_linux_pidfd(child.id()),
            PtyOwner::Adopted {
                child_pid, pidfd, ..
            } => pidfd
                .as_ref()
                .and_then(|fd| fd.try_clone().ok())
                .or_else(|| open_linux_pidfd(*child_pid)),
        }
    }

    pub fn disarm_for_handoff(&mut self) {
        self.disarmed = true;
    }

    pub fn mark_eof(&mut self) {
        if let PtyOwner::Adopted { exited, .. } = &mut self.owner {
            *exited = true;
        }
    }

    pub fn resize(
        &self,
        viewport: Viewport,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Result<()> {
        let pty_size = corvid_vt::shell::pty_size(viewport, cell_width_px, cell_height_px);
        let winsize = nix::libc::winsize {
            ws_row: pty_size.rows,
            ws_col: pty_size.cols,
            ws_xpixel: pty_size.pixel_width,
            ws_ypixel: pty_size.pixel_height,
        };
        let rc = unsafe {
            nix::libc::ioctl(
                self.io.as_raw_fd(),
                nix::libc::TIOCSWINSZ as _,
                &raw const winsize,
            )
        };
        if rc == -1 {
            return Err(io::Error::last_os_error().into());
        }
        Ok(())
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        match &mut self.owner {
            PtyOwner::Owned { child } => child.try_wait().map(|status| status.map(Into::into)),
            PtyOwner::Adopted {
                child_pid,
                child_birth,
                #[cfg(target_os = "linux")]
                pidfd,
                exited,
            } => {
                if *exited {
                    return Ok(Some(ExitStatus::with_exit_code(0)));
                }
                #[cfg(target_os = "linux")]
                if let Some(pidfd) = pidfd.as_ref() {
                    let mut fds = [PollFd::new(pidfd.as_fd(), PollFlags::POLLIN)];
                    match poll(&mut fds, PollTimeout::ZERO) {
                        Ok(0) => return Ok(None),
                        Ok(_) => {
                            *exited = true;
                            return Ok(Some(ExitStatus::with_exit_code(0)));
                        }
                        Err(nix::errno::Errno::EINTR) => return Ok(None),
                        Err(_) => {}
                    }
                }
                if !adopted_child_alive(*child_pid, *child_birth) {
                    *exited = true;
                    return Ok(Some(ExitStatus::with_exit_code(0)));
                }
                Ok(None)
            }
        }
    }

    pub(in crate::terminal) fn foreground_shell(&self, marked_prompt: bool) -> bool {
        let leader = tcgetpgrp(&self.io).ok().map(Pid::as_raw);
        leader
            .and_then(|pid| u32::try_from(pid).ok())
            .is_some_and(|pid| crate::process::interactive_shell(pid, marked_prompt))
    }

    pub(crate) fn pid(&self) -> Option<u32> {
        match &self.owner {
            PtyOwner::Owned { child } => Some(child.id()),
            PtyOwner::Adopted { child_pid, .. } => Some(*child_pid),
        }
    }

    pub(crate) fn stop(&mut self) -> Option<ExitStatus> {
        let self_pgrp = unsafe { nix::libc::getpgrp() };
        match &mut self.owner {
            PtyOwner::Owned { child } => {
                if let Some(status) = child.try_wait().ok()? {
                    return Some(status.into());
                }
                if let Ok(pgrp) = tcgetpgrp(&self.io) {
                    signal_pgrp(pgrp, self_pgrp, Signal::SIGHUP);
                }
                if let Ok(raw_pid) = i32::try_from(child.id()) {
                    signal_pid_group(raw_pid, self_pgrp, Signal::SIGHUP);
                    let _ = kill(Pid::from_raw(raw_pid), Signal::SIGHUP);
                }
                let deadline = Instant::now() + Duration::from_millis(100);
                while Instant::now() < deadline {
                    if let Some(status) = child.try_wait().ok()? {
                        return Some(status.into());
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                if let Ok(pgrp) = tcgetpgrp(&self.io) {
                    signal_pgrp(pgrp, self_pgrp, Signal::SIGKILL);
                }
                if let Ok(raw_pid) = i32::try_from(child.id()) {
                    signal_pid_group(raw_pid, self_pgrp, Signal::SIGKILL);
                }
                let _ = child.kill();
                child.wait().ok().map(Into::into)
            }
            PtyOwner::Adopted {
                child_pid,
                child_birth,
                #[cfg(target_os = "linux")]
                pidfd,
                exited,
            } => {
                if *exited {
                    return Some(ExitStatus::with_exit_code(0));
                }
                if let Ok(pgrp) = tcgetpgrp(&self.io) {
                    signal_pgrp(pgrp, self_pgrp, Signal::SIGHUP);
                }
                if let Ok(raw_pid) = i32::try_from(*child_pid) {
                    #[cfg(target_os = "linux")]
                    let sent = pidfd
                        .as_ref()
                        .is_some_and(|fd| send_pidfd_signal(fd, nix::libc::SIGHUP));
                    #[cfg(not(target_os = "linux"))]
                    let sent = false;
                    if adopted_child_alive(*child_pid, *child_birth) {
                        signal_pid_group(raw_pid, self_pgrp, Signal::SIGHUP);
                        if !sent {
                            let _ = kill(Pid::from_raw(raw_pid), Signal::SIGHUP);
                        }
                    }
                    let deadline = Instant::now() + Duration::from_millis(100);
                    while Instant::now() < deadline {
                        if !adopted_child_alive_checked(
                            *child_pid,
                            *child_birth,
                            #[cfg(target_os = "linux")]
                            pidfd.as_ref(),
                        ) {
                            *exited = true;
                            return Some(ExitStatus::with_exit_code(0));
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    #[cfg(target_os = "linux")]
                    let killed = pidfd
                        .as_ref()
                        .is_some_and(|fd| send_pidfd_signal(fd, nix::libc::SIGKILL));
                    #[cfg(not(target_os = "linux"))]
                    let killed = false;
                    if adopted_child_alive(*child_pid, *child_birth) {
                        signal_pid_group(raw_pid, self_pgrp, Signal::SIGKILL);
                        if !killed {
                            let _ = kill(Pid::from_raw(raw_pid), Signal::SIGKILL);
                        }
                    }
                }
                *exited = true;
                Some(ExitStatus::with_exit_code(0))
            }
        }
    }
}

fn signal_pgrp(pgrp: Pid, self_pgrp: nix::libc::pid_t, signal: Signal) {
    let raw = pgrp.as_raw();
    if raw > 0 && raw != self_pgrp {
        let _ = killpg(pgrp, signal);
    }
}

fn signal_pid_group(raw_pid: i32, self_pgrp: nix::libc::pid_t, signal: Signal) {
    if raw_pid > 0 && raw_pid != self_pgrp {
        let _ = killpg(Pid::from_raw(raw_pid), signal);
    }
}

impl AsFd for TerminalPty {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.io.as_fd()
    }
}

impl Read for TerminalPty {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.io.read(buf) {
            // Linux returns EIO when the last slave descriptor closes.
            Err(error) if error.raw_os_error() == Some(nix::libc::EIO) => Ok(0),
            result => result,
        }
    }
}

impl Write for TerminalPty {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.io.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.io.flush()
    }
}

impl Drop for TerminalPty {
    fn drop(&mut self) {
        if !self.disarmed {
            self.stop();
        }
    }
}

fn configure_pty_file(fd: OwnedFd) -> Result<File> {
    let _ = fcntl(&fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC));
    let io = File::from(fd);
    let flags = OFlag::from_bits_retain(fcntl(&io, FcntlArg::F_GETFL)?);
    fcntl(&io, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
    Ok(io)
}

fn adopted_child_alive(pid: u32, expected_birth: Option<u64>) -> bool {
    if expected_birth.is_some() {
        return crate::process::is_same_live_process(pid, expected_birth);
    }
    i32::try_from(pid).is_ok_and(|raw| kill(Pid::from_raw(raw), None).is_ok())
}

fn adopted_child_alive_checked(
    pid: u32,
    expected_birth: Option<u64>,
    #[cfg(target_os = "linux")] pidfd: Option<&OwnedFd>,
) -> bool {
    #[cfg(target_os = "linux")]
    if let Some(pidfd) = pidfd {
        let mut fds = [PollFd::new(pidfd.as_fd(), PollFlags::POLLIN)];
        if let Ok(count) = poll(&mut fds, PollTimeout::ZERO) {
            return count == 0;
        }
    }
    adopted_child_alive(pid, expected_birth)
}

#[cfg(target_os = "linux")]
fn open_linux_pidfd(pid: u32) -> Option<OwnedFd> {
    use std::os::fd::FromRawFd;

    let raw = i32::try_from(pid).ok()?;
    let fd = unsafe { nix::libc::syscall(nix::libc::SYS_pidfd_open, raw, 0) };
    if fd < 0 {
        return None;
    }
    // `pidfd_open` sets O_CLOEXEC by default, but ensure FD_CLOEXEC explicitly.
    let owned = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    let _ = fcntl(&owned, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC));
    Some(owned)
}

#[cfg(target_os = "linux")]
fn send_pidfd_signal(pidfd: &OwnedFd, sig: i32) -> bool {
    unsafe {
        nix::libc::syscall(
            nix::libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            sig,
            std::ptr::null::<nix::libc::siginfo_t>(),
            0,
        ) == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_pty_ready(pty: &mut TerminalPty) {
        let mut collected = Vec::new();
        let mut buf = [0u8; 256];
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            match pty.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    collected.extend_from_slice(&buf[..n]);
                    if collected.windows(5).any(|w| w == b"READY") {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("unexpected PTY read error: {e}"),
            }
        }
        assert!(
            collected.windows(5).any(|w| w == b"READY"),
            "output: {:?}",
            String::from_utf8_lossy(&collected)
        );
    }

    #[test]
    fn adopted_pty_survives_original_drop_resizes_and_stops_cleanly() {
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.args(["-c", "echo READY; exec sleep 30"]);
        let viewport = Viewport::new(80, 24).unwrap();

        let mut original = TerminalPty::spawn(cmd, viewport).unwrap();
        let (child_pid, child_birth) = original.child_identity().unwrap();
        let master_fd = original.clone_master_fd().unwrap();
        #[cfg(target_os = "linux")]
        let pidfd = original.open_pidfd();
        original.disarm_for_handoff();
        drop(original);

        let mut adopted = TerminalPty::adopt(
            master_fd,
            child_pid,
            child_birth,
            #[cfg(target_os = "linux")]
            pidfd,
        )
        .unwrap();
        assert_eq!(adopted.pid(), Some(child_pid));
        assert!(adopted.try_wait().unwrap().is_none());

        // Resize via ioctl(TIOCSWINSZ) and verify via TIOCGWINSZ.
        let new_viewport = Viewport::new(100, 32).unwrap();
        adopted.resize(new_viewport, 9, 18).unwrap();
        let mut ws = nix::libc::winsize {
            ws_row: 0,
            ws_col: 0,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe {
            nix::libc::ioctl(
                adopted.as_fd().as_raw_fd(),
                nix::libc::TIOCGWINSZ as _,
                &raw mut ws,
            )
        };
        assert_eq!(rc, 0);
        assert_eq!(
            (ws.ws_col, ws.ws_row, ws.ws_xpixel, ws.ws_ypixel),
            (100, 32, 900, 576)
        );

        // Verify PTY output can still be read from the adopted descriptor.
        assert_pty_ready(&mut adopted);

        assert!(adopted.stop().is_some());
        assert!(adopted.try_wait().unwrap().is_some());
    }

    #[test]
    fn concurrent_pty_spawn_and_stop_under_allocator_pressure() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let stop_allocator = Arc::new(AtomicBool::new(false));
        let allocator_flag = Arc::clone(&stop_allocator);
        let allocator = std::thread::spawn(move || {
            while !allocator_flag.load(Ordering::Relaxed) {
                let mut chunks: Vec<Vec<u8>> = (0..64).map(|idx| vec![idx as u8; 1024]).collect();
                chunks.clear();
            }
        });

        let viewport = Viewport::new(80, 24).unwrap();
        let workers: Vec<_> = (0..6)
            .map(|_| {
                std::thread::spawn(move || {
                    let mut cmd = CommandBuilder::new("/bin/sh");
                    cmd.args(["-c", "echo READY; exec sleep 30"]);
                    let mut pty = TerminalPty::spawn(cmd, viewport).unwrap();
                    assert_pty_ready(&mut pty);
                    assert!(pty.stop().is_some());
                    assert!(pty.try_wait().unwrap().is_some());
                })
            })
            .collect();

        for worker in workers {
            worker.join().unwrap();
        }
        stop_allocator.store(true, Ordering::Relaxed);
        allocator.join().unwrap();
    }
}
