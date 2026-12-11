use std::io::{self, Read, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub struct RunOptions<'a> {
    pub stdin: Option<&'a [u8]>,
    pub max_stdout: Option<usize>,
    pub max_stderr: Option<usize>,
    pub timeout: Duration,
    pub poll_interval: Duration,
}

pub struct BoundedOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

#[derive(Debug)]
pub enum RunError {
    Spawn(io::Error),
    TimedOut,
    Wait(io::Error),
}

/// Runs `cmd` with bounded pipe capture, optional stdin, a wall-clock timeout,
/// and process-group / Job Object isolation so descendants cannot outlive timeout
/// or hold stdout/stderr pipes open across `join()`.
pub fn run_bounded(mut cmd: Command, opts: RunOptions<'_>) -> Result<BoundedOutput, RunError> {
    cmd.stdin(if opts.stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    cmd.stdout(if opts.max_stdout.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    cmd.stderr(if opts.max_stderr.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        unsafe {
            cmd.pre_exec(|| {
                nix::libc::setpgid(0, 0);
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().map_err(RunError::Spawn)?;

    #[cfg(unix)]
    let pgid = i32::try_from(child.id()).ok().filter(|&pid| pid > 0);

    #[cfg(windows)]
    let job = WindowsJobGuard::assign(&child);

    let stdin_handle = opts.stdin.map(|bytes| {
        let mut stdin = child.stdin.take();
        let data = bytes.to_vec();
        thread::spawn(move || {
            if let Some(mut stdin) = stdin.take() {
                let _ = stdin.write_all(&data);
            }
        })
    });

    let stdout_handle = opts.max_stdout.map(|limit| {
        let mut stdout = child.stdout.take();
        thread::spawn(move || read_bounded(stdout.take(), limit))
    });

    let stderr_handle = opts.max_stderr.map(|limit| {
        let mut stderr = child.stderr.take();
        thread::spawn(move || read_bounded(stderr.take(), limit))
    });

    let deadline = Instant::now() + opts.timeout;
    let poll_interval = opts.poll_interval.max(Duration::from_millis(1));

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_tree(
                        &mut child,
                        #[cfg(unix)]
                        pgid,
                        #[cfg(windows)]
                        job.as_ref(),
                    );
                    break Err(RunError::TimedOut);
                }
                thread::sleep(poll_interval);
            }
            Err(err) => {
                kill_tree(
                    &mut child,
                    #[cfg(unix)]
                    pgid,
                    #[cfg(windows)]
                    job.as_ref(),
                );
                break Err(RunError::Wait(err));
            }
        }
    };

    // Ensure any orphaned grandchildren holding stdout/stderr pipes are killed
    // before joining reader threads, even if the direct child already exited.
    #[cfg(unix)]
    if let Some(pgid) = pgid {
        unsafe {
            nix::libc::killpg(pgid, nix::libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    if let Some(job) = job {
        job.terminate();
    }

    if let Some(handle) = stdin_handle {
        let _ = handle.join();
    }
    let stdout = stdout_handle
        .map(|handle| handle.join().unwrap_or_default())
        .unwrap_or_default();
    let stderr = stderr_handle
        .map(|handle| handle.join().unwrap_or_default())
        .unwrap_or_default();

    status.map(|status| BoundedOutput {
        status,
        stdout,
        stderr,
    })
}

fn read_bounded(pipe: Option<impl Read>, limit: usize) -> Vec<u8> {
    let Some(pipe) = pipe else {
        return Vec::new();
    };
    let mut buf = Vec::new();
    let _ = pipe.take(limit as u64).read_to_end(&mut buf);
    buf
}

fn kill_tree(
    child: &mut Child,
    #[cfg(unix)] pgid: Option<i32>,
    #[cfg(windows)] job: Option<&WindowsJobGuard>,
) {
    #[cfg(unix)]
    if let Some(pgid) = pgid {
        unsafe {
            nix::libc::killpg(pgid, nix::libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    if let Some(job) = job {
        job.terminate();
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(windows)]
struct WindowsJobGuard(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl WindowsJobGuard {
    fn assign(child: &Child) -> Option<Self> {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };

        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return None;
        }
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            unsafe {
                CloseHandle(job);
            }
            return None;
        }
        let assigned = unsafe { AssignProcessToJobObject(job, child.as_raw_handle()) };
        if assigned == 0 {
            unsafe {
                CloseHandle(job);
            }
            return None;
        }
        Some(Self(job))
    }

    fn terminate(&self) {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        unsafe {
            TerminateJobObject(self.0, 1);
        }
    }
}

#[cfg(windows)]
impl Drop for WindowsJobGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        unsafe {
            CloseHandle(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_bounded_output_and_truncates_at_limit() {
        let mut cmd = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.args(["/C", "echo 0123456789abcdef"]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", "printf 0123456789abcdef"]);
            c
        };
        cmd.env_remove("ENV");
        let out = run_bounded(
            cmd,
            RunOptions {
                stdin: None,
                max_stdout: Some(6),
                max_stderr: Some(64),
                timeout: Duration::from_secs(5),
                poll_interval: Duration::from_millis(5),
            },
        )
        .unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, b"012345");
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_grandchild_holding_stdout_without_hanging() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30 & wait"]);
        let started = Instant::now();
        let err = run_bounded(
            cmd,
            RunOptions {
                stdin: None,
                max_stdout: Some(64),
                max_stderr: Some(64),
                timeout: Duration::from_millis(100),
                poll_interval: Duration::from_millis(5),
            },
        );
        assert!(matches!(err, Err(RunError::TimedOut)));
        assert!(started.elapsed() < Duration::from_secs(3));
    }
}
