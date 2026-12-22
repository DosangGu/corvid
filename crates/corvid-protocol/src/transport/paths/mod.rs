//! State and local endpoint locations shared by Corvid entry points.

#[cfg(any(test, target_os = "linux", target_os = "macos"))]
use std::io;
use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
};

#[cfg(any(test, not(target_os = "macos")))]
use anyhow::Context;
use anyhow::Result;

#[cfg(test)]
mod tests;

pub(crate) const RUNTIME_DIR: &str = "CORVID_RUNTIME_DIR";
pub const HUB_RUNTIME_DIR: &str = "CORVID_HUB_RUNTIME_DIR";
pub const EXTENSION_RUNTIME_DIR: &str = "CORVID_EXTENSION_RUNTIME_DIR";
const VIEW_STATE_DIR: &str = "CORVID_VIEW_STATE_DIR";
#[cfg(any(test, target_os = "linux"))]
const LINUX_BOOT_RUNTIME_PREFIX_LEN: usize = 23;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateRole {
    Daemon,
    Desktop,
    TuiViews,
}

/// A resolved location. Preparing it may create a private boot-scoped parent.
#[derive(Debug)]
pub struct RuntimePath {
    path: PathBuf,
    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    boot_parent: Option<PathBuf>,
}

impl RuntimePath {
    pub fn direct(path: PathBuf) -> Self {
        Self {
            path,
            #[cfg(any(test, target_os = "linux", target_os = "macos"))]
            boot_parent: None,
        }
    }

    /// Prepare the private boot parent, when applicable. The endpoint directory
    /// itself is opened or created separately by the caller's transport.
    pub fn prepare(self) -> Result<PathBuf> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(parent) = self.boot_parent {
            crate::unix::RuntimeDir::create_all(&parent)?;
        }
        Ok(self.path)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    #[cfg(any(test, target_os = "linux", target_os = "macos", windows))]
    pub fn join(mut self, name: impl AsRef<OsStr>) -> Self {
        self.path.push(name.as_ref());
        self
    }
}

/// A resolved daemon runtime location and whether it came from an explicit override.
#[derive(Debug)]
pub enum DaemonRuntime {
    Override(RuntimePath),
    Default(RuntimePath),
}

impl DaemonRuntime {
    pub fn path(&self) -> &Path {
        match self {
            Self::Override(runtime) | Self::Default(runtime) => runtime.path(),
        }
    }

    pub fn prepare(self) -> Result<PathBuf> {
        self.into_runtime_path().prepare()
    }

    pub fn into_runtime_path(self) -> RuntimePath {
        match self {
            Self::Override(runtime) | Self::Default(runtime) => runtime,
        }
    }
}

trait PathInputs {
    fn var(&self, name: &str) -> Option<OsString>;

    fn nonempty(&self, name: &str) -> Option<PathBuf> {
        self.var(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    }

    #[cfg(any(test, target_os = "linux", target_os = "macos"))]
    fn boot_session(&self) -> io::Result<String>;

    #[cfg(any(test, target_os = "linux"))]
    fn is_wsl_kernel(&self) -> bool;

    #[cfg(any(test, target_os = "linux"))]
    fn is_safe_runtime_candidate(&self, path: &Path) -> bool;
}

struct System;

impl PathInputs for System {
    fn var(&self, name: &str) -> Option<OsString> {
        std::env::var_os(name)
    }

    #[cfg(target_os = "linux")]
    fn boot_session(&self) -> io::Result<String> {
        crate::linux::boot_session()
    }

    #[cfg(target_os = "macos")]
    fn boot_session(&self) -> io::Result<String> {
        crate::macos::boot_session()
    }

    #[cfg(all(test, not(any(target_os = "linux", target_os = "macos"))))]
    fn boot_session(&self) -> io::Result<String> {
        unreachable!("only Linux and macOS query the boot session")
    }

    #[cfg(target_os = "linux")]
    fn is_wsl_kernel(&self) -> bool {
        crate::linux::is_wsl_kernel()
    }

    #[cfg(all(test, not(target_os = "linux")))]
    fn is_wsl_kernel(&self) -> bool {
        unreachable!("only Linux queries WSL kernel identity")
    }

