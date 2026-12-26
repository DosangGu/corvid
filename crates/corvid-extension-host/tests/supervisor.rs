#![cfg(feature = "plugin-runtime")]

use std::collections::HashSet;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use corvid_extension_host::discovery::{DiscoveredPlugin, discover_in_dirs};
use corvid_extension_host::host::ExtensionRegistry;
use corvid_extension_host::manifest::PluginScope;
use corvid_extension_host::supervisor::PluginSupervisor;

const TEST_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const TEST_POLL_INTERVAL: Duration = Duration::from_millis(25);

#[cfg(windows)]
const PROBE_SPEC_MARKER: &[u8] = b"\nCORVID_SUPERVISOR_PROBE_SPEC:";

enum TestPluginSpec {
    EnvAndSleep,
    VersionAndSleep(PathBuf),
    TextAndSleep { marker: PathBuf, text: String },
    PidTagAndSleep { marker: PathBuf, tag: String },
    PidAndSleep(PathBuf),
    Crash,
}

fn discover_test_plugins(plugins_dir: &Path) -> Vec<DiscoveredPlugin> {
    let dir_buf = plugins_dir.to_path_buf();
    let dirs = std::slice::from_ref(&dir_buf);
    #[cfg(windows)]
    {
        discover_in_dirs(dirs, &[])
    }
    #[cfg(not(windows))]
    {
        discover_in_dirs(&[], dirs)
    }
}

fn entrypoint_json_snippet() -> &'static str {
    #[cfg(windows)]
    {
        r#""entrypoint": { "windows": "plugin.exe", "args": ["--exact", "supervisor_probe_entrypoint", "--nocapture"] }"#
    }
    #[cfg(not(windows))]
    {
        r#""entrypoint": { "unix": "run.sh" }"#
    }
}

fn install_plugin_entrypoint(plugin_dir: &Path, spec: &TestPluginSpec) {
    #[cfg(unix)]
    {
        let script = plugin_dir.join("run.sh");
        let body = match spec {
            TestPluginSpec::EnvAndSleep => {
                "#!/bin/sh\nprintf '%s|%s|%s|%s\\n' \"$CORVID_PLUGIN_ID\" \"$CORVID_PLUGIN_VERSION\" \"$CORVID_EXTENSION_RUNTIME_DIR\" \"$CORVID_HUB_RUNTIME_DIR\" > \"$CORVID_PLUGIN_DATA_DIR/env.txt\"\nsleep 30\n".to_owned()
            }
            TestPluginSpec::VersionAndSleep(marker) => format!(
                "#!/bin/sh\nprintf '%s\\n' \"$CORVID_PLUGIN_VERSION\" > \"{}\"\nsleep 30\n",
                marker.display()
            ),
            TestPluginSpec::TextAndSleep { marker, text } => format!(
                "#!/bin/sh\necho \"{text}\" > \"{}\"\nsleep 30\n",
                marker.display()
            ),
            TestPluginSpec::PidTagAndSleep { marker, tag } => format!(
                "#!/bin/sh\nprintf '%s|{tag}\\n' \"$$\" > \"{}\"\nsleep 30\n",
                marker.display()
            ),
            TestPluginSpec::PidAndSleep(marker) => format!(
                "#!/bin/sh\necho \"$$\" > \"{}\"\nsleep 30\n",
                marker.display()
            ),
            TestPluginSpec::Crash => "#!/bin/sh\nexit 1\n".to_owned(),
        };
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(windows)]
    {
        use std::io::Write as _;
        use std::sync::atomic::{AtomicUsize, Ordering};

        static GEN: AtomicUsize = AtomicUsize::new(1);
        let generation = GEN.fetch_add(1, Ordering::Relaxed);
        let payload = match spec {
            TestPluginSpec::EnvAndSleep => "env_sleep||".to_owned(),
            TestPluginSpec::VersionAndSleep(marker) => {
                format!("ver_sleep|{}|", marker.display())
            }
            TestPluginSpec::TextAndSleep { marker, text } => {
                format!("text_sleep|{}|{text}", marker.display())
            }
            TestPluginSpec::PidTagAndSleep { marker, tag } => {
                format!("pid_tag_sleep|{}|{tag}", marker.display())
            }
            TestPluginSpec::PidAndSleep(marker) => {
                format!("pid_sleep|{}|", marker.display())
            }
            TestPluginSpec::Crash => "crash||".to_owned(),
        };
        let pad = "x".repeat(generation);
        let trailer = format!(
            "{}{payload}|gen={generation}|{pad}",
            std::str::from_utf8(PROBE_SPEC_MARKER).unwrap()
        );

        let exe = plugin_dir.join("plugin.exe");
        let tmp = plugin_dir.join(format!("plugin.exe.tmp.{generation}"));
        std::fs::copy(std::env::current_exe().unwrap(), &tmp).unwrap();
        let mut f = std::fs::OpenOptions::new().append(true).open(&tmp).unwrap();
        f.write_all(trailer.as_bytes()).unwrap();
        drop(f);

        if exe.exists() {
            let old = plugin_dir.join(format!("plugin.exe.old.{generation}"));
            std::fs::rename(&exe, &old).unwrap();
        }
        std::fs::rename(&tmp, &exe).unwrap();
    }
}

