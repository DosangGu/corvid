#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct WaitOutcome {
    pub(super) command: bool,
    pub(super) fd_ready: bool,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) use unix::WorkerWakeup;
#[cfg(windows)]
pub(super) use windows::WorkerWakeup;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix {
    use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd, RawFd};
    use std::time::{Duration, Instant};

    use nix::errno::Errno;
    use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl};
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use nix::unistd::{pipe, read, write};

    use super::WaitOutcome;

    pub(in crate::terminal) struct WorkerWakeup {
        read_fd: OwnedFd,
        write_fd: OwnedFd,
    }

    impl WorkerWakeup {
        pub(in crate::terminal) fn new() -> anyhow::Result<Self> {
            let (read_fd, write_fd) = pipe()?;
            for fd in [&read_fd, &write_fd] {
                fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
                let flags = OFlag::from_bits_truncate(fcntl(fd, FcntlArg::F_GETFL)?);
                fcntl(fd, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
            }
            Ok(Self { read_fd, write_fd })
        }

        pub(in crate::terminal) fn signal(&self) {
            let _ = write(&self.write_fd, &[1u8]);
        }

        pub(in crate::terminal) fn drain(&self) {
            let mut buf = [0u8; 64];
            loop {
                match read(&self.read_fd, &mut buf) {
                    Ok(0) => break,
                    Ok(_) => continue,
                    Err(Errno::EAGAIN) => break,
                    Err(Errno::EINTR) => continue,
                    Err(_) => break,
                }
            }
        }

        pub(in crate::terminal) fn wait(
            &self,
            extra_fd: Option<RawFd>,
            timeout: Option<Duration>,
        ) -> WaitOutcome {
            let deadline = timeout.map(|d| Instant::now() + d);
            loop {
                let remaining = match deadline {
                    Some(deadline) => {
                        let left = deadline.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            return WaitOutcome::default();
                        }
                        PollTimeout::try_from(left).unwrap_or(PollTimeout::MAX)
                    }
                    None => PollTimeout::NONE,
                };
                let result = if let Some(fd) = extra_fd {
                    let borrowed = unsafe { BorrowedFd::borrow_raw(fd) };
                    let mut fds = [
                        PollFd::new(self.read_fd.as_fd(), PollFlags::POLLIN),
                        PollFd::new(borrowed, PollFlags::POLLIN),
                    ];
                    poll(&mut fds, remaining).map(|count| {
                        (
                            count,
                            fds[0].revents().is_some_and(|flags| !flags.is_empty()),
                            fds[1].revents().is_some_and(|flags| !flags.is_empty()),
                        )
                    })
                } else {
                    let mut fds = [PollFd::new(self.read_fd.as_fd(), PollFlags::POLLIN)];
                    poll(&mut fds, remaining).map(|count| {
                        (
                            count,
                            fds[0].revents().is_some_and(|flags| !flags.is_empty()),
                            false,
                        )
                    })
                };
                match result {
                    Ok((0, _, _)) => return WaitOutcome::default(),
                    Ok((_, command, fd_ready)) => {
                        if command {
                            self.drain();
                        }
                        return WaitOutcome { command, fd_ready };
                    }
                    Err(Errno::EINTR) => continue,
                    Err(_) => return WaitOutcome::default(),
                }
            }
        }
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use std::os::fd::AsRawFd as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use nix::unistd::{pipe, write};

    use super::{WaitOutcome, WorkerWakeup};

    #[test]
    fn worker_sleeps_event_driven_when_idle_and_wakes_immediately_on_output_and_command() {
        let wakeup = Arc::new(WorkerWakeup::new().unwrap());
        let (extra_read, extra_write) = pipe().unwrap();

        let start = Instant::now();
        let outcome = wakeup.wait(
            Some(extra_read.as_raw_fd()),
            Some(Duration::from_millis(60)),
        );
        assert_eq!(outcome, WaitOutcome::default());
        assert!(start.elapsed() >= Duration::from_millis(45));

        let sender_wakeup = Arc::clone(&wakeup);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            sender_wakeup.signal();
        });
        let start = Instant::now();
        let outcome = wakeup.wait(None, Some(Duration::from_secs(2)));
        handle.join().unwrap();
        assert_eq!(
            outcome,
            WaitOutcome {
                command: true,
                fd_ready: false,
            }
        );
        assert!(start.elapsed() < Duration::from_millis(500));

        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let _ = write(&extra_write, b"x");
        });
        let start = Instant::now();
        let outcome = wakeup.wait(Some(extra_read.as_raw_fd()), Some(Duration::from_secs(2)));
        writer.join().unwrap();
        assert_eq!(
            outcome,
            WaitOutcome {
                command: false,
                fd_ready: true,
            }
        );
        assert!(start.elapsed() < Duration::from_millis(500));

        // Verify concurrent signal() and drain() never poison wakeup state.
        let done = Arc::new(AtomicBool::new(false));
        let race_wakeup = Arc::clone(&wakeup);
        let race_done = Arc::clone(&done);
        let producer = std::thread::spawn(move || {
            for _ in 0..200 {
                race_wakeup.signal();
            }
            race_done.store(true, Ordering::Release);
        });
        while !done.load(Ordering::Acquire) {
            wakeup.drain();
        }
        producer.join().unwrap();
        wakeup.drain();
        wakeup.signal();
        let outcome = wakeup.wait(None, Some(Duration::from_millis(200)));
        assert!(outcome.command, "signal after concurrent drain must wake");
    }
}

#[cfg(windows)]
mod windows {
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    use super::WaitOutcome;

    pub(in crate::terminal) struct WorkerWakeup {
        signaled: Mutex<bool>,
        cv: Condvar,
    }

    impl WorkerWakeup {
        pub(in crate::terminal) fn new() -> anyhow::Result<Self> {
            Ok(Self {
                signaled: Mutex::new(false),
                cv: Condvar::new(),
            })
        }

        pub(in crate::terminal) fn signal(&self) {
            let mut signaled = self.signaled.lock().unwrap_or_else(|e| e.into_inner());
            *signaled = true;
            self.cv.notify_one();
        }

        pub(in crate::terminal) fn wait(
            &self,
            _extra_fd: Option<()>,
            timeout: Option<Duration>,
        ) -> WaitOutcome {
            let mut signaled = self.signaled.lock().unwrap_or_else(|e| e.into_inner());
            if *signaled {
                *signaled = false;
                return WaitOutcome {
                    command: true,
                    fd_ready: false,
                };
            }
            let woken = match timeout {
                Some(duration) if duration.is_zero() => false,
                Some(duration) => {
                    let (guard, _) = self
                        .cv
                        .wait_timeout_while(signaled, duration, |ready| !*ready)
                        .unwrap_or_else(|e| e.into_inner());
                    signaled = guard;
                    *signaled
                }
                None => {
                    signaled = self
                        .cv
                        .wait_while(signaled, |ready| !*ready)
                        .unwrap_or_else(|e| e.into_inner());
                    *signaled
                }
            };
            if woken {
                *signaled = false;
            }
            WaitOutcome {
                command: woken,
                fd_ready: false,
            }
        }
    }
}
