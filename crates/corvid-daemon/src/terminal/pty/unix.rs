use std::collections::BTreeSet;
use std::ffi::{CStr, OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use corvid_core::Viewport;
use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl};
#[cfg(target_os = "linux")]
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::signal::{Signal, kill, killpg};
use nix::unistd::{Pid, User, geteuid, tcgetpgrp};
use portable_pty::{CommandBuilder, ExitStatus};

const STOP_HUP_WAIT: Duration = Duration::from_millis(100);
const STOP_KILL_WAIT: Duration = Duration::from_secs(2);
const STOP_KILL_RESEND: Duration = Duration::from_millis(500);
const MAX_DETACHED_REAPERS: usize = 16;

static DETACHED_REAPERS: AtomicUsize = AtomicUsize::new(0);

pub struct TerminalPty {
    owner: PtyOwner,
    io: Option<File>,
    disarmed: bool,
}

enum PtyOwner {
    Owned {
        child: Option<Child>,
        exited: Option<ExitStatus>,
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
        let winsize = nix::libc::winsize {
            ws_row: pty_size.rows,
            ws_col: pty_size.cols,
            ws_xpixel: pty_size.pixel_width,
            ws_ypixel: pty_size.pixel_height,
        };
        let (master, slave) = open_cloexec_pty(&winsize)?;
        let io = configure_pty_file(master)?;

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

        let stdin = File::from(slave.try_clone()?);
        let stdout = File::from(slave.try_clone()?);
        let stderr = File::from(slave);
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
            owner: PtyOwner::Owned {
                child: Some(child),
                exited: None,
            },
            io: Some(io),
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
            io: Some(io),
            disarmed: false,
        })
    }

    pub fn clone_master_fd(&self) -> Result<OwnedFd> {
        let io = self
            .io
            .as_ref()
            .context("terminal PTY master already closed")?;
        Ok(io.as_fd().try_clone_to_owned()?)
    }

    pub fn master_fd(&self) -> Option<BorrowedFd<'_>> {
        self.io.as_ref().map(File::as_fd)
    }

    pub fn child_identity(&self) -> Option<(u32, Option<u64>)> {
        match &self.owner {
            PtyOwner::Owned { child, .. } => {
                let pid = child.as_ref()?.id();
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
            PtyOwner::Owned { child, .. } => open_linux_pidfd(child.as_ref()?.id()),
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
        let Some(io) = &self.io else {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe).into());
        };
        let pty_size = corvid_vt::shell::pty_size(viewport, cell_width_px, cell_height_px);
        let winsize = nix::libc::winsize {
            ws_row: pty_size.rows,
            ws_col: pty_size.cols,
            ws_xpixel: pty_size.pixel_width,
            ws_ypixel: pty_size.pixel_height,
        };
        let rc = unsafe {
            nix::libc::ioctl(
                io.as_raw_fd(),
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
            PtyOwner::Owned { child, exited } => {
                if let Some(status) = exited {
                    return Ok(Some(status.clone()));
                }
                if let Some(child) = child.as_mut()
                    && let Some(status) = child.try_wait()?
                {
                    let status: ExitStatus = status.into();
                    *exited = Some(status.clone());
                    return Ok(Some(status));
                }
                Ok(None)
            }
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
        let Some(io) = &self.io else {
            return false;
        };
        let leader = tcgetpgrp(io).ok().map(Pid::as_raw);
        leader
            .and_then(|pid| u32::try_from(pid).ok())
            .is_some_and(|pid| crate::process::interactive_shell(pid, marked_prompt))
    }

    pub(in crate::terminal) fn raw_fd(&self) -> Option<std::os::fd::RawFd> {
        self.io.as_ref().map(AsRawFd::as_raw_fd)
    }

    pub(in crate::terminal) fn try_clone_io_fd(&self) -> Option<OwnedFd> {
        self.io
            .as_ref()
            .and_then(|io| io.as_fd().try_clone_to_owned().ok())
    }

    pub(in crate::terminal) fn is_adopted(&self) -> bool {
        matches!(self.owner, PtyOwner::Adopted { .. })
    }

    pub(crate) fn pid(&self) -> Option<u32> {
        match &self.owner {
            PtyOwner::Owned { child, .. } => child.as_ref().map(Child::id),
            PtyOwner::Adopted { child_pid, .. } => Some(*child_pid),
        }
    }

    pub(crate) fn stop(&mut self) -> Option<ExitStatus> {
        let self_pgrp = unsafe { nix::libc::getpgrp() };
        match &mut self.owner {
            PtyOwner::Owned { child, exited } => {
                if let Some(status) = exited {
                    self.io = None;
                    return Some(status.clone());
                }
                let Some(child_ref) = child.as_mut() else {
                    self.io = None;
                    return None;
                };
                if let Some(status) = child_ref.try_wait().ok()? {
                    let status: ExitStatus = status.into();
                    *exited = Some(status.clone());
                    self.io = None;
                    return Some(status);
                }
                if let Some(io) = &self.io
                    && let Ok(pgrp) = tcgetpgrp(io)
                {
                    signal_pgrp(pgrp, self_pgrp, Signal::SIGHUP);
                }
                if let Ok(raw_pid) = i32::try_from(child_ref.id()) {
                    signal_pid_group(raw_pid, self_pgrp, Signal::SIGHUP);
                    let _ = kill(Pid::from_raw(raw_pid), Signal::SIGHUP);
                }
                let deadline = Instant::now() + STOP_HUP_WAIT;
                while Instant::now() < deadline {
                    if let Some(status) = child_ref.try_wait().ok()? {
                        let status: ExitStatus = status.into();
                        *exited = Some(status.clone());
                        self.io = None;
                        return Some(status);
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                if let Some(io) = &self.io
                    && let Ok(pgrp) = tcgetpgrp(io)
                {
                    signal_pgrp(pgrp, self_pgrp, Signal::SIGKILL);
                }
                if let Ok(raw_pid) = i32::try_from(child_ref.id()) {
                    signal_pid_group(raw_pid, self_pgrp, Signal::SIGKILL);
                }
                let _ = child_ref.kill();
                // Close the master PTY descriptor before waiting so slave writers
                // observe EIO/SIGHUP immediately instead of blocking teardown.
                self.io = None;

                let kill_started = Instant::now();
                let kill_deadline = kill_started + STOP_KILL_WAIT;
                let mut resent = false;
                while Instant::now() < kill_deadline {
                    if let Some(status) = child_ref.try_wait().ok()? {
                        let status: ExitStatus = status.into();
                        *exited = Some(status.clone());
                        return Some(status);
                    }
                    if !resent && kill_started.elapsed() >= STOP_KILL_RESEND {
                        resent = true;
                        if let Ok(raw_pid) = i32::try_from(child_ref.id()) {
                            signal_pid_group(raw_pid, self_pgrp, Signal::SIGKILL);
                        }
                        let _ = child_ref.kill();
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                if let Some(stuck) = child.take() {
                    detach_reaper(stuck);
                }
                None
            }
            PtyOwner::Adopted {
                child_pid,
                child_birth,
                #[cfg(target_os = "linux")]
                pidfd,
                exited,
            } => {
                if *exited {
                    self.io = None;
                    return Some(ExitStatus::with_exit_code(0));
                }
                if let Some(io) = &self.io
                    && let Ok(pgrp) = tcgetpgrp(io)
                {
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
                    let deadline = Instant::now() + STOP_HUP_WAIT;
                    while Instant::now() < deadline {
                        if !adopted_child_alive_checked(
                            *child_pid,
                            *child_birth,
                            #[cfg(target_os = "linux")]
                            pidfd.as_ref(),
                        ) {
                            *exited = true;
                            self.io = None;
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
                self.io = None;
                *exited = true;
                Some(ExitStatus::with_exit_code(0))
            }
        }
    }
}

fn detach_reaper(mut child: Child) {
    let pid = child.id();
    eprintln!(
        "corvid-daemon: PTY child pid={pid} did not exit within {:?} after SIGKILL; detaching reaper",
        STOP_KILL_WAIT
    );
    if DETACHED_REAPERS
        .try_update(Ordering::AcqRel, Ordering::Relaxed, |count| {
            (count < MAX_DETACHED_REAPERS).then_some(count + 1)
        })
        .is_err()
    {
        return;
    }
    if std::thread::Builder::new()
        .name("corvid-pty-reap".into())
        .spawn(move || {
            let _ = child.wait();
            DETACHED_REAPERS.fetch_sub(1, Ordering::Release);
        })
        .is_err()
    {
        DETACHED_REAPERS.fetch_sub(1, Ordering::Release);
    }
}

fn open_cloexec_pty(winsize: &nix::libc::winsize) -> Result<(OwnedFd, OwnedFd)> {
    let master = nix::fcntl::open(
        "/dev/ptmx",
        OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    )
    .context("opening /dev/ptmx")?;
    if unsafe { nix::libc::grantpt(master.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error()).context("grantpt failed");
    }
    if unsafe { nix::libc::unlockpt(master.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error()).context("unlockpt failed");
    }
    let slave_path = pty_slave_path(&master)?;
    let slave = nix::fcntl::open(
        slave_path.as_path(),
        OFlag::O_RDWR | OFlag::O_NOCTTY | OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    )
    .context("opening PTY slave device")?;
    if unsafe {
        nix::libc::ioctl(
            slave.as_raw_fd(),
            nix::libc::TIOCSWINSZ as _,
            winsize as *const nix::libc::winsize,
        )
    } == -1
    {
        return Err(io::Error::last_os_error()).context("setting PTY window size");
    }
    Ok((master, slave))
}

#[cfg(target_os = "macos")]
fn pty_slave_path(master: &OwnedFd) -> Result<std::path::PathBuf> {
    let mut buf = [0 as nix::libc::c_char; 128];
    if unsafe {
        nix::libc::ioctl(
            master.as_raw_fd(),
            nix::libc::TIOCPTYGNAME as _,
            buf.as_mut_ptr(),
        )
    } == -1
    {
        return Err(io::Error::last_os_error()).context("TIOCPTYGNAME failed");
    }
    let name = unsafe { CStr::from_ptr(buf.as_ptr()) };
    Ok(Path::new(OsStr::from_bytes(name.to_bytes())).to_path_buf())
}

#[cfg(target_os = "linux")]
fn pty_slave_path(master: &OwnedFd) -> Result<std::path::PathBuf> {
    let mut buf = [0 as nix::libc::c_char; 128];
    let rc = unsafe { nix::libc::ptsname_r(master.as_raw_fd(), buf.as_mut_ptr(), buf.len()) };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc)).context("ptsname_r failed");
    }
    let name = unsafe { CStr::from_ptr(buf.as_ptr()) };
    Ok(Path::new(OsStr::from_bytes(name.to_bytes())).to_path_buf())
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

impl Read for TerminalPty {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(io) = &mut self.io else {
            return Ok(0);
        };
        match io.read(buf) {
            // Linux returns EIO when the last slave descriptor closes.
            Err(error) if error.raw_os_error() == Some(nix::libc::EIO) => Ok(0),
            result => result,
        }
    }
}

impl Write for TerminalPty {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let Some(io) = &mut self.io else {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        };
        io.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        let Some(io) = &mut self.io else {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        };
        io.flush()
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
                adopted.master_fd().unwrap().as_raw_fd(),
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

    #[test]
    fn spawn_sets_cloexec_on_master_fd() {
        let mut cmd = CommandBuilder::new("/bin/sleep");
        cmd.arg("30");
        let viewport = Viewport::new(80, 24).unwrap();
        let mut pty = TerminalPty::spawn(cmd, viewport).unwrap();
        let flags = fcntl(pty.master_fd().unwrap(), FcntlArg::F_GETFD).unwrap();
        assert_ne!(flags & FdFlag::FD_CLOEXEC.bits(), 0);
        assert!(pty.stop().is_some());
        assert!(pty.master_fd().is_none());
    }

    #[test]
    fn stop_kills_sighup_ignoring_child_within_bound() {
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.args(["-c", "trap '' HUP; echo READY; exec sleep 30"]);
        let viewport = Viewport::new(80, 24).unwrap();
        let mut pty = TerminalPty::spawn(cmd, viewport).unwrap();
        assert_pty_ready(&mut pty);

        let started = Instant::now();
        let status = pty.stop();
        assert!(status.is_some());
        assert!(
            started.elapsed() < STOP_KILL_WAIT,
            "stop took {:?} for SIGHUP-ignoring child",
            started.elapsed()
        );
        assert!(pty.try_wait().unwrap().is_some());
    }
}