#[cfg(windows)]
#[test]
fn supervisor_probe_entrypoint() {
    use std::io::{Read as _, Seek as _, SeekFrom};

    let Some(_plugin_id) = std::env::var_os("CORVID_PLUGIN_ID") else {
        return;
    };

    let exe_path = std::env::current_exe().expect("current_exe");
    let mut file = std::fs::File::open(&exe_path).expect("open current_exe");
    let len = file.metadata().expect("exe metadata").len();
    let tail_len = len.min(8192);
    file.seek(SeekFrom::Start(len - tail_len))
        .expect("seek tail");
    let mut tail = Vec::with_capacity(tail_len as usize);
    file.read_to_end(&mut tail).expect("read tail");

    let pos = tail
        .windows(PROBE_SPEC_MARKER.len())
        .rposition(|w| w == PROBE_SPEC_MARKER)
        .expect("probe spec marker in trailer");
    let raw_spec = std::str::from_utf8(&tail[pos + PROBE_SPEC_MARKER.len()..]).expect("utf8 spec");
    let mut parts = raw_spec.split('|');
    let kind = parts.next().expect("spec kind");
    let marker = parts.next().expect("spec marker");
    let extra = parts.next().expect("spec extra");

    match kind {
        "crash" => std::process::exit(1),
        "env_sleep" => {
            let id = std::env::var("CORVID_PLUGIN_ID").unwrap_or_default();
            let ver = std::env::var("CORVID_PLUGIN_VERSION").unwrap_or_default();
            let ext = std::env::var("CORVID_EXTENSION_RUNTIME_DIR").unwrap_or_default();
            let hub = std::env::var("CORVID_HUB_RUNTIME_DIR").unwrap_or_default();
            let data_dir = PathBuf::from(std::env::var_os("CORVID_PLUGIN_DATA_DIR").unwrap());
            std::fs::create_dir_all(&data_dir).unwrap();
            std::fs::write(
                data_dir.join("env.txt"),
                format!("{id}|{ver}|{ext}|{hub}\n"),
            )
            .unwrap();
        }
        "ver_sleep" => {
            let ver = std::env::var("CORVID_PLUGIN_VERSION").unwrap_or_default();
            let path = Path::new(marker);
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::write(path, format!("{ver}\n")).unwrap();
        }
        "text_sleep" => {
            let path = Path::new(marker);
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::write(path, format!("{extra}\n")).unwrap();
        }
        "pid_tag_sleep" => {
            let path = Path::new(marker);
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::write(path, format!("{}|{extra}\n", std::process::id())).unwrap();
        }
        "pid_sleep" => {
            let path = Path::new(marker);
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            std::fs::write(path, format!("{}\n", std::process::id())).unwrap();
        }
        other => panic!("unknown probe spec kind: {other}"),
    }

    std::thread::sleep(Duration::from_secs(30));
}

