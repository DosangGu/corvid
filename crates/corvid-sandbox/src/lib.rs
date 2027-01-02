//! OS-level process sandboxing and environment scrubbing for native Corvid plugins.
//!
//! Every spawned plugin receives a scrubbed environment (`BASE_ENV_ALLOWLIST`
//! removes `OSC7577_TOKEN`, credentials, and display variables outside
//! `SandboxProfile::UiSurface`), process-group or Job-Object lifetime binding
//! (`ENV_HOST_LIFETIME_STDIN` on Unix, Job Object on Windows), and the native
//! backend enforcement for the active platform (Linux Landlock + seccomp-bpf,
//! macOS Seatbelt, Windows Restricted Token + Job Object).

use std::ffi::OsString;
use std::path::PathBuf;
#[cfg(not(windows))]
use std::process::Child;
use std::process::{Command, ExitStatus, Stdio};

use anyhow::Result;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

/// Env var set to `"1"` on Unix when stdin EOF signals parent host exit.
pub const ENV_HOST_LIFETIME_STDIN: &str = "CORVID_HOST_LIFETIME_STDIN";
/// Env var carrying the launching host PID for Windows liveness monitoring.
pub const ENV_HOST_PID: &str = "CORVID_HOST_PID";
/// Env var carrying the host process creation time to guard against PID reuse.
pub const ENV_HOST_START_TIME: &str = "CORVID_HOST_START_TIME";

/// Resource isolation tier enforced for a native plugin subprocess.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SandboxProfile {
    /// Headless background worker: no display sockets, restricted filesystem,
    /// and local IPC only to ExtensionHost.
    Strict,
    /// Offscreen `ui.pane` renderer positioned strictly between `Strict` and
    /// `UiSurface`: adds read-only fonts, RAM SHM, and optional headless GPU
    /// render nodes while denying display sockets, arbitrary disk, direct
    /// network, credentials, and daemon sockets.
    OffscreenPane,
    /// Desktop UI surface process granted window-system display variables and
    /// display sockets while remaining isolated from credentials and daemon sockets.
    UiSurface,
}

/// Behavior when a host platform lacks required sandbox primitives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SandboxFallback {
    /// Degrade to environment scrubbing and report `SandboxEnforceMode::Degraded`.
    EnforceOrDegrade,
    /// Refuse to spawn the plugin unless full OS sandboxing succeeds.
    FailClosed,
}

/// Effective sandbox enforcement level achieved when spawning a child process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SandboxEnforceMode {
    Enforced,
    Degraded,
    Unsupported,
}

/// Diagnostic summary of the sandbox backend applied to a spawned child.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxStatus {
    pub mode: SandboxEnforceMode,
    pub backend: String,
    pub detail: Option<String>,
}

/// Launch configuration and directory/profile policy passed to `spawn_sandboxed`.
#[derive(Clone, Debug)]
pub struct SandboxPolicy {
    pub plugin_id: String,
    pub profile: SandboxProfile,
    pub fallback: SandboxFallback,
    pub executable_path: PathBuf,
    pub args: Vec<String>,
    pub current_dir: Option<PathBuf>,
    pub install_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub plugin_data_dir: PathBuf,
    pub extra_ro_dirs: Vec<PathBuf>,
    pub env: Vec<(String, String)>,
}

/// Handle to a sandboxed child process, owning its host-liveness channel or Job Object.
pub struct SandboxedChild {
    #[cfg(not(windows))]
    child: Child,
    #[cfg(windows)]
    child: windows::WinChild,
    status: SandboxStatus,
    #[cfg(unix)]
    reaped: bool,
    #[cfg(unix)]
    _stdin_keepalive: Option<std::process::ChildStdin>,
    #[cfg(windows)]
    _job_handle: Option<windows::JobHandle>,
}