    #[cfg(target_os = "linux")]
    fn is_safe_runtime_candidate(&self, path: &Path) -> bool {
        crate::unix::is_safe_runtime_candidate(path)
    }

    #[cfg(all(test, not(target_os = "linux")))]
    fn is_safe_runtime_candidate(&self, _path: &Path) -> bool {
        unreachable!("only Linux validates runtime candidates")
    }
}

trait PlatformPaths {
    const DAEMON_SUBDIR: Option<&'static str> = Some("daemon");

    fn state_root(inputs: &impl PathInputs, role: StateRole) -> Result<PathBuf>;
    fn default_runtime(inputs: &impl PathInputs) -> Result<RuntimePath>;

    fn state(
        inputs: &impl PathInputs,
        role: StateRole,
        explicit: Option<PathBuf>,
    ) -> Result<PathBuf> {
        if let Some(path) = explicit {
            return Ok(path);
        }
        if role == StateRole::TuiViews
            && let Some(path) = inputs.var(VIEW_STATE_DIR)
        {
            return Ok(PathBuf::from(path).join("tui"));
        }

        let root = Self::state_root(inputs, role)?;
        Ok(match role {
            StateRole::Daemon => match Self::DAEMON_SUBDIR {
                Some(name) => root.join(name),
                None => root,
            },
            // Preserve the legacy "companion" on-disk directory shared by desktop state and plugins.
            StateRole::Desktop => root.join("companion"),
            StateRole::TuiViews => root.join("clients").join("tui"),
        })
    }

    fn runtime(inputs: &impl PathInputs, explicit: Option<PathBuf>) -> Result<DaemonRuntime> {
        if let Some(path) = explicit.or_else(|| inputs.var(RUNTIME_DIR).map(PathBuf::from)) {
            return Ok(DaemonRuntime::Override(RuntimePath::direct(path)));
        }
        Ok(DaemonRuntime::Default(Self::default_runtime(inputs)?))
    }
}

#[cfg(any(test, target_os = "linux"))]
struct Linux;
#[cfg(any(test, target_os = "macos"))]
struct MacOs;
#[cfg(any(test, windows))]
struct Windows;

#[cfg(target_os = "linux")]
type Native = Linux;
#[cfg(target_os = "macos")]
type Native = MacOs;
#[cfg(windows)]
type Native = Windows;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuntimeDirectoryUnavailable;

impl std::fmt::Display for RuntimeDirectoryUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("XDG_RUNTIME_DIR is not set")
    }
}

impl std::error::Error for RuntimeDirectoryUnavailable {}

#[cfg(any(test, target_os = "linux"))]
impl PlatformPaths for Linux {
    const DAEMON_SUBDIR: Option<&'static str> = None;

    fn state_root(inputs: &impl PathInputs, role: StateRole) -> Result<PathBuf> {
        if let Some(base) = inputs.nonempty("XDG_STATE_HOME") {
            return Ok(base.join("corvid"));
        }

        let home = inputs.nonempty("HOME");
        let hint = match role {
            StateRole::Desktop => "set HOME, XDG_STATE_HOME, or choose a Desktop state directory",
            _ => "set XDG_STATE_HOME or --state-dir",
        };
        Ok(home.context(hint)?.join(".local/state/corvid"))
    }

    fn default_runtime(inputs: &impl PathInputs) -> Result<RuntimePath> {
        let is_wsl = inputs.is_wsl_kernel()
            || inputs.nonempty("WSL_DISTRO_NAME").is_some()
            || inputs.nonempty("WSL_INTEROP").is_some();

        if let Some(base) = inputs.nonempty("XDG_RUNTIME_DIR") {
            let candidate = base.join("corvid");
            if !is_wsl || inputs.is_safe_runtime_candidate(&candidate) {
                return Ok(RuntimePath::direct(candidate));
            }
            return linux_boot_runtime(inputs);
        }

        if is_wsl && inputs.nonempty("HOME").is_some() {
            return linux_boot_runtime(inputs);
        }

        Err(RuntimeDirectoryUnavailable.into())
    }
}

