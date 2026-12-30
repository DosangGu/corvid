use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use corvid_core::Viewport;
use corvid_core::layout::Location;
use portable_pty::CommandBuilder;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use super::backend::Backend;
use super::host::HostConfig;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::shell_env;
use super::ui::composition::Composition;
use super::ui::keys::Keymap;
use super::ui::status::TuiViewport;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use crate::process::{Probe, ProbeBudget};
use crate::sync::metadata::MetadataUpdates;
use crate::workspaces::WeakRegistry;

#[derive(Clone, Debug, Default)]
pub(crate) struct Launch {
    pub(crate) argv: Vec<OsString>,
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) display_label: Option<String>,
    pub(crate) if_empty: bool,
    pub(crate) use_shell_env: bool,
}

pub(crate) struct LaunchScope {
    pub(crate) location: Location,
    pub(crate) metadata: MetadataUpdates,
    pub(crate) registry: WeakRegistry,
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub(crate) probes: Arc<ProbeBudget>,
    pub(crate) host: Option<HostConfig>,
    pub(crate) plugins: crate::plugins::PluginBridge,
    pub(crate) snapshots: Option<Arc<crate::sync::cold_snapshots::ColdSnapshotManager>>,
    pub(crate) host_id: Option<String>,
    pub(crate) runtime_dir: Option<PathBuf>,
}

