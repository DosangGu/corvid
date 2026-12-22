use super::*;

const FIRST_BOOT: &str = "01234567-89ab-cdef-0123-456789abcdef";

#[derive(Default)]
struct Inputs<'a> {
    env: &'a [(&'a str, &'a str)],
    boot: Option<&'a str>,
    wsl_kernel: bool,
    unsafe_runtime_candidates: bool,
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

    fn is_wsl_kernel(&self) -> bool {
        self.wsl_kernel
    }

    fn is_safe_runtime_candidate(&self, _path: &Path) -> bool {
        !self.unsafe_runtime_candidates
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
        ..Default::default()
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
        ..Default::default()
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
        ..Default::default()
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

#[test]
fn linux_wsl_falls_back_to_boot_scoped_runtime_when_xdg_is_unsafe_or_missing() {
    let expected_fallback = Path::new("/home/.corvid/r-01234567-89ab-cdef-0123");
    let expected_parent = Path::new("/home/.corvid");

    for (wsl_kernel, env) in [
        (
            true,
            &[
                ("XDG_RUNTIME_DIR", "/mnt/wslg/runtime-dir"),
                ("HOME", "/home"),
            ][..],
        ),
        (
            false,
            &[
                ("XDG_RUNTIME_DIR", "/mnt/wslg/runtime-dir"),
                ("HOME", "/home"),
                ("WSL_DISTRO_NAME", "Ubuntu"),
            ][..],
        ),
        (
            false,
            &[
                ("XDG_RUNTIME_DIR", "/mnt/wslg/runtime-dir"),
                ("HOME", "/home"),
                ("WSL_INTEROP", "/run/WSL/1_interop"),
            ][..],
        ),
    ] {
        let inputs = Inputs {
            env,
            boot: Some(FIRST_BOOT),
            wsl_kernel,
            unsafe_runtime_candidates: true,
        };
        let resolved = Linux::runtime(&inputs, None).unwrap();
        assert!(matches!(resolved, DaemonRuntime::Default(_)));
        assert_eq!(resolved.path(), expected_fallback);
        assert_eq!(
            resolved.into_runtime_path().boot_parent.as_deref(),
            Some(expected_parent)
        );
    }

    // WSL with a safe XDG_RUNTIME_DIR keeps $XDG_RUNTIME_DIR/corvid.
    let safe_wsl = Inputs {
        env: &[("XDG_RUNTIME_DIR", "/run/user/1000"), ("HOME", "/home")],
        boot: Some(FIRST_BOOT),
        wsl_kernel: true,
        unsafe_runtime_candidates: false,
    };
    let resolved = Linux::runtime(&safe_wsl, None).unwrap();
    assert_eq!(resolved.path(), Path::new("/run/user/1000/corvid"));
    assert!(resolved.into_runtime_path().boot_parent.is_none());

    // WSL with unset or empty XDG_RUNTIME_DIR falls back when HOME is set.
    for xdg in [
        &[("HOME", "/home")][..],
        &[("XDG_RUNTIME_DIR", ""), ("HOME", "/home")][..],
    ] {
        let inputs = Inputs {
            env: xdg,
            boot: Some(FIRST_BOOT),
            wsl_kernel: true,
            unsafe_runtime_candidates: false,
        };
        let resolved = Linux::runtime(&inputs, None).unwrap();
        assert_eq!(resolved.path(), expected_fallback);
        assert_eq!(
            resolved.into_runtime_path().boot_parent.as_deref(),
            Some(expected_parent)
        );
    }

    // WSL without HOME returns RuntimeDirectoryUnavailable when XDG is unset.
    let wsl_no_env = Inputs {
        env: &[],
        boot: Some(FIRST_BOOT),
        wsl_kernel: true,
        unsafe_runtime_candidates: false,
    };
    assert!(
        Linux::runtime(&wsl_no_env, None)
            .unwrap_err()
            .is::<RuntimeDirectoryUnavailable>()
    );

    // WSL with unsafe XDG and unset HOME fails explicitly.
    let wsl_unsafe_no_home = Inputs {
        env: &[("XDG_RUNTIME_DIR", "/mnt/wslg/runtime-dir")],
        boot: Some(FIRST_BOOT),
        wsl_kernel: true,
        unsafe_runtime_candidates: true,
    };
    assert!(
        Linux::runtime(&wsl_unsafe_no_home, None)
            .unwrap_err()
            .to_string()
            .contains("HOME is unavailable")
    );

    // WSL with invalid boot_id fails explicitly.
    let wsl_bad_boot = Inputs {
        env: &[("HOME", "/home")],
        boot: Some("not-a-boot-id"),
        wsl_kernel: true,
        unsafe_runtime_candidates: false,
    };
    assert!(Linux::runtime(&wsl_bad_boot, None).is_err());

    // Explicit env and CLI overrides bypass fallback.
    let wsl_override = Inputs {
        env: &[
            ("CORVID_RUNTIME_DIR", "/custom/runtime"),
            ("XDG_RUNTIME_DIR", "/mnt/wslg/runtime-dir"),
            ("HOME", "/home"),
        ],
        boot: Some(FIRST_BOOT),
        wsl_kernel: true,
        unsafe_runtime_candidates: true,
    };
    let resolved = Linux::runtime(&wsl_override, None).unwrap();
    assert!(matches!(resolved, DaemonRuntime::Override(_)));
    assert_eq!(resolved.path(), Path::new("/custom/runtime"));
    assert!(resolved.into_runtime_path().boot_parent.is_none());

    let cli = Linux::runtime(&wsl_override, Some(PathBuf::from("/cli/runtime"))).unwrap();
    assert!(matches!(cli, DaemonRuntime::Override(_)));
    assert_eq!(cli.path(), Path::new("/cli/runtime"));
    assert!(cli.into_runtime_path().boot_parent.is_none());

    // Non-WSL Linux remains fail-closed: unsafe XDG is not redirected, unset XDG requires it.
    let non_wsl_unsafe = Inputs {
        env: &[("XDG_RUNTIME_DIR", "/tmp/unsafe"), ("HOME", "/home")],
        boot: Some(FIRST_BOOT),
        wsl_kernel: false,
        unsafe_runtime_candidates: true,
    };
    let resolved = Linux::runtime(&non_wsl_unsafe, None).unwrap();
    assert_eq!(resolved.path(), Path::new("/tmp/unsafe/corvid"));
    assert!(resolved.into_runtime_path().boot_parent.is_none());

    let non_wsl_unset = Inputs {
        env: &[("HOME", "/home")],
        boot: Some(FIRST_BOOT),
        wsl_kernel: false,
        unsafe_runtime_candidates: false,
    };
    assert!(
        Linux::runtime(&non_wsl_unset, None)
            .unwrap_err()
            .is::<RuntimeDirectoryUnavailable>()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn linux_wsl_resolution_is_read_only_and_checks_real_xdg_and_boot_parent() {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    struct RealCheckInputs<'a> {
        env: &'a [(&'a str, &'a str)],
        boot: &'a str,
    }

    impl PathInputs for RealCheckInputs<'_> {
        fn var(&self, name: &str) -> Option<OsString> {
            self.env
                .iter()
                .find_map(|(key, value)| (*key == name).then(|| OsString::from(value)))
        }

        fn boot_session(&self) -> io::Result<String> {
            Ok(self.boot.to_owned())
        }

        fn is_wsl_kernel(&self) -> bool {
            true
        }

        fn is_safe_runtime_candidate(&self, path: &Path) -> bool {
            crate::unix::is_safe_runtime_candidate(path)
        }
    }

    let fixture = tempfile::tempdir_in(std::env::home_dir().unwrap()).unwrap();
    let home = fixture.path();
    let home_str = home.to_str().unwrap();
    let parent = home.join(".corvid");
    let expected_fallback = parent.join(format!(
        "r-{}",
        &FIRST_BOOT[..LINUX_BOOT_RUNTIME_PREFIX_LEN]
    ));

    let writable = home.join("wslg");
    let unsafe_xdg = writable.join("runtime-dir");
    fs::create_dir_all(&unsafe_xdg).unwrap();
    fs::set_permissions(&writable, fs::Permissions::from_mode(0o1777)).unwrap();

    let safe_xdg = home.join("safe-xdg");
    fs::create_dir(&safe_xdg).unwrap();
    fs::set_permissions(&safe_xdg, fs::Permissions::from_mode(0o700)).unwrap();

    let symlink_xdg = home.join("symlink-xdg");
    symlink(&safe_xdg, &symlink_xdg).unwrap();

    let public_xdg = home.join("public-xdg");
    fs::create_dir_all(public_xdg.join("corvid")).unwrap();
    fs::set_permissions(&public_xdg, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(public_xdg.join("corvid"), fs::Permissions::from_mode(0o755)).unwrap();

    let missing_xdg = home.join("missing-xdg");

    let safe_with_subdir = home.join("safe-with-subdir");
    fs::create_dir_all(safe_with_subdir.join("corvid")).unwrap();
    fs::set_permissions(&safe_with_subdir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(
        safe_with_subdir.join("corvid"),
        fs::Permissions::from_mode(0o700),
    )
    .unwrap();

    for unsafe_dir in [&unsafe_xdg, &symlink_xdg, &public_xdg, &missing_xdg] {
        let inputs = RealCheckInputs {
            env: &[
                ("XDG_RUNTIME_DIR", unsafe_dir.to_str().unwrap()),
                ("HOME", home_str),
            ],
            boot: FIRST_BOOT,
        };
        let resolved = Linux::runtime(&inputs, None).unwrap();
        assert_eq!(resolved.path(), expected_fallback);
        assert!(!parent.exists());
    }

    for safe_dir in [&safe_xdg, &safe_with_subdir] {
        let inputs = RealCheckInputs {
            env: &[
                ("XDG_RUNTIME_DIR", safe_dir.to_str().unwrap()),
                ("HOME", home_str),
            ],
            boot: FIRST_BOOT,
        };
        let resolved = Linux::runtime(&inputs, None).unwrap();
        assert_eq!(resolved.path(), safe_dir.join("corvid"));
    }

    let fallback_inputs = RealCheckInputs {
        env: &[
            ("XDG_RUNTIME_DIR", unsafe_xdg.to_str().unwrap()),
            ("HOME", home_str),
        ],
        boot: FIRST_BOOT,
    };
    let prepared = Linux::runtime(&fallback_inputs, None)
        .unwrap()
        .prepare()
        .unwrap();
    assert_eq!(prepared, expected_fallback);
    assert!(!prepared.exists());
    assert_eq!(
        parent.metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );

    fs::set_permissions(&parent, fs::Permissions::from_mode(0o770)).unwrap();
    assert!(
        Linux::runtime(&fallback_inputs, None)
            .unwrap()
            .prepare()
            .is_err()
    );

    fs::remove_dir(&parent).unwrap();
    let other = home.join("other");
    fs::create_dir(&other).unwrap();
    symlink(other, &parent).unwrap();
    assert!(
        Linux::runtime(&fallback_inputs, None)
            .unwrap()
            .prepare()
            .is_err()
    );
}