impl SandboxedChild {
    pub fn status(&self) -> &SandboxStatus {
        &self.status
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    pub fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        let status = self.child.try_wait()?;
        #[cfg(unix)]
        if status.is_some() {
            self.reaped = true;
        }
        Ok(status)
    }

    pub fn kill(&mut self) -> std::io::Result<()> {
        #[cfg(windows)]
        if let Some(job) = &self._job_handle
            && job.terminate().is_ok()
        {
            return Ok(());
        }
        #[cfg(unix)]
        if !self.reaped {
            match self.child.try_wait() {
                Ok(Some(_)) => {
                    self.reaped = true;
                }
                Ok(None) => {
                    let pid = self.child.id() as libc::pid_t;
                    if pid > 0 {
                        // SAFETY: child has not been reaped and was placed in its own process group.
                        unsafe {
                            libc::killpg(pid, libc::SIGKILL);
                        }
                    }
                }
                Err(_) => {}
            }
        }
        self.child.kill()
    }

    pub fn wait(&mut self) -> std::io::Result<ExitStatus> {
        let status = self.child.wait()?;
        #[cfg(unix)]
        {
            self.reaped = true;
        }
        Ok(status)
    }
}

const BASE_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "TEMP",
    "TMP",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TZ",
    "XDG_CONFIG_HOME",
    #[cfg(windows)]
    "SYSTEMROOT",
    #[cfg(windows)]
    "WINDIR",
    #[cfg(windows)]
    "COMSPEC",
    #[cfg(windows)]
    "PATHEXT",
    #[cfg(windows)]
    "OS",
    #[cfg(windows)]
    "PROCESSOR_ARCHITECTURE",
    #[cfg(windows)]
    "NUMBER_OF_PROCESSORS",
    #[cfg(windows)]
    "USERPROFILE",
    #[cfg(windows)]
    "HOMEDRIVE",
    #[cfg(windows)]
    "HOMEPATH",
    #[cfg(windows)]
    "APPDATA",
    #[cfg(windows)]
    "LOCALAPPDATA",
    #[cfg(windows)]
    "PROGRAMDATA",
    #[cfg(windows)]
    "PROGRAMFILES",
    #[cfg(windows)]
    "PROGRAMFILES(X86)",
    #[cfg(windows)]
    "COMMONPROGRAMFILES",
];

const UI_SURFACE_ENV_ALLOWLIST: &[&str] = &[
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XDG_RUNTIME_DIR",
    "XDG_SESSION_TYPE",
    "QT_QPA_PLATFORM",
    "GDK_BACKEND",
    "XAUTHORITY",
];

/// Builds a scrubbed environment containing only safe OS/runtime variables
/// plus the explicit `policy.env` entries.
pub fn build_scrubbed_env(policy: &SandboxPolicy) -> Vec<(OsString, OsString)> {
    let mut result = Vec::new();
    for (key, value) in std::env::vars_os() {
        let Some(key_str) = key.to_str() else {
            continue;
        };
        let allowed = BASE_ENV_ALLOWLIST
            .iter()
            .any(|k| k.eq_ignore_ascii_case(key_str))
            || (policy.profile == SandboxProfile::UiSurface
                && UI_SURFACE_ENV_ALLOWLIST
                    .iter()
                    .any(|k| k.eq_ignore_ascii_case(key_str)));
        if allowed {
            result.push((key, value));
        }
    }
    for (key, value) in &policy.env {
        result.push((OsString::from(key), OsString::from(value)));
    }
    result
}