fn assert_no_errors(errs: Vec<(String, anyhow::Error)>, context: &str) {
    if !errs.is_empty() {
        let details: Vec<String> = errs
            .into_iter()
            .map(|(id, err)| format!("{id}: {err:#}"))
            .collect();
        panic!(
            "{context}: unexpected plugin errors: {}",
            details.join("; ")
        );
    }
}

fn wait_until<T>(timeout: Duration, description: &str, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {timeout:?} waiting for {description}"
        );
        std::thread::sleep(TEST_POLL_INTERVAL);
    }
}

#[test]
fn spawns_plugin_with_env_vars_and_shuts_down() {
    let dir = tempfile::tempdir().unwrap();
    let plugin_dir = dir.path().join("plugins").join("dummy");
    std::fs::create_dir_all(&plugin_dir).unwrap();

    let marker = dir
        .path()
        .join("plugin-data")
        .join("community.dummy")
        .join("env.txt");
    install_plugin_entrypoint(&plugin_dir, &TestPluginSpec::EnvAndSleep);

    let entrypoint = entrypoint_json_snippet();
    std::fs::write(
        plugin_dir.join("plugin.json"),
        format!(
            r#"{{
                "schema_version": 1,
                "id": "community.dummy",
                "name": "Dummy",
                "version": "0.2.0",
                "publisher": "community",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.13.0",
                {entrypoint},
                "permissions": ["read.terminals"]
            }}"#
        ),
    )
    .unwrap();

    let registry =
        ExtensionRegistry::from_discovered(discover_test_plugins(&dir.path().join("plugins")));
    let ext_dir = dir.path().join("ext");
    let mut supervisor = PluginSupervisor::default();
    let errs = supervisor.spawn_background_services(&registry, &ext_dir);
    assert_no_errors(errs, "spawns_plugin_with_env_vars_and_shuts_down");
    assert!(supervisor.is_running("community.dummy"));

    let recorded = wait_until(TEST_WAIT_TIMEOUT, "env marker file", || {
        std::fs::read_to_string(&marker)
            .ok()
            .filter(|s| !s.trim().is_empty())
    });
    assert_eq!(
        recorded.trim(),
        format!("community.dummy|0.2.0|{}|", ext_dir.display())
    );

    supervisor.shutdown_all();
    assert!(!supervisor.is_running("community.dummy"));
}

#[test]
fn reconcile_restarts_running_plugin_when_version_changes() {
    let dir = tempfile::tempdir().unwrap();
    let plugin_dir = dir.path().join("plugins").join("dummy");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    let marker = dir
        .path()
        .join("plugin-data")
        .join("community.dummy")
        .join("ver.txt");
    install_plugin_entrypoint(
        &plugin_dir,
        &TestPluginSpec::VersionAndSleep(marker.clone()),
    );

    let entrypoint = entrypoint_json_snippet();
    let manifest_v1 = format!(
        r#"{{
            "schema_version": 1,
            "id": "community.dummy",
            "name": "Dummy",
            "version": "0.1.0",
            "publisher": "community",
            "trust": "user",
            "kind": ["background-service"],
            "min_corvid_version": "0.14.0",
            {entrypoint},
            "permissions": ["read.terminals"]
        }}"#
    );
    std::fs::write(plugin_dir.join("plugin.json"), &manifest_v1).unwrap();

    let reg_v1 =
        ExtensionRegistry::from_discovered(discover_test_plugins(&dir.path().join("plugins")));
    let mut supervisor = PluginSupervisor::default();
    assert_no_errors(
        supervisor.reconcile_with_grace(
            &reg_v1,
            &dir.path().join("ext"),
            &HashSet::new(),
            Duration::ZERO,
        ),
        "reconcile_restarts_running_plugin_when_version_changes v1",
    );
    assert!(supervisor.is_running("community.dummy"));

    // Upgrade version on disk and reconcile.
    std::fs::write(
        plugin_dir.join("plugin.json"),
        manifest_v1.replace("0.1.0", "0.2.0"),
    )
    .unwrap();
    let reg_v2 =
        ExtensionRegistry::from_discovered(discover_test_plugins(&dir.path().join("plugins")));
    assert_no_errors(
        supervisor.reconcile_with_grace(
            &reg_v2,
            &dir.path().join("ext"),
            &HashSet::new(),
            Duration::ZERO,
        ),
        "reconcile_restarts_running_plugin_when_version_changes v2",
    );
    let version = wait_until(TEST_WAIT_TIMEOUT, "version 0.2.0 marker", || {
        std::fs::read_to_string(&marker)
            .ok()
            .filter(|s| s.trim() == "0.2.0")
    });
    assert_eq!(version.trim(), "0.2.0");
    supervisor.shutdown_all();
}

