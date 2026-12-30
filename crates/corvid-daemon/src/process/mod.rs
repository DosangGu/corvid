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
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use unix::*;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix {
    use std::collections::VecDeque;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use uuid::Uuid;

    pub(crate) use super::inspection::BirthIdentity;
    use super::inspection::{self, ProcessInspector, ProcessObservation};
    use super::native::Inspector as NativeInspector;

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

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) struct Stat {
        pub(super) parent_pid: u32,
        pub(super) foreground_group: Option<u32>,
        pub(super) birth: BirthIdentity,
        pub(super) exited: bool,
        pub(super) uid: Option<u32>,
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub(crate) struct ProcessSample {
        pub(crate) cwd: Option<PathBuf>,
        pub(crate) process: Option<Option<corvid_protocol::wire::TerminalProcessInfo>>,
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

    pub(crate) struct Probe {
        budget: Arc<ProbeBudget>,
        terminal: Uuid,
        pid: u32,
        expected_parent_pid: Option<u32>,
        next: Instant,
        output_after: Instant,
        birth: Option<BirthIdentity>,
        cwd: Option<PathBuf>,
        last_process: Option<corvid_protocol::wire::TerminalProcessInfo>,
        process_initialized: bool,
    }

    impl Probe {
        pub(crate) fn new(
            budget: Arc<ProbeBudget>,
            pid: u32,
            expected_parent_pid: Option<u32>,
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
                last_process: None,
                process_initialized: false,
            }
        }

        pub(crate) fn next_deadline(&self) -> Instant {
            self.next
        }

        pub(crate) fn sample(&mut self, output: bool) -> ProcessSample {
            let now = Instant::now();
            if output && now >= self.output_after {
                self.next = self.next.min(now);
            }
            if now < self.next || !self.budget.acquire(self.terminal, now) {
                return ProcessSample::default();
            }
            self.next = now + SAMPLE_INTERVAL;
            self.output_after = now + OUTPUT_DEBOUNCE;
            let Some(process) = NativeInspector.open(self.pid).ok() else {
                return ProcessSample::default();
            };
            let Some(stat) = process.stat().ok() else {
                return ProcessSample::default();
            };
            if stat.exited {
                return ProcessSample::default();
            }
            if let Some(birth) = self.birth {
                if birth != stat.birth {
                    return ProcessSample::default();
                }
            } else {
                if self
                    .expected_parent_pid
                    .is_some_and(|ppid| stat.parent_pid != ppid)
                {
                    return ProcessSample::default();
                }
                self.birth = Some(stat.birth);
            }
            let next_cwd = process
                .cwd()
                .ok()
                .filter(|path| path.is_absolute() && self.cwd.as_ref() != Some(path));
            if let Some(ref path) = next_cwd {
                self.cwd = Some(path.clone());
            }

            let next_process = sample_foreground_process_with(&process, &stat, self.pid);
            let process_update = if !self.process_initialized || next_process != self.last_process {
                self.process_initialized = true;
                self.last_process = next_process.clone();
                Some(next_process)
            } else {
                None
            };

            ProcessSample {
                cwd: next_cwd,
                process: process_update,
            }
        }
    }

    fn sanitize_bounded(value: &str, max_bytes: usize) -> String {
        let cleaned = corvid_core::layout::clean_title(value);
        if cleaned.len() <= max_bytes {
            return cleaned;
        }
        let mut end = max_bytes;
        while end > 0 && !cleaned.is_char_boundary(end) {
            end -= 1;
        }
        cleaned[..end].to_owned()
    }

    fn extract_process_info(
        pid: u32,
        handle: &<NativeInspector as ProcessInspector>::Handle,
    ) -> Option<corvid_protocol::wire::TerminalProcessInfo> {
        let path = handle.path().ok()?;
        let base = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("");
        let executable = sanitize_bounded(base, 128);
        if executable.is_empty() {
            return None;
        }
        let argv = handle
            .arguments()
            .ok()
            .map(|bytes| {
                bytes
                    .split(|&byte| byte == 0)
                    .filter(|arg| !arg.is_empty())
                    .take(16)
                    .map(|arg| sanitize_bounded(&String::from_utf8_lossy(arg), 256))
                    .filter(|arg| !arg.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let cwd = handle
            .cwd()
            .ok()
            .and_then(|dir| dir.to_str().map(|s| sanitize_bounded(s, 1024)))
            .filter(|dir| !dir.is_empty());
        Some(corvid_protocol::wire::TerminalProcessInfo {
            pid,
            executable,
            argv,
            cwd,
        })
    }

    fn sample_foreground_process_with(
        root_handle: &<NativeInspector as ProcessInspector>::Handle,
        root_stat: &Stat,
        pty_root_pid: u32,
    ) -> Option<corvid_protocol::wire::TerminalProcessInfo> {
        if let Some(tpgid) = root_stat.foreground_group
            && tpgid != pty_root_pid
            && let Ok(fg_handle) = NativeInspector.open(tpgid)
            && let Ok(fg_stat) = fg_handle.stat()
            && !fg_stat.exited
            && root_stat.uid.is_none_or(|uid| fg_stat.uid == Some(uid))
            && is_ancestor(pty_root_pid, tpgid)
            && let Some(info) = extract_process_info(tpgid, &fg_handle)
        {
            return Some(info);
        }
        extract_process_info(pty_root_pid, root_handle)
    }

    impl Drop for Probe {
        fn drop(&mut self) {
            self.budget.cancel(self.terminal);
        }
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

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn probe_samples_current_process_info_and_deduplicates() {
            let budget = Arc::new(ProbeBudget::default());
            let mut probe = Probe::new(budget, std::process::id(), None, Uuid::new_v4());
            probe.next = Instant::now() - Duration::from_secs(1);

            let first = probe.sample(false);
            assert!(first.cwd.is_some());
            let process = first
                .process
                .expect("initial sample should publish process info")
                .expect("current process info should be available");
            assert_eq!(process.pid, std::process::id());
            assert!(!process.executable.is_empty());
            assert!(process.cwd.is_some());

            probe.next = Instant::now() - Duration::from_secs(1);
            let second = probe.sample(false);
            assert!(second.cwd.is_none());
            assert!(second.process.is_none());
        }
    }
}
