use super::*;

const FIRST_BOOT: &str = "01234567-89ab-cdef-0123-456789abcdef";

#[derive(Default)]
struct Inputs<'a> {
    env: &'a [(&'a str, &'a str)],
    boot: Option<&'a str>,
}

impl PathInputs for Inputs<'_> {
    fn var(&self, name: &str) -> Option<OsString> {
        self.env
            .iter()
            .find_map(|(key, value)| (*key == name).then(|| OsString::from(value)))
    }

    fn boot_session(&self) -> io::Result<String> {
        self.boot
            .map(str::to_owned)
            .context("no boot ID")
            .map_err(io::Error::other)
    }
}

fn state_roles<P: PlatformPaths>(inputs: &Inputs<'_>, expected: [&str; 3]) {
    let roles = [StateRole::Daemon, StateRole::Desktop, StateRole::TuiViews];
    for (role, expected) in roles.into_iter().zip(expected) {
        assert_eq!(P::state(inputs, role, None).unwrap(), Path::new(expected));
        let explicit = PathBuf::from("/explicit");
        assert_eq!(
            P::state(&Inputs::default(), role, Some(explicit.clone())).unwrap(),
            explicit
        );
    }
}

#[test]
fn existing_persistent_locations_need_no_migration() {
    state_roles::<Linux>(
        &Inputs {
            env: &[("XDG_STATE_HOME", "/state"), ("HOME", "/home")],
            ..Default::default()
        },
        [
            "/state/corvid",
            "/state/corvid/companion",
            "/state/corvid/clients/tui",
        ],
    );
    state_roles::<Linux>(
        &Inputs {
            env: &[("XDG_STATE_HOME", ""), ("HOME", "/home")],
            ..Default::default()
        },
        [
            "/home/.local/state/corvid",
            "/home/.local/state/corvid/companion",
            "/home/.local/state/corvid/clients/tui",
        ],
    );
    state_roles::<MacOs>(
        &Inputs {
            env: &[("HOME", "/home"), ("XDG_STATE_HOME", "/ignored")],
            ..Default::default()
        },
        [
            "/home/Library/Application Support/Corvid/daemon",
            "/home/Library/Application Support/Corvid/companion",
            "/home/Library/Application Support/Corvid/clients/tui",
        ],
    );
    state_roles::<Windows>(
        &Inputs {
            env: &[("LOCALAPPDATA", "/appdata")],
            ..Default::default()
        },
        [
            "/appdata/Corvid/daemon",
            "/appdata/Corvid/companion",
            "/appdata/Corvid/clients/tui",
        ],
    );
}

#[test]
fn state_roles_preserve_missing_and_empty_environment_behavior() {
    for env in [
        &[][..],
        &[("HOME", ""), ("XDG_STATE_HOME", ""), ("LOCALAPPDATA", "")][..],
    ] {
        let inputs = Inputs {
            env,
            ..Default::default()
        };
        for role in [StateRole::Daemon, StateRole::Desktop, StateRole::TuiViews] {
            assert!(Linux::state(&inputs, role, None).is_err());
            assert!(MacOs::state(&inputs, role, None).is_err());
            assert!(Windows::state(&inputs, role, None).is_err());
        }
    }
}

fn view_override<P: PlatformPaths>() {
    for (value, expected) in [("/custom", "/custom/tui"), ("", "tui")] {
        let env = [(VIEW_STATE_DIR, value)];
        let inputs = Inputs {
            env: &env,
            ..Default::default()
        };
        assert_eq!(
            P::state(&inputs, StateRole::TuiViews, None).unwrap(),
            Path::new(expected)
        );
        assert!(P::state(&inputs, StateRole::Daemon, None).is_err());
    }
}

#[test]
fn view_override_is_a_base_only_for_tui_views() {
    view_override::<Linux>();
    view_override::<MacOs>();
    view_override::<Windows>();
}