#[test]
fn with_scope_spawns_matching_scope_and_ignores_other_scope() {
    let dir = tempfile::tempdir().unwrap();
    let entrypoint = entrypoint_json_snippet();
    let make_plugin = |folder: &str, id: &str, scope_json: &str| -> PathBuf {
        let pdir = dir.path().join("plugins").join(folder);
        std::fs::create_dir_all(&pdir).unwrap();
        let marker = dir
            .path()
            .join("plugin-data")
            .join(id)
            .join(format!("{folder}.ran.txt"));
        install_plugin_entrypoint(
            &pdir,
            &TestPluginSpec::TextAndSleep {
                marker: marker.clone(),
                text: "ok".to_owned(),
            },
        );
        std::fs::write(
            pdir.join("plugin.json"),
            format!(
                r#"{{
                    "schema_version": 1,
                    "id": "{id}",
                    "name": "{id}",
                    "version": "0.1.0",
                    "publisher": "community",
                    "trust": "user",
                    "kind": ["background-service"],
                    "scope": {scope_json},
                    "min_corvid_version": "0.14.0",
                    {entrypoint},
                    "permissions": ["read.terminals"]
                }}"#
            ),
        )
        .unwrap();
        marker
    };

    let remote_marker = make_plugin("remote-svc", "community.remote", r#"["remote"]"#);
    let local_marker = make_plugin("local-svc", "community.local", r#"["local"]"#);

    let reg =
        ExtensionRegistry::from_discovered(discover_test_plugins(&dir.path().join("plugins")));
    let mut supervisor = PluginSupervisor::with_scope(PluginScope::Remote);
    assert_no_errors(
        supervisor.spawn_background_services(&reg, &dir.path().join("ext")),
        "with_scope_spawns_matching_scope_and_ignores_other_scope",
    );
    assert!(supervisor.is_running("community.remote"));
    assert!(!supervisor.is_running("community.local"));
    wait_until(TEST_WAIT_TIMEOUT, "remote scope marker", || {
        std::fs::read_to_string(&remote_marker)
            .ok()
            .filter(|s| s.trim() == "ok")
    });
    assert!(!local_marker.exists());
    supervisor.shutdown_all();
}

#[test]
fn reconcile_restarts_running_plugin_when_binary_changes_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let plugin_dir = dir.path().join("plugins").join("dummy");
    std::fs::create_dir_all(&plugin_dir).unwrap();

    let marker = dir
        .path()
        .join("plugin-data")
        .join("community.dummy")
        .join("marker.txt");
    install_plugin_entrypoint(
        &plugin_dir,
        &TestPluginSpec::PidTagAndSleep {
            marker: marker.clone(),
            tag: "build-1".to_owned(),
        },
    );

    let entrypoint = entrypoint_json_snippet();
    std::fs::write(
        plugin_dir.join("plugin.json"),
        format!(
            r#"{{
                "schema_version": 1,
                "id": "community.dummy",
                "name": "Dummy",
                "version": "0.1.0",
                "publisher": "community",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.14.0",
                {entrypoint},
                "permissions": ["read.terminals"]
            }}"#
        ),
    )
    .unwrap();

    let reg_v1 =
        ExtensionRegistry::from_discovered(discover_test_plugins(&dir.path().join("plugins")));
    let mut supervisor = PluginSupervisor::default();
    assert_no_errors(
        supervisor.reconcile_with_grace(
            &reg_v1,
            &dir.path().join("ext"),
            &HashSet::new(),
            Duration::ZERO,
        ),
        "reconcile_restarts_running_plugin_when_binary_changes_in_place v1",
    );

    let first_pid = wait_until(TEST_WAIT_TIMEOUT, "initial build-1 marker", || {
        let content = std::fs::read_to_string(&marker).ok()?;
        let (pid_str, tag) = content.trim().split_once('|')?;
        (tag == "build-1").then(|| pid_str.parse::<u32>().ok())?
    });

    // Replace the entrypoint in-place at the exact same path and manifest version.
    install_plugin_entrypoint(
        &plugin_dir,
        &TestPluginSpec::PidTagAndSleep {
            marker: marker.clone(),
            tag: "build-2".to_owned(),
        },
    );

    let reg_v2 =
        ExtensionRegistry::from_discovered(discover_test_plugins(&dir.path().join("plugins")));
    assert_no_errors(
        supervisor.reconcile_with_grace(
            &reg_v2,
            &dir.path().join("ext"),
            &HashSet::new(),
            Duration::ZERO,
        ),
        "reconcile_restarts_running_plugin_when_binary_changes_in_place v2",
    );

    let second_pid = wait_until(TEST_WAIT_TIMEOUT, "restarted build-2 marker", || {
        let content = std::fs::read_to_string(&marker).ok()?;
        let (pid_str, tag) = content.trim().split_once('|')?;
        (tag == "build-2").then(|| pid_str.parse::<u32>().ok())?
    });
    assert_ne!(second_pid, first_pid);
    supervisor.shutdown_all();
}