pub(crate) fn configure_base_command(cmd: &mut Command, policy: &SandboxPolicy) {
    cmd.env_clear();
    for (k, v) in build_scrubbed_env(policy) {
        cmd.env(k, v);
    }
    if let Some(dir) = &policy.current_dir
        && !dir.as_os_str().is_empty()
    {
        cmd.current_dir(dir);
    }
    #[cfg(unix)]
    cmd.env(ENV_HOST_LIFETIME_STDIN, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    #[cfg(not(unix))]
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
}

#[cfg(unix)]
pub(crate) const ETXTBSY_RETRY_DELAYS_MS: &[u64] = &[2, 5, 10, 20, 40, 80];

#[cfg(unix)]
pub(crate) fn is_etxtbsy(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::ExecutableFileBusy
        || err.raw_os_error() == Some(libc::ETXTBSY)
}

#[cfg(unix)]
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub(crate) fn spawn_retrying_etxtbsy<F>(mut spawn_once: F) -> std::io::Result<Child>
where
    F: FnMut() -> std::io::Result<Child>,
{
    let mut attempt = 0;
    loop {
        match spawn_once() {
            Ok(child) => return Ok(child),
            Err(err) if is_etxtbsy(&err) && attempt < ETXTBSY_RETRY_DELAYS_MS.len() => {
                std::thread::sleep(std::time::Duration::from_millis(
                    ETXTBSY_RETRY_DELAYS_MS[attempt],
                ));
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Spawns a plugin executable under the platform's OS process sandbox.
pub fn spawn_sandboxed(policy: &SandboxPolicy) -> Result<SandboxedChild> {
    #[cfg(target_os = "linux")]
    {
        linux::spawn(policy)
    }
    #[cfg(target_os = "macos")]
    {
        macos::spawn(policy)
    }
    #[cfg(windows)]
    {
        windows::spawn(policy)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        if policy.fallback == SandboxFallback::FailClosed {
            anyhow::bail!(
                "OS process sandboxing is unsupported on this platform for '{}'",
                policy.plugin_id
            );
        }
        let mut cmd = Command::new(&policy.executable_path);
        cmd.args(&policy.args);
        configure_base_command(&mut cmd, policy);
        #[cfg(unix)]
        unsafe {
            use std::os::unix::process::CommandExt;
            cmd.pre_exec(|| {
                let _ = libc::setpgid(0, 0);
                Ok(())
            });
        }
        #[cfg(unix)]
        let mut child = spawn_retrying_etxtbsy(|| cmd.spawn())?;
        #[cfg(not(unix))]
        let child = cmd.spawn()?;
        #[cfg(unix)]
        let _stdin_keepalive = child.stdin.take();
        Ok(SandboxedChild {
            #[cfg(not(windows))]
            child,
            #[cfg(windows)]
            child: windows::WinChild::Std(child),
            status: SandboxStatus {
                mode: SandboxEnforceMode::Unsupported,
                backend: "env-scrub-only".to_owned(),
                detail: Some("OS process sandbox unsupported on this target".to_owned()),
            },
            #[cfg(unix)]
            reaped: false,
            #[cfg(unix)]
            _stdin_keepalive,
            #[cfg(windows)]
            _job_handle: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_scrubbed_env_strips_secrets_and_scopes_ui_vars() {
        unsafe {
            std::env::set_var("GITHUB_TOKEN", "ghp_test");
            std::env::set_var("OPENAI_API_KEY", "sk_test");
            std::env::set_var("AWS_SECRET_ACCESS_KEY", "aws_test");
            std::env::set_var("DISPLAY", ":99");
        }

        let base_policy = SandboxPolicy {
            plugin_id: "corvid.test".to_owned(),
            profile: SandboxProfile::Strict,
            fallback: SandboxFallback::EnforceOrDegrade,
            executable_path: PathBuf::from("plugin"),
            args: Vec::new(),
            current_dir: None,
            install_dir: PathBuf::from("."),
            runtime_dir: PathBuf::from("."),
            plugin_data_dir: PathBuf::from("."),
            extra_ro_dirs: Vec::new(),
            env: vec![("CORVID_PLUGIN_ID".to_owned(), "corvid.test".to_owned())],
        };

        let strict_env = build_scrubbed_env(&base_policy);
        let strict_keys: Vec<String> = strict_env
            .iter()
            .map(|(k, _)| k.to_string_lossy().into_owned())
            .collect();
        assert!(!strict_keys.iter().any(|k| k == "GITHUB_TOKEN"));
        assert!(!strict_keys.iter().any(|k| k == "OPENAI_API_KEY"));
        assert!(!strict_keys.iter().any(|k| k == "AWS_SECRET_ACCESS_KEY"));
        assert!(!strict_keys.iter().any(|k| k == "DISPLAY"));
        assert!(strict_keys.iter().any(|k| k == "CORVID_PLUGIN_ID"));

        let mut offscreen_policy = base_policy.clone();
        offscreen_policy.profile = SandboxProfile::OffscreenPane;
        let offscreen_env = build_scrubbed_env(&offscreen_policy);
        assert!(
            !offscreen_env.iter().any(|(k, _)| k == "DISPLAY"),
            "OffscreenPane must never inherit display variables"
        );
        assert!(offscreen_env.iter().any(|(k, _)| k == "CORVID_PLUGIN_ID"));

        let mut ui_policy = base_policy;
        ui_policy.profile = SandboxProfile::UiSurface;
        let ui_env = build_scrubbed_env(&ui_policy);
        assert!(ui_env.iter().any(|(k, _)| k == "DISPLAY"));
    }

    #[cfg(unix)]
    #[test]
    fn spawn_retrying_etxtbsy_recovers_and_respects_budget() {
        let mut attempts = 0usize;
        let err = spawn_retrying_etxtbsy(|| {
            attempts += 1;
            Err(std::io::Error::from_raw_os_error(libc::ENOENT))
        })
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::ENOENT));
        assert_eq!(attempts, 1, "non-ETXTBSY error must fail immediately");

        let mut attempts = 0usize;
        let err = spawn_retrying_etxtbsy(|| {
            attempts += 1;
            Err(std::io::Error::from_raw_os_error(libc::ETXTBSY))
        })
        .unwrap_err();
        assert!(is_etxtbsy(&err));
        assert_eq!(attempts, ETXTBSY_RETRY_DELAYS_MS.len() + 1);

        let mut attempts = 0usize;
        let mut child = spawn_retrying_etxtbsy(|| {
            attempts += 1;
            if attempts < 3 {
                Err(std::io::Error::from_raw_os_error(libc::ETXTBSY))
            } else {
                Command::new("true").spawn()
            }
        })
        .expect("transient ETXTBSY should recover");
        assert_eq!(attempts, 3);
        let status = child.wait().expect("wait child");
        assert!(status.success());
    }

    #[cfg(unix)]
    #[test]
    fn dropping_sandboxed_child_delivers_eof_on_host_liveness_stdin() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let install_dir = dir.path().join("install");
        let runtime_dir = dir.path().join("runtime");
        let data_dir = dir.path().join("data");
        for d in [&install_dir, &runtime_dir, &data_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let marker = data_dir.join("eof.txt");
        let script = install_dir.join("wait_eof.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nenv_val=\"${ENV_HOST_LIFETIME_STDIN}\"\ncat >/dev/null\nprintf '%s|eof\\n' \"$env_val\" > \"{}\"\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();

        let policy = SandboxPolicy {
            plugin_id: "corvid.liveness-test".into(),
            profile: SandboxProfile::Strict,
            fallback: SandboxFallback::EnforceOrDegrade,
            executable_path: script,
            args: Vec::new(),
            current_dir: Some(install_dir.clone()),
            install_dir,
            runtime_dir,
            plugin_data_dir: data_dir,
            extra_ro_dirs: Vec::new(),
            env: Vec::new(),
        };

        let child = spawn_sandboxed(&policy).expect("spawn sandboxed child");
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            !marker.exists(),
            "child should block on stdin while SandboxedChild is alive"
        );
        drop(child);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if let Ok(text) = std::fs::read_to_string(&marker)
                && text.trim() == "1|eof"
            {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("child did not observe stdin EOF after dropping SandboxedChild");
    }
}