#[cfg(any(test, target_os = "linux"))]
fn linux_boot_runtime(inputs: &impl PathInputs) -> Result<RuntimePath> {
    let parent = home_dir(inputs)?.join(".corvid");
    let boot = inputs.boot_session()?;
    anyhow::ensure!(
        boot.len() == 36 && is_boot_id(&boot),
        "invalid boot session"
    );
    Ok(RuntimePath {
        path: parent.join(format!("r-{}", &boot[..LINUX_BOOT_RUNTIME_PREFIX_LEN])),
        boot_parent: Some(parent),
    })
}

#[cfg(any(test, target_os = "macos"))]
impl PlatformPaths for MacOs {
    fn state_root(inputs: &impl PathInputs, _: StateRole) -> Result<PathBuf> {
        Ok(home_dir(inputs)?.join("Library/Application Support/Corvid"))
    }

    fn default_runtime(inputs: &impl PathInputs) -> Result<RuntimePath> {
        let parent = home_dir(inputs)?.join(".corvid");
        let boot = inputs.boot_session()?;
        anyhow::ensure!(
            boot.len() == 36 && is_boot_id(&boot),
            "invalid boot session"
        );
        Ok(RuntimePath {
            path: parent.join(format!("r-{}", &boot[..16])),
            boot_parent: Some(parent),
        })
    }
}

#[cfg(any(test, target_os = "linux", target_os = "macos"))]
fn home_dir(inputs: &impl PathInputs) -> io::Result<PathBuf> {
    inputs
        .nonempty("HOME")
        .ok_or_else(|| io::Error::other("HOME is unavailable"))
}

#[cfg(any(test, target_os = "linux", target_os = "macos"))]
fn is_boot_id(id: &str) -> bool {
    id.bytes()
        .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
}

#[cfg(any(test, windows))]
impl PlatformPaths for Windows {
    fn state_root(inputs: &impl PathInputs, role: StateRole) -> Result<PathBuf> {
        let hint = match role {
            StateRole::Desktop => "set LOCALAPPDATA or choose a Desktop state directory",
            _ => "LOCALAPPDATA is unavailable",
        };
        Ok(inputs
            .nonempty("LOCALAPPDATA")
            .context(hint)?
            .join("Corvid"))
    }

    fn default_runtime(inputs: &impl PathInputs) -> Result<RuntimePath> {
        Ok(RuntimePath::direct(
            Self::state_root(inputs, StateRole::Daemon)?.join("runtime"),
        ))
    }
}

pub fn state_directory(role: StateRole, explicit: Option<PathBuf>) -> Result<PathBuf> {
    Native::state(&System, role, explicit)
}

/// Explicit selection precedes the environment, then the platform default.
pub fn daemon_runtime(explicit: Option<PathBuf>) -> Result<DaemonRuntime> {
    Native::runtime(&System, explicit)
}

pub fn hub_runtime(explicit: Option<PathBuf>) -> Result<RuntimePath> {
    scoped_runtime(&System, explicit, HUB_RUNTIME_DIR, "hub")
}

pub fn extension_runtime(explicit: Option<PathBuf>) -> Result<RuntimePath> {
    scoped_runtime(&System, explicit, EXTENSION_RUNTIME_DIR, "ext")
}

pub fn desktop_hub_runtime(explicit: Option<PathBuf>) -> Result<RuntimePath> {
    scoped_runtime(&System, explicit, HUB_RUNTIME_DIR, "desktop-hub")
}

pub fn desktop_extension_runtime(explicit: Option<PathBuf>) -> Result<RuntimePath> {
    scoped_runtime(&System, explicit, EXTENSION_RUNTIME_DIR, "desktop-ext")
}

fn scoped_runtime(
    inputs: &impl PathInputs,
    explicit: Option<PathBuf>,
    env_var: &str,
    subdir: &str,
) -> Result<RuntimePath> {
    if let Some(path) = explicit.or_else(|| inputs.nonempty(env_var)) {
        return Ok(RuntimePath::direct(path));
    }
    Ok(Native::default_runtime(inputs)?.join(subdir))
}