#[test]
fn reconcile_resets_paused_crash_state_when_binary_changes() {
    let dir = tempfile::tempdir().unwrap();
    let plugin_dir = dir.path().join("plugins").join("crashy");
    std::fs::create_dir_all(&plugin_dir).unwrap();

    let marker = dir
        .path()
        .join("plugin-data")
        .join("community.crashy")
        .join("marker.txt");
    install_plugin_entrypoint(&plugin_dir, &TestPluginSpec::Crash);

    let entrypoint = entrypoint_json_snippet();
    std::fs::write(
        plugin_dir.join("plugin.json"),
        format!(
            r#"{{
                "schema_version": 1,
                "id": "community.crashy",
                "name": "Crashy",
                "version": "0.1.0",
                "publisher": "community",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.14.0",
                {entrypoint},
                "permissions": ["read.terminals"]
            }}"#
        ),
    )
    .unwrap();

    let reg =
        ExtensionRegistry::from_discovered(discover_test_plugins(&dir.path().join("plugins")));
    let mut supervisor = PluginSupervisor::default();
    supervisor = supervisor.with_crash_backoff(Duration::ZERO);

    let mut paused_errors = 0usize;
    let deadline = Instant::now() + TEST_WAIT_TIMEOUT;
    while Instant::now() < deadline {
        let errs = supervisor.spawn_background_services(&reg, &dir.path().join("ext"));
        paused_errors += errs.len();
        if paused_errors >= 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        paused_errors, 1,
        "paused plugin should report its pause error once instead of spamming"
    );
    assert_no_errors(
        supervisor.spawn_background_services(&reg, &dir.path().join("ext")),
        "paused plugin repeat spawn_background_services",
    );

    // Replace the crashing script with a healthy one at the same path/version.
    install_plugin_entrypoint(
        &plugin_dir,
        &TestPluginSpec::TextAndSleep {
            marker: marker.clone(),
            text: "healthy".to_owned(),
        },
    );

    let reg_fixed =
        ExtensionRegistry::from_discovered(discover_test_plugins(&dir.path().join("plugins")));
    assert_no_errors(
        supervisor.reconcile_with_grace(
            &reg_fixed,
            &dir.path().join("ext"),
            &HashSet::new(),
            Duration::ZERO,
        ),
        "reconcile_resets_paused_crash_state_when_binary_changes",
    );
    assert!(supervisor.is_running("community.crashy"));
    let healthy = wait_until(TEST_WAIT_TIMEOUT, "healthy marker", || {
        std::fs::read_to_string(&marker)
            .ok()
            .filter(|s| s.trim() == "healthy")
    });
    assert_eq!(healthy.trim(), "healthy");
    supervisor.shutdown_all();
}

