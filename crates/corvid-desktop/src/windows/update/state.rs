use std::rc::Rc;

use std::time::SystemTime;

use corvid_update::{Installation, Installed, Release};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Phase {
    #[default]
    Idle,
    Checking,
    Current,
    Available,
    Installing,
    Ready,
}

pub(super) struct Failure {
    pub summary: &'static str,
    pub detail: String,
}

pub(crate) struct State {
    pub(super) installation: Result<Option<Installation>, String>,
    pub(super) phase: Phase,
    pub(super) release: Option<Release>,
    pub(super) prepared: Option<std::sync::Arc<corvid_update::Prepared>>,
    pub(super) installed: Option<Rc<Installed>>,
    pub(super) last_checked: Option<SystemTime>,
    pub(super) error: Option<Failure>,
    pub(super) details_open: bool,
    pub(super) cleanup_pending: bool,
}

impl Default for State {
    fn default() -> Self {
        let installation = Installation::detect()
            .and_then(|installation| {
                anyhow::ensure!(
                    installation.as_ref().is_none_or(|install| {
                        install.package.product == corvid_update::Product::Desktop
                    }),
                    "Desktop package metadata identifies another product"
                );
                Ok(installation)
            })
            .map_err(|error| crate::error_format::format_desktop_error(&error));
        let cleanup_pending = installation
            .as_ref()
            .ok()
            .and_then(|i| i.as_ref())
            .and_then(Installation::pending_retirement)
            .is_some_and(|p| p.is_file());
        Self {
            installation,
            cleanup_pending,
            phase: Phase::Idle,
            release: None,
            prepared: None,
            installed: None,
            last_checked: None,
            error: None,
            details_open: false,
        }
    }
}

impl State {
    pub(super) fn busy(&self) -> bool {
        matches!(self.phase, Phase::Checking | Phase::Installing)
    }

    pub(super) fn start_check(&mut self) -> bool {
        if self.busy() || self.phase == Phase::Ready {
            return false;
        }
        self.phase = Phase::Checking;
        self.release = None;
        self.error = None;
        self.details_open = false;
        true
    }

    pub(super) fn checked(&mut self, result: anyhow::Result<Release>) {
        self.last_checked = Some(SystemTime::now());
        let result = result.and_then(|release| {
            let newer = release.is_newer_than(env!("CARGO_PKG_VERSION"))?;
            Ok((release, newer))
        });
        match result {
            Ok((release, newer)) => {
                self.phase = if newer {
                    Phase::Available
                } else {
                    Phase::Current
                };
                self.release = Some(release);
            }
            Err(error) => {
                self.phase = Phase::Idle;
                self.error = Some(Failure {
                    summary: "Could not check for updates. Check your connection and try again.",
                    detail: crate::error_format::format_desktop_error(&error),
                });
            }
        }
    }

    pub(super) fn start_install(&mut self) -> Option<(Installation, Release)> {
        if self.phase != Phase::Available {
            return None;
        }
        let installation = self.installation.as_ref().ok()?.as_ref()?;
        let release = self.release.clone()?;
        let installation = installation.clone();
        self.phase = Phase::Installing;
        self.error = None;
        self.details_open = false;
        Some((installation, release))
    }

    pub(super) fn prepared(&mut self, result: anyhow::Result<corvid_update::Prepared>) {
        match result {
            Ok(prepared) => {
                self.prepared = Some(std::sync::Arc::new(prepared));
                self.phase = Phase::Ready;
            }
            Err(error) => self.installed(Err(error)),
        }
    }

    pub(super) fn installed(&mut self, result: anyhow::Result<Installed>) {
        match result {
            Ok(installed) => {
                self.prepared = None;
                self.installed = Some(Rc::new(installed));
                self.phase = Phase::Ready;
            }
            Err(error) => {
                self.phase = if self.prepared.is_some() {
                    Phase::Ready
                } else {
                    Phase::Available
                };
                self.error = Some(Failure {
                    summary: "Could not apply the update. Try again when you are ready.",
                    detail: crate::error_format::format_desktop_error(&error),
                });
            }
        }
    }

    pub(super) fn installation_label(&self) -> &'static str {
        match &self.installation {
            Ok(Some(install)) if install.is_windows_setup() => "Setup installation",
            Ok(Some(install)) if install.root.is_some() => "Managed installation",
            Ok(Some(_)) => "Portable installation",
            Ok(None) => "Source or externally managed build",
            Err(_) => "Installation could not be identified",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_update::{Installation, Installed, Release};

    #[test]
    fn failed_checks_can_be_retried_without_recreating_the_view() {
        let mut state = State::default();
        assert!(state.start_check());
        assert!(!state.start_check());
        state.checked(Err(anyhow::anyhow!("offline")));
        assert!(!state.busy());
        assert!(state.error.is_some());
        assert!(state.start_check());
        assert!(state.error.is_none());
    }

    #[test]
    fn prepared_updates_are_retained_until_restart() {
        let mut state = State {
            phase: Phase::Installing,
            ..State::default()
        };
        assert!(!state.start_check());
        state.installed(Ok(Installed {
            executable: "prepared/corvid".into(),
            message: String::new(),
        }));
        assert_eq!(state.phase, Phase::Ready);
        assert!(!state.start_check());
        assert!(state.installed.is_some());
    }

    #[test]
    fn retries_the_selected_release_and_rejects_parallel_installs() {
        let directory = tempfile::tempdir().unwrap();
        let package = corvid_update::Package {
            schema_version: 1,
            version: "0.1.0".into(),
            source_revision: "a".repeat(40),
            product: corvid_update::Product::Desktop,
            target: corvid_update::target(corvid_update::Product::Desktop)
                .unwrap()
                .into(),
        };
        std::fs::write(
            directory.path().join("package.json"),
            serde_json::to_vec(&package).unwrap(),
        )
        .unwrap();
        let installation = Installation::at(&directory.path().join("corvid")).unwrap();
        let release = Release {
            version: corvid_update::version("0.2.0").unwrap(),
            notes: String::new(),
            manifest: corvid_update::Manifest {
                schema_version: 1,
                version: "0.2.0".into(),
                source_revision: "b".repeat(40),
                assets: Vec::new(),
            },
        };
        let mut state = State {
            installation: Ok(Some(installation)),
            phase: Phase::Available,
            release: Some(release),
            ..State::default()
        };
        assert!(state.start_install().is_some());
        assert!(state.start_install().is_none());
        assert!(!state.start_check());
        state.installed(Err(anyhow::anyhow!("invalid checksum")));
        let (_, retry) = state.start_install().unwrap();
        assert_eq!(retry.version.to_string(), "0.2.0");
        assert_eq!(retry.manifest.source_revision, "b".repeat(40));
    }
}