pub(crate) fn apply_pty_context_env(command: &mut CommandBuilder, scope: &LaunchScope) {
    command.env("CORVID_WORKSPACE_ID", scope.location.workspace.to_string());
    command.env("CORVID_PANE_ID", scope.location.pane.to_string());
    if let Some(host_id) = scope.host_id.as_deref().filter(|id| !id.is_empty()) {
        command.env("CORVID_HOST_ID", host_id);
    }
    if let Some(runtime_dir) = scope.runtime_dir.as_deref() {
        command.env("CORVID_RUNTIME_DIR", runtime_dir.as_os_str());
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct RetainedTerminal {
    pub(crate) id: Uuid,
    pub(super) shell: bool,
    #[serde(default)]
    pub(crate) host_id: Option<Uuid>,
}

impl LaunchScope {
    pub(super) fn content(
        &self,
        viewport: TuiViewport,
        location: Location,
        keymap: Keymap,
    ) -> Viewport {
        if keymap.workspace_ui {
            Composition::new(
                viewport.outer,
                &self.metadata.layout(),
                location,
                None,
                None,
            )
            .active_size(location)
        } else {
            viewport.content()
        }
    }

    pub(super) fn plugin_commands(&self) -> Vec<crate::plugins::PluginCommand> {
        self.plugins.commands()
    }
}

pub(super) fn local_hostname() -> Option<&'static str> {
    static HOSTNAME: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    HOSTNAME
        .get_or_init(|| {
            #[cfg(unix)]
            {
                nix::unistd::gethostname()
                    .ok()
                    .and_then(|name| name.into_string().ok())
                    .filter(|name| !name.is_empty())
            }
            #[cfg(windows)]
            {
                std::env::var("COMPUTERNAME")
                    .ok()
                    .filter(|name| !name.is_empty())
            }
        })
        .as_deref()
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(super) struct TerminalProcess {
    probe: Option<Probe>,
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
impl TerminalProcess {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn spawn(
        launch: Launch,
        viewport: Viewport,
        scope: &LaunchScope,
        id: Uuid,
        cold_seed: Option<crate::sync::cold_snapshots::ColdSnapshotSeed>,
    ) -> Result<(Backend, Self, bool)> {
        let shell = launch.argv.is_empty();
        let launcher = if let Some(first) = launch.argv.first() {
            let path = std::path::Path::new(first);
            if path.is_absolute() {
                if !path.is_file() {
                    anyhow::bail!(
                        "program ({}) is not installed on the daemon host",
                        path.display()
                    );
                }
                None
            } else if let Some(name) = first.to_str() {
                Some(shell_env::installed_program_by_name(name).ok_or_else(|| {
                    if let Some(label) = launch.display_label.as_deref() {
                        anyhow::anyhow!(
                            "{label} ({name}) is not installed or not on the daemon PATH"
                        )
                    } else {
                        anyhow::anyhow!("{name} is not installed or not on the daemon PATH")
                    }
                })?)
            } else {
                None
            }
        } else {
            None
        };
        let mut command = launch.into_command(launcher);
        apply_pty_context_env(&mut command, scope);
        let session = Backend::start(scope.host.as_ref(), id, command, viewport, cold_seed)?;
        let process = Self::started(&session, scope, id);
        Ok((session, process, shell))
    }

    pub(super) fn started(session: &Backend, scope: &LaunchScope, terminal: Uuid) -> Self {
        let expected_parent_pid = session.expected_parent_pid();
        let probe = session.pid().map(|pid| {
            Probe::new(
                Arc::clone(&scope.probes),
                pid,
                expected_parent_pid,
                terminal,
            )
        });
        Self { probe }
    }

    pub(super) fn next_probe_deadline(&self) -> Option<std::time::Instant> {
        Some(self.probe.as_ref()?.next_deadline())
    }

    pub(super) fn sample(&mut self, output: bool) -> crate::process::ProcessSample {
        self.probe
            .as_mut()
            .map_or_else(Default::default, |probe| probe.sample(output))
    }

    pub(super) fn clear_probe(&mut self) {
        self.probe = None;
    }
}

impl Launch {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn into_command(self, program: Option<PathBuf>) -> CommandBuilder {
        let use_shell_env = self.use_shell_env;
        let mut argv = self.argv.into_iter();
        let program = {
            let raw_first = argv.next();
            program.map(PathBuf::into_os_string).or(raw_first)
        };
        let mut command = if let Some(program) = program {
            let mut command = CommandBuilder::new(program);
            if use_shell_env {
                for (key, value) in shell_env::launch_environment() {
                    command.env(key, value);
                }
                corvid_vt::shell::configure_shell(&mut command);
            }
            command.args(argv);
            command
        } else {
            let mut command = CommandBuilder::new_default_prog();
            corvid_vt::shell::configure_shell(&mut command);
            command
        };
        if let Some(cwd) = self.cwd {
            command.cwd(cwd);
        }
        // Use the standard xterm-256color profile so nested SSH hops and remote
        // hosts without custom terminfo entries handle editing keys reliably.
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");
        command.env("TERM_PROGRAM", "ghostty");
        command.env("TERM_PROGRAM_VERSION", corvid_vt::GHOSTTY_COMPAT_VERSION);
        command
    }

    #[cfg(windows)]
    pub(super) fn into_command(self) -> Result<CommandBuilder> {
        let mut argv = self.argv.into_iter();
        let program = if argv.as_slice().is_empty() {
            corvid_vt::shell::default_windows_shell().into_os_string()
        } else {
            let first = argv.next().expect("first argument");
            let path = std::path::Path::new(&first);
            if path.is_absolute() {
                if !path.is_file() {
                    anyhow::bail!(
                        "program ({}) is not installed on the daemon host",
                        path.display()
                    );
                }
                first
            } else if let Some(name) = first.to_str() {
                resolve_windows_program(name)?.into_os_string()
            } else {
                first
            }
        };
        let is_exe = std::path::Path::new(&program)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
        let mut command = CommandBuilder::new(program);
        if self.use_shell_env && is_exe {
            // The child handle must identify the native executable. Do not
            // fall back to a shell script through PATHEXT.
            command.env("PATHEXT", ".EXE");
        }
        command.args(argv);
        if let Some(cwd) = self.cwd {
            command.cwd(cwd);
        }
        command.env("TERM", "xterm-256color");
        command.env("COLORTERM", "truecolor");
        command.env("TERM_PROGRAM", "ghostty");
        command.env("TERM_PROGRAM_VERSION", corvid_vt::GHOSTTY_COMPAT_VERSION);
        Ok(command)
    }
}

#[cfg(windows)]
fn resolve_windows_program(name: &str) -> Result<PathBuf> {
    let raw_exts = std::env::var_os("PATHEXT")
        .filter(|val| !val.is_empty())
        .unwrap_or_else(|| OsString::from(".COM;.EXE;.BAT;.CMD"));
    let mut exts: Vec<String> = vec![".exe".to_owned()];
    for ext in raw_exts
        .to_string_lossy()
        .split(';')
        .map(str::trim)
        .filter(|ext| ext.starts_with('.') && ext.len() > 1)
    {
        let lower = ext.to_ascii_lowercase();
        if matches!(lower.as_str(), ".exe" | ".cmd" | ".bat" | ".com") && !exts.contains(&lower) {
            exts.push(lower);
        }
    }
    let has_known_ext = std::path::Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            let dotted = format!(".{}", ext.to_ascii_lowercase());
            exts.contains(&dotted)
        });
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    for directory in std::env::split_paths(&path_var).filter(|dir| dir.is_absolute()) {
        if has_known_ext {
            let candidate = directory.join(name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        } else {
            for ext in &exts {
                let candidate = directory.join(format!("{name}{ext}"));
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }
    }
    anyhow::bail!("{name} is not on the daemon PATH")
}

pub(super) fn spawn_error_message(display_label: Option<&str>, error: &anyhow::Error) -> String {
    let raw = error.to_string();
    let detail: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(160)
        .collect();
    let detail = detail.trim();
    match (display_label, detail.is_empty()) {
        (Some(label), false) => format!("could not start {label}: {detail}"),
        (Some(label), true) => format!("could not start {label}"),
        (None, false) => format!("unable to start the requested terminal: {detail}"),
        (None, true) => "unable to start the requested terminal".into(),
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    struct EnvRestore {
        path: Option<OsString>,
        pathext: Option<OsString>,
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            unsafe {
                match &self.path {
                    Some(v) => std::env::set_var("PATH", v),
                    None => std::env::remove_var("PATH"),
                }
                match &self.pathext {
                    Some(v) => std::env::set_var("PATHEXT", v),
                    None => std::env::remove_var("PATHEXT"),
                }
            }
        }
    }

    #[test]
    fn windows_resolve_program_and_launch_into_command_semantics() {
        let _restore = EnvRestore {
            path: std::env::var_os("PATH"),
            pathext: std::env::var_os("PATHEXT"),
        };

        let root = tempfile::tempdir().unwrap();
        let bin_dir = root.path().join("bin");
        let rel_dir = std::path::PathBuf::from("rel_corvid_launch_test");
        std::fs::create_dir_all(&bin_dir).unwrap();

        let exe_path = bin_dir.join("agent_tool.exe");
        std::fs::write(&exe_path, []).unwrap();
        std::fs::write(bin_dir.join("agent_tool.cmd"), []).unwrap();
        std::fs::write(bin_dir.join("agent_tool.bat"), []).unwrap();
        std::fs::write(bin_dir.join("agent_tool.com"), []).unwrap();
        let cmd_only = bin_dir.join("script_only.cmd");
        std::fs::write(&cmd_only, []).unwrap();

        let existing_path = _restore.path.clone().unwrap_or_default();
        let joined_path = std::env::join_paths(
            [rel_dir.as_path(), bin_dir.as_path()]
                .into_iter()
                .map(PathBuf::from)
                .chain(std::env::split_paths(&existing_path)),
        )
        .unwrap();
        unsafe {
            std::env::set_var("PATH", &joined_path);
            std::env::set_var("PATHEXT", ".COM;.BAT;.CMD;.EXE");
        }

        // .exe takes precedence over .com/.bat/.cmd regardless of PATHEXT order.
        let resolved = resolve_windows_program("agent_tool").expect("resolve agent_tool");
        assert_eq!(resolved, exe_path);

        // Relative PATH entries are ignored.
        assert!(resolve_windows_program("unique_relative_tool_909").is_err());

        // Missing absolute path is rejected.
        let missing_abs = root.path().join("missing_tool.exe");
        let err = Launch {
            argv: vec![missing_abs.into_os_string()],
            ..Default::default()
        }
        .into_command()
        .unwrap_err();
        assert!(
            err.to_string().contains("not installed on the daemon host"),
            "unexpected error: {err}"
        );

        // use_shell_env sets PATHEXT=.EXE for .exe targets, but not for .cmd targets or when false.
        let cmd_exe_shell = Launch {
            argv: vec![OsString::from("agent_tool")],
            use_shell_env: true,
            ..Default::default()
        }
        .into_command()
        .unwrap();
        assert_eq!(cmd_exe_shell.get_env("PATHEXT"), Some(OsStr::new(".EXE")));

        let cmd_exe_plain = Launch {
            argv: vec![OsString::from("agent_tool")],
            use_shell_env: false,
            ..Default::default()
        }
        .into_command()
        .unwrap();
        assert_ne!(cmd_exe_plain.get_env("PATHEXT"), Some(OsStr::new(".EXE")));

        let cmd_script_shell = Launch {
            argv: vec![OsString::from("script_only")],
            use_shell_env: true,
            ..Default::default()
        }
        .into_command()
        .unwrap();
        assert_ne!(
            cmd_script_shell.get_env("PATHEXT"),
            Some(OsStr::new(".EXE"))
        );

        // Empty argv defaults to the shared Windows PowerShell fallback and sets terminal env.
        let default_cmd = Launch::default().into_command().unwrap();
        let expected_ps = corvid_vt::shell::default_windows_shell();
        assert_eq!(default_cmd.get_argv()[0], expected_ps.as_os_str());
        let default_shell_env_cmd = Launch {
            use_shell_env: true,
            ..Default::default()
        }
        .into_command()
        .unwrap();
        assert_eq!(
            default_shell_env_cmd.get_env("PATHEXT"),
            Some(OsStr::new(".EXE"))
        );
        assert_eq!(
            default_cmd.get_env("TERM"),
            Some(OsStr::new("xterm-256color"))
        );
        assert_eq!(
            default_cmd.get_env("COLORTERM"),
            Some(OsStr::new("truecolor"))
        );
        assert_eq!(
            default_cmd.get_env("TERM_PROGRAM"),
            Some(OsStr::new("ghostty"))
        );
        assert_eq!(
            default_cmd.get_env("TERM_PROGRAM_VERSION"),
            Some(OsStr::new(corvid_vt::GHOSTTY_COMPAT_VERSION))
        );
    }
}