#[test]
fn reconcile_restarts_running_plugin_when_permissions_change() {
    let dir = tempfile::tempdir().unwrap();
    let plugin_dir = dir.path().join("plugins").join("perms");
    std::fs::create_dir_all(&plugin_dir).unwrap();

    let marker = dir
        .path()
        .join("plugin-data")
        .join("community.perms")
        .join("pid.txt");
    install_plugin_entrypoint(&plugin_dir, &TestPluginSpec::PidAndSleep(marker.clone()));

    let entrypoint = entrypoint_json_snippet();
    let manifest_with_perms = |perms_json: &str| {
        format!(
            r#"{{
                "schema_version": 1,
                "id": "community.perms",
                "name": "Perms",
                "version": "0.1.0",
                "publisher": "community",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.14.0",
                {entrypoint},
                "permissions": {perms_json}
            }}"#
        )
    };
    std::fs::write(
        plugin_dir.join("plugin.json"),
        manifest_with_perms(r#"["read.hosts", "read.terminals"]"#),
    )
    .unwrap();

    let reg_1 =
        ExtensionRegistry::from_discovered(discover_test_plugins(&dir.path().join("plugins")));
    let mut supervisor = PluginSupervisor::default();
    assert_no_errors(
        supervisor.reconcile_with_grace(
            &reg_1,
            &dir.path().join("ext"),
            &HashSet::new(),
            Duration::ZERO,
        ),
        "reconcile_restarts_running_plugin_when_permissions_change reg_1",
    );

    let first_pid = wait_until(TEST_WAIT_TIMEOUT, "initial plugin pid", || {
        std::fs::read_to_string(&marker)
            .ok()?
            .trim()
            .parse::<u32>()
            .ok()
    });

    let _ = std::fs::remove_file(&marker);
    std::fs::write(
        plugin_dir.join("plugin.json"),
        manifest_with_perms(r#"["read.hosts"]"#),
    )
    .unwrap();
    let reg_2 =
        ExtensionRegistry::from_discovered(discover_test_plugins(&dir.path().join("plugins")));
    assert_no_errors(
        supervisor.reconcile_with_grace(
            &reg_2,
            &dir.path().join("ext"),
            &HashSet::new(),
            Duration::ZERO,
        ),
        "reconcile_restarts_running_plugin_when_permissions_change reg_2",
    );

    let second_pid = wait_until(TEST_WAIT_TIMEOUT, "restarted plugin pid", || {
        std::fs::read_to_string(&marker)
            .ok()?
            .trim()
            .parse::<u32>()
            .ok()
    });
    assert_ne!(second_pid, first_pid);
    supervisor.shutdown_all();
}

#[test]
fn supervisor_orders_providers_before_consumers_and_stops_blocked_dependents() {
    let dir = tempfile::tempdir().unwrap();
    let plugins_dir = dir.path().join("plugins");
    let order_log = dir.path().join("plugin-data");
    let entrypoint = entrypoint_json_snippet();

    let make_plugin = |folder: &str, id: &str, extra_json: &str| {
        let pdir = plugins_dir.join(folder);
        std::fs::create_dir_all(&pdir).unwrap();
        install_plugin_entrypoint(
            &pdir,
            &TestPluginSpec::TextAndSleep {
                marker: order_log.join(id).join("started.txt"),
                text: id.to_owned(),
            },
        );
        std::fs::write(
            pdir.join("plugin.json"),
            format!(
                r#"{{
                    "schema_version": 1,
                    "id": "{id}",
                    "name": "{id}",
                    "version": "0.1.0",
                    "publisher": "corvid",
                    "trust": "user",
                    "kind": ["background-service"],
                    "min_corvid_version": "0.15.0",
                    {entrypoint},
                    {extra_json}
                }}"#
            ),
        )
        .unwrap();
    };

    // Alphabetically "a-consumer" comes first, but "z-provider" must be spawned first.
    make_plugin(
        "a-consumer",
        "corvid.a-consumer",
        r#""requires": ["ai.agents.v1"], "permissions": ["service.consume"]"#,
    );
    make_plugin(
        "z-provider",
        "corvid.z-provider",
        r#""provides": ["ai.agents.v1"], "permissions": ["service.provide"]"#,
    );

    let reg_both = ExtensionRegistry::from_discovered(discover_test_plugins(&plugins_dir));
    let mut supervisor = PluginSupervisor::default();
    let errs = supervisor.reconcile_with_grace(
        &reg_both,
        &dir.path().join("ext"),
        &HashSet::new(),
        Duration::ZERO,
    );
    assert_no_errors(errs, "supervisor_orders_providers_before_consumers initial");
    assert!(supervisor.is_running("corvid.z-provider"));
    assert!(supervisor.is_running("corvid.a-consumer"));

    let provider_started = order_log.join("corvid.z-provider").join("started.txt");
    let consumer_started = order_log.join("corvid.a-consumer").join("started.txt");
    wait_until(TEST_WAIT_TIMEOUT, "provider and consumer markers", || {
        let p = std::fs::read_to_string(&provider_started).ok()?;
        let c = std::fs::read_to_string(&consumer_started).ok()?;
        (p.trim() == "corvid.z-provider" && c.trim() == "corvid.a-consumer").then_some(())
    });

    // Disable/remove provider -> consumer is stopped and blocked once without spamming on repeat reconcile.
    #[cfg(not(windows))]
    let reg_disabled = ExtensionRegistry::from_discovered_with_disabled(
        discover_test_plugins(&plugins_dir),
        std::collections::BTreeSet::from(["corvid.z-provider".to_owned()]),
    );
    #[cfg(windows)]
    let reg_disabled = ExtensionRegistry::from_discovered(
        discover_test_plugins(&plugins_dir)
            .into_iter()
            .filter(|p| p.manifest.id != "corvid.z-provider")
            .collect(),
    );
    let errs_once = supervisor.reconcile_with_grace(
        &reg_disabled,
        &dir.path().join("ext"),
        &HashSet::new(),
        Duration::ZERO,
    );
    assert_eq!(errs_once.len(), 1);
    assert_eq!(errs_once[0].0, "corvid.a-consumer");
    assert!(!supervisor.is_running("corvid.z-provider"));
    assert!(!supervisor.is_running("corvid.a-consumer"));

    let errs_repeat = supervisor.reconcile_with_grace(
        &reg_disabled,
        &dir.path().join("ext"),
        &HashSet::new(),
        Duration::ZERO,
    );
    assert_no_errors(errs_repeat, "disabled consumer repeat reconcile");

    // Re-enable provider -> both start again.
    let errs_re_enabled = supervisor.reconcile_with_grace(
        &reg_both,
        &dir.path().join("ext"),
        &HashSet::new(),
        Duration::ZERO,
    );
    assert_no_errors(errs_re_enabled, "re-enabled provider and consumer");
    assert!(supervisor.is_running("corvid.z-provider"));
    assert!(supervisor.is_running("corvid.a-consumer"));
    supervisor.shutdown_all();
}