fn runtime_precedence<P: PlatformPaths>(env: &[(&str, &str)], expected_default: &str) {
    let inputs = Inputs {
        env,
        boot: Some(FIRST_BOOT),
    };
    let resolved = P::runtime(&inputs, None).unwrap();
    assert!(matches!(resolved, DaemonRuntime::Default(_)));
    assert_eq!(resolved.path(), Path::new(expected_default));
    for value in ["/custom", ""] {
        let inputs = Inputs {
            env: &[(super::RUNTIME_DIR, value)],
            ..Default::default()
        };
        let resolved = P::runtime(&inputs, None).unwrap();
        assert!(matches!(resolved, DaemonRuntime::Override(_)));
        assert_eq!(resolved.path(), Path::new(value));
        assert!(resolved.into_runtime_path().boot_parent.is_none());

        let cli = P::runtime(&inputs, Some(PathBuf::from("/cli"))).unwrap();
        assert!(matches!(cli, DaemonRuntime::Override(_)));
        assert_eq!(cli.path(), Path::new("/cli"));
    }
}

#[test]
fn runtime_precedence_distinguishes_overrides_from_platform_defaults() {
    runtime_precedence::<Linux>(&[("XDG_RUNTIME_DIR", "/run")], "/run/corvid");
    runtime_precedence::<MacOs>(&[("HOME", "/home")], "/home/.corvid/r-01234567-89ab-cd");
    runtime_precedence::<Windows>(&[("LOCALAPPDATA", "/appdata")], "/appdata/Corvid/runtime");

    for env in [
        &[][..],
        &[("HOME", ""), ("XDG_RUNTIME_DIR", ""), ("LOCALAPPDATA", "")][..],
    ] {
        let inputs = Inputs {
            env,
            ..Default::default()
        };
        let linux_err = Linux::runtime(&inputs, None).unwrap_err();
        assert!(linux_err.is::<RuntimeDirectoryUnavailable>());
        assert!(!linux_err.to_string().contains("--runtime-dir"));
        assert!(MacOs::runtime(&inputs, None).is_err());
        assert!(Windows::runtime(&inputs, None).is_err());
    }
}

#[cfg(target_os = "macos")]
#[test]
fn macos_resolution_is_read_only_and_preparation_checks_the_boot_parent() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let home = tempfile::tempdir_in(std::env::home_dir().unwrap()).unwrap();
    let inputs = Inputs {
        env: &[("HOME", home.path().to_str().unwrap())],
        boot: Some(FIRST_BOOT),
    };
    let parent = home.path().join(".corvid");
    let runtime = MacOs::runtime(&inputs, None).unwrap();
    assert!(!parent.exists());
    assert!(!runtime.prepare().unwrap().exists());
    assert_eq!(
        parent.metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );

    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o770)).unwrap();
    assert!(MacOs::runtime(&inputs, None).unwrap().prepare().is_err());
    std::fs::remove_dir(&parent).unwrap();
    let other = home.path().join("other");
    std::fs::create_dir(&other).unwrap();
    symlink(other, parent).unwrap();
    assert!(MacOs::runtime(&inputs, None).unwrap().prepare().is_err());
}

#[test]
fn desktop_hub_and_extension_runtime_dirs_do_not_collide_with_daemon() {
    let inputs = Inputs {
        env: &[
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("HOME", "/home"),
            ("LOCALAPPDATA", r"C:\Users\alice\AppData\Local"),
        ],
        boot: Some(FIRST_BOOT),
    };
    let daemon_hub = scoped_runtime(&inputs, None, HUB_RUNTIME_DIR, "hub").unwrap();
    let desktop_hub = scoped_runtime(&inputs, None, HUB_RUNTIME_DIR, "desktop-hub").unwrap();
    let daemon_ext = scoped_runtime(&inputs, None, EXTENSION_RUNTIME_DIR, "ext").unwrap();
    let desktop_ext = scoped_runtime(&inputs, None, EXTENSION_RUNTIME_DIR, "desktop-ext").unwrap();
    assert_ne!(daemon_hub.path(), desktop_hub.path());
    assert_ne!(daemon_ext.path(), desktop_ext.path());

    let env_inputs = Inputs {
        env: &[
            (HUB_RUNTIME_DIR, "/custom/hub"),
            (EXTENSION_RUNTIME_DIR, "/custom/ext"),
        ],
        ..Default::default()
    };
    assert_eq!(
        scoped_runtime(&env_inputs, None, HUB_RUNTIME_DIR, "desktop-hub")
            .unwrap()
            .path(),
        Path::new("/custom/hub")
    );
    assert_eq!(
        scoped_runtime(&env_inputs, None, EXTENSION_RUNTIME_DIR, "desktop-ext")
            .unwrap()
            .path(),
        Path::new("/custom/ext")
    );
}
