#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::{ProcessKey, shell_has_no_child};

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod inspection;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[cfg_attr(target_os = "linux", path = "linux.rs")]
#[cfg_attr(target_os = "macos", path = "macos.rs")]
mod native;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use unix::Stat;
#[cfg(target_os = "linux")]
use unix::environment_path;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use unix::*;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix {
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::{ffi::OsStringExt, fs::MetadataExt};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use uuid::Uuid;

    pub(crate) use super::inspection::BirthIdentity;
    use super::inspection::{self, ProcessInspector, ProcessObservation};
    use super::native::Inspector as NativeInspector;
    pub(crate) use super::native::boot_id;

    const PROBE_SPACING: Duration = Duration::from_millis(50);
    const SAMPLE_INTERVAL: Duration = Duration::from_secs(2);
    const OUTPUT_DEBOUNCE: Duration = Duration::from_millis(500);

    #[derive(Default)]
    pub(crate) struct ProbeBudget(Mutex<ProbeSchedule>);

    #[derive(Default)]
    struct ProbeSchedule {
        next: Option<Instant>,
        waiting: VecDeque<Uuid>,
    }

    impl ProbeBudget {
        fn acquire(&self, terminal: Uuid, now: Instant) -> bool {
            let mut schedule = self.0.lock().expect("probe budget lock poisoned");
            if !schedule.waiting.contains(&terminal) {
                schedule.waiting.push_back(terminal);
            }
            if schedule.waiting.front() != Some(&terminal)
                || schedule.next.is_some_and(|deadline| now < deadline)
            {
                return false;
            }
            schedule.waiting.pop_front();
            schedule.next = Some(now + PROBE_SPACING);
            true
        }

        fn cancel(&self, terminal: Uuid) {
            let mut schedule = self.0.lock().expect("probe budget lock poisoned");
            schedule.waiting.retain(|waiting| *waiting != terminal);
        }
    }

    #[allow(dead_code)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) struct Stat {
        pub(super) parent_pid: u32,
        pub(super) process_group: i32,
        pub(super) tty: i32,
        pub(super) birth: BirthIdentity,
        pub(super) foreground_group: Option<i32>,
        pub(super) exited: bool,
        pub(super) uid: Option<u32>,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct ProgramOwnerInfo {
        pub(crate) uid: Option<u32>,
        pub(crate) parent_pid: u32,
        pub(crate) birth: BirthIdentity,
        pub(crate) cwd: Option<PathBuf>,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum OwnerLookupError {
        Gone,
        Unavailable,
    }

    #[allow(dead_code)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct Executable {
        pub(super) device: u64,
        pub(super) inode: u64,
    }

    impl Executable {
        #[allow(dead_code)]
        pub(crate) fn read(path: &Path) -> Option<Self> {
            let metadata = fs::metadata(path).ok()?;
            metadata.is_file().then_some(Self {
                device: metadata.dev(),
                inode: metadata.ino(),
            })
        }
    }

    pub(crate) struct Probe {
        budget: Arc<ProbeBudget>,
        terminal: Uuid,
        pid: u32,
        expected_parent_pid: Option<u32>,
        next: Instant,
        output_after: Instant,
        birth: Option<BirthIdentity>,
        cwd: Option<PathBuf>,
    }

    impl Probe {
        pub(crate) fn new(
            budget: Arc<ProbeBudget>,
            pid: u32,
            expected_parent_pid: Option<u32>,
            _boot_id: Uuid,
            terminal: Uuid,
        ) -> Self {
            let stagger = Duration::from_millis((terminal.as_u128() % 2_000) as u64);
            let now = Instant::now();
            let birth = NativeInspector
                .open(pid)
                .ok()
                .and_then(|process| process.stat().ok())
                .filter(|stat| expected_parent_pid.is_none_or(|ppid| stat.parent_pid == ppid))
                .map(|stat| stat.birth);
            Self {
                budget,
                terminal,
                pid,
                expected_parent_pid,
                next: now + stagger,
                output_after: now + OUTPUT_DEBOUNCE,
                birth,
                cwd: None,
            }
        }

        pub(crate) fn sample(&mut self, output: bool) -> Option<PathBuf> {
            let now = Instant::now();
            if output && now >= self.output_after {
                self.next = self.next.min(now);
            }
            if now < self.next || !self.budget.acquire(self.terminal, now) {
                return None;
            }
            self.next = now + SAMPLE_INTERVAL;
            self.output_after = now + OUTPUT_DEBOUNCE;
            let process = NativeInspector.open(self.pid).ok()?;
            let stat = process.stat().ok()?;
            if stat.exited {
                return None;
            }
            if let Some(birth) = self.birth {
                if birth != stat.birth {
                    return None;
                }
            } else {
                if self
                    .expected_parent_pid
                    .is_some_and(|ppid| stat.parent_pid != ppid)
                {
                    return None;
                }
                self.birth = Some(stat.birth);
            }
            let path = process.cwd().ok()?;
            if !path.is_absolute() || self.cwd.as_ref() == Some(&path) {
                return None;
            }
            self.cwd = Some(path.clone());
            Some(path)
        }
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            self.budget.cancel(self.terminal);
        }
    }

    #[allow(dead_code)]
    pub(super) fn environment_path(bytes: &[u8]) -> Option<OsString> {
        bytes
            .split(|&byte| byte == 0)
            .find_map(|entry| entry.strip_prefix(b"PATH="))
            .map(|path| OsString::from_vec(path.to_vec()))
    }

    /// Checked on a wheel history request, including after the shell execs another image.
    pub(crate) fn interactive_shell(pid: u32, marked_prompt: bool) -> bool {
        let Ok(process) = NativeInspector.open(pid) else {
            return false;
        };
        let Ok(path) = process.path() else {
            return false;
        };
        let name = path.file_name().and_then(|name| name.to_str());
        let known_shell = matches!(
            name,
            Some(
                "sh" | "ash"
                    | "bash"
                    | "dash"
                    | "zsh"
                    | "ksh"
                    | "mksh"
                    | "fish"
                    | "csh"
                    | "tcsh"
                    | "nu"
                    | "pwsh"
            )
        );
        if !known_shell
            && std::env::var_os("SHELL")
                .and_then(|shell| fs::canonicalize(shell).ok())
                .is_none_or(|shell| shell != path)
        {
            return false;
        }
        if marked_prompt {
            return true;
        }
        let Ok(argv) = process.arguments() else {
            return false;
        };
        let mut args = argv.split(|&byte| byte == 0);
        args.next();
        args.filter(|arg| !arg.is_empty()).all(|arg| {
            matches!(
                arg,
                b"--login" | b"--interactive" | b"--noprofile" | b"--norc" | b"--no-config"
            ) || arg.strip_prefix(b"-").is_some_and(|flags| {
                !flags.is_empty() && flags.iter().all(|flag| b"ilf".contains(flag))
            })
        })
    }

    pub(crate) fn birth_token(pid: u32) -> Option<u64> {
        NativeInspector
            .open(pid)
            .ok()?
            .stat()
            .ok()
            .filter(|stat| !stat.exited)
            .map(|stat| stat.birth.wire_value())
    }

    pub(crate) fn is_same_live_process(pid: u32, expected_birth: Option<u64>) -> bool {
        let Ok(process) = NativeInspector.open(pid) else {
            return false;
        };
        let Ok(stat) = process.stat() else {
            return false;
        };
        if stat.exited {
            return false;
        }
        expected_birth.is_none_or(|birth| stat.birth.wire_value() == birth)
    }

    pub(crate) fn inspect_program_owner(pid: u32) -> Result<ProgramOwnerInfo, OwnerLookupError> {
        let map_err = |err: inspection::ObservationError| match err {
            inspection::ObservationError::Gone => OwnerLookupError::Gone,
            _ => OwnerLookupError::Unavailable,
        };
        let process = NativeInspector.open(pid).map_err(map_err)?;
        let stat = process.stat().map_err(map_err)?;
        if stat.exited {
            return Err(OwnerLookupError::Gone);
        }
        let cwd = process.cwd().ok().filter(|path| path.is_absolute());
        Ok(ProgramOwnerInfo {
            uid: stat.uid,
            parent_pid: stat.parent_pid,
            birth: stat.birth,
            cwd,
        })
    }

    /// Returns true when `ancestor_pid` is a strict process-tree ancestor of `descendant_pid`.
    pub(crate) fn is_ancestor(ancestor_pid: u32, descendant_pid: u32) -> bool {
        if ancestor_pid == 0 || descendant_pid == 0 || ancestor_pid == descendant_pid {
            return false;
        }
        let mut current = descendant_pid;
        let mut visited = [0u32; 32];
        for i in 0..visited.len() {
            visited[i] = current;
            let Ok(process) = NativeInspector.open(current) else {
                return false;
            };
            let Ok(stat) = process.stat() else {
                return false;
            };
            let parent = stat.parent_pid;
            if parent == ancestor_pid {
                return true;
            }
            if parent == 0 || parent == current || visited[..=i].contains(&parent) {
                return false;
            }
            current = parent;
        }
        false
    }
}