#[test]
fn pane_only_plugin_is_skipped_by_background_spawn_and_started_lazily() {
    let dir = tempfile::tempdir().unwrap();
    let plugin_dir = dir.path().join("plugins").join("pane-viewer");
    std::fs::create_dir_all(&plugin_dir).unwrap();

    let marker = dir
        .path()
        .join("plugin-data")
        .join("community.pane-viewer")
        .join("started.txt");
    install_plugin_entrypoint(
        &plugin_dir,
        &TestPluginSpec::TextAndSleep {
            marker: marker.clone(),
            text: "pane-started".to_owned(),
        },
    );

    let entrypoint = entrypoint_json_snippet();
    std::fs::write(
        plugin_dir.join("plugin.json"),
        format!(
            r#"{{
                "schema_version": 1,
                "id": "community.pane-viewer",
                "name": "Pane Viewer",
                "version": "0.1.0",
                "publisher": "community",
                "trust": "user",
                "kind": ["pane"],
                "min_corvid_version": "0.14.0",
                {entrypoint},
                "permissions": ["ui.pane"],
                "contributions": {{
                    "panes": [
                        {{
                            "view_kind": "code_reader",
                            "title": "Code Reader",
                            "singleton": false
                        }}
                    ]
                }}
            }}"#
        ),
    )
    .unwrap();

    let registry =
        ExtensionRegistry::from_discovered(discover_test_plugins(&dir.path().join("plugins")));
    let ext_dir = dir.path().join("ext");
    let mut supervisor = PluginSupervisor::default();

    let errs = supervisor.spawn_background_services(&registry, &ext_dir);
    assert_no_errors(errs, "spawn_background_services for pane-only plugin");
    assert!(!supervisor.is_running("community.pane-viewer"));
    assert!(!marker.exists());

    supervisor
        .ensure_pane_plugin_running(&registry, "community.pane-viewer", &ext_dir)
        .expect("lazy spawn pane plugin");
    assert!(supervisor.is_running("community.pane-viewer"));
    let started = wait_until(TEST_WAIT_TIMEOUT, "pane plugin started marker", || {
        std::fs::read_to_string(&marker)
            .ok()
            .filter(|s| s.trim() == "pane-started")
    });
    assert_eq!(started.trim(), "pane-started");

    let reconcile_errs =
        supervisor.reconcile_with_grace(&registry, &ext_dir, &HashSet::new(), Duration::ZERO);
    assert_no_errors(
        reconcile_errs,
        "reconcile keeps unchanged pane plugin running",
    );
    assert!(supervisor.is_running("community.pane-viewer"));

    supervisor.shutdown_all();
    assert!(!supervisor.is_running("community.pane-viewer"));
}

