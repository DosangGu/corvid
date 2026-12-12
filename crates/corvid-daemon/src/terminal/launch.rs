use std::ffi::OsString;
use std::path::PathBuf;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::sync::Arc;

use anyhow::Result;
use corvid_core::Viewport;
use corvid_core::agent::Provider;
use corvid_core::layout::Location;
use portable_pty::CommandBuilder;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::backend::Backend;
use super::host::HostConfig;
use super::ui::composition::Composition;
use super::ui::keys::Keymap;
use super::ui::status::TuiViewport;
use super::ui::tabs::TabPicker;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::agents::provider;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use crate::process::{Probe, ProbeBudget};
use crate::sync::metadata::MetadataUpdates;
use crate::workspaces::WeakRegistry;

#[derive(Clone, Debug, Default)]
pub(crate) struct Launch {
    pub(crate) argv: Vec<OsString>,
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) provider: Option<Provider>,
    pub(crate) provider_program: Option<String>,
    pub(crate) provider_label: Option<String>,
    pub(crate) if_empty: bool,
    #[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
    pub(crate) use_shell_env: bool,
}

pub(crate) struct LaunchScope {
    pub(crate) location: Location,
    pub(crate) metadata: MetadataUpdates,
    pub(crate) registry: WeakRegistry,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) boot_id: Option<Uuid>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) probes: Arc<ProbeBudget>,
    pub(crate) host: Option<HostConfig>,
    pub(crate) plugins: crate::plugins::PluginBridge,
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

    pub(super) fn tab_picker(&self, location: Location) -> Option<TabPicker> {
        let metadata = self.metadata.clone();
        self.registry
            .request(move |registry| {
                let layout = metadata.display().layout;
                let workspace = layout
                    .workspaces
                    .iter()
                    .find(|workspace| workspace.id == location.workspace)?;
                TabPicker::new(workspace, location.tab, |tab| {
                    registry.live_tab(&layout, workspace.id, tab).is_some()
                })
            })
            .flatten()
    }

    pub(super) fn leader_commands(&self) -> Vec<crate::plugins::LeaderCommand> {
        self.plugins.leader_commands()
    }

    pub(super) fn invoke_launcher(
        &self,
        plugin_id: &str,
        action_id: &str,
    ) -> std::result::Result<corvid_extension_host::PluginLauncherState, String> {
        self.plugins
            .invoke_launcher(plugin_id, action_id, std::time::Duration::from_millis(3500))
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

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) struct TerminalProcess {
    probe: Option<Probe>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl TerminalProcess {
    pub(super) fn spawn(
        launch: Launch,
        viewport: Viewport,
        scope: &LaunchScope,
        id: Uuid,
    ) -> Result<(Backend, Self, bool)> {
        let shell = launch.provider.is_none()
            && launch.provider_program.is_none()
            && launch.argv.is_empty();
        let launcher = if let Some(program) = launch.provider_program.as_deref() {
            let label = launch.provider_label.as_deref().unwrap_or(program);
            Some(provider::installed_program_by_name(program).ok_or_else(|| {
                anyhow::anyhow!("{label} ({program}) is not installed or not on the daemon PATH")
            })?)
        } else if let Some(provider) = launch.provider {
            Some(provider::installed_program(provider).ok_or_else(|| {
                anyhow::anyhow!(
                    "{} ({}) is not installed or not on the daemon PATH",
                    provider.label(),
                    provider::program(provider),
                )
            })?)
        } else if let Some(first) = launch.argv.first() {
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
                Some(provider::installed_program_by_name(name).ok_or_else(|| {
                    anyhow::anyhow!("{name} is not installed or not on the daemon PATH")
                })?)
            } else {
                None
            }
        } else {
            None
        };
        let command = launch.into_command(launcher);
        let session = Backend::start(scope.host.as_ref(), id, command, viewport)?;
        let process = Self::started(&session, scope, id);
        Ok((session, process, shell))
    }

    pub(super) fn started(session: &Backend, scope: &LaunchScope, terminal: Uuid) -> Self {
        let expected_parent_pid = session.expected_parent_pid();
        let probe = session.pid().zip(scope.boot_id).map(|(pid, boot)| {
            Probe::new(
                Arc::clone(&scope.probes),
                pid,
                expected_parent_pid,
                boot,
                terminal,
            )
        });
        Self { probe }
    }

    pub(super) fn sample(&mut self, output: bool) -> Option<PathBuf> {
        self.probe.as_mut()?.sample(output)
    }

    pub(super) fn clear_probe(&mut self) {
        self.probe = None;
    }
}

impl Launch {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn into_command(self, program: Option<PathBuf>) -> CommandBuilder {
        let has_provider = self.provider.is_some() || self.provider_program.is_some();
        let use_shell_env = has_provider || self.use_shell_env;
        let mut argv = self.argv.into_iter();
        let program = if has_provider {
            program
                .map(PathBuf::into_os_string)
                .or_else(|| self.provider_program.map(OsString::from))
                .or_else(|| {
                    self.provider
                        .map(|provider| OsString::from(provider::program(provider)))
                })
                .or_else(|| argv.next())
        } else {
            let raw_first = argv.next();
            program.map(PathBuf::into_os_string).or(raw_first)
        };
        let mut command = if let Some(program) = program {
            let mut command = CommandBuilder::new(program);
            if use_shell_env {
                for (key, value) in provider::agent_environment() {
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
        let program = match (
            self.provider_program.as_deref(),
            self.provider,
            argv.as_slice().is_empty(),
        ) {
            (Some(name), _, _) => resolve_windows_program(name)?.into_os_string(),
            (None, Some(provider), _) => {
                let name = crate::agents::provider::program(provider);
                resolve_windows_program(name)?.into_os_string()
            }
            (None, None, false) => {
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
            }
            (None, None, true) => {
                let root = std::env::var_os("SystemRoot")
                    .ok_or_else(|| anyhow::anyhow!("SystemRoot is unavailable"))?;
                PathBuf::from(root)
                    .join("System32/WindowsPowerShell/v1.0/powershell.exe")
                    .into_os_string()
            }
        };
        let is_exe = std::path::Path::new(&program)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
        let mut command = CommandBuilder::new(program);
        if self.provider.is_some() && is_exe {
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

pub(super) fn spawn_error_message(provider: Option<Provider>, error: &anyhow::Error) -> String {
    let raw = error.to_string();
    let detail: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(160)
        .collect();
    let detail = detail.trim();
    match (provider, detail.is_empty()) {
        (Some(provider), false) => format!("could not start {}: {detail}", provider.label()),
        (Some(provider), true) => format!("could not start {}", provider.label()),
        (None, false) => format!("unable to start the requested terminal: {detail}"),
        (None, true) => "unable to start the requested terminal".into(),
    }
}