#[cfg(windows)]
#[test]
fn windows_refuses_untrusted_user_plugin_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let plugin_dir = dir.path().join("plugins").join("untrusted");
    std::fs::create_dir_all(&plugin_dir).unwrap();
    install_plugin_entrypoint(&plugin_dir, &TestPluginSpec::EnvAndSleep);

    let entrypoint = entrypoint_json_snippet();
    std::fs::write(
        plugin_dir.join("plugin.json"),
        format!(
            r#"{{
                "schema_version": 1,
                "id": "community.untrusted",
                "name": "Untrusted",
                "version": "0.1.0",
                "publisher": "community",
                "trust": "user",
                "kind": ["background-service"],
                "min_corvid_version": "0.14.0",
                {entrypoint},
                "permissions": ["read.terminals"]
            }}"#
        ),
    )
    .unwrap();

    let registry =
        ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[dir.path().join("plugins")]));
    let mut supervisor = PluginSupervisor::default();
    let errs = supervisor.spawn_background_services(&registry, &dir.path().join("ext"));
    assert_eq!(errs.len(), 1);
    assert_eq!(errs[0].0, "community.untrusted");
    let msg = format!("{:#}", errs[0].1);
    assert!(
        msg.contains("AppContainer") || msg.contains("untrusted"),
        "expected FailClosed error, got: {msg}"
    );
    assert!(!supervisor.is_running("community.untrusted"));
}
