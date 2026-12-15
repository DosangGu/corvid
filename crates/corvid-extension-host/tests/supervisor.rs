#![cfg(all(unix, feature = "plugin-runtime"))]

use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;

use corvid_extension_host::discovery::discover_in_dirs;
use corvid_extension_host::host::ExtensionRegistry;
use corvid_extension_host::manifest::PluginScope;
use corvid_extension_host::supervisor::PluginSupervisor;

const TEST_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const TEST_POLL_INTERVAL: Duration = Duration::from_millis(25);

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
    let script = plugin_dir.join("run.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\nprintf '%s|%s|%s|%s\\n' \"$CORVID_PLUGIN_ID\" \"$CORVID_PLUGIN_VERSION\" \"$CORVID_EXTENSION_RUNTIME_DIR\" \"$CORVID_HUB_RUNTIME_DIR\" > \"$CORVID_PLUGIN_DATA_DIR/env.txt\"\nsleep 30\n",
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();

    std::fs::write(
        plugin_dir.join("plugin.json"),
        r#"{
            "schema_version": 1,
            "id": "community.dummy",
            "name": "Dummy",
            "version": "0.2.0",
            "publisher": "community",
            "trust": "user",
            "kind": ["background-service"],
            "min_corvid_version": "0.13.0",
            "entrypoint": { "unix": "run.sh" },
            "permissions": ["read.terminals"]
        }"#,
    )
    .unwrap();

    let registry =
        ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[dir.path().join("plugins")]));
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
    let script = plugin_dir.join("run.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$CORVID_PLUGIN_VERSION\" > \"{}\"\nsleep 30\n",
            marker.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();

    let manifest_v1 = r#"{
        "schema_version": 1,
        "id": "community.dummy",
        "name": "Dummy",
        "version": "0.1.0",
        "publisher": "community",
        "trust": "user",
        "kind": ["background-service"],
        "min_corvid_version": "0.14.0",
        "entrypoint": { "unix": "run.sh" },
        "permissions": ["read.terminals"]
    }"#;
    std::fs::write(plugin_dir.join("plugin.json"), manifest_v1).unwrap();

    let reg_v1 =
        ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[dir.path().join("plugins")]));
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
        ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[dir.path().join("plugins")]));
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
    let make_plugin = |folder: &str, id: &str, scope_json: &str| -> PathBuf {
        let pdir = dir.path().join("plugins").join(folder);
        std::fs::create_dir_all(&pdir).unwrap();
        let marker = dir
            .path()
            .join("plugin-data")
            .join(id)
            .join(format!("{folder}.ran.txt"));
        let script = pdir.join("run.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho ok > \"{}\"\nsleep 30\n", marker.display()),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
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
                    "entrypoint": {{ "unix": "run.sh" }},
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
        ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[dir.path().join("plugins")]));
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
    let script = plugin_dir.join("run.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s|build-1\\n' \"$$\" > \"{}\"\nsleep 30\n",
            marker.display()
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();

    std::fs::write(
        plugin_dir.join("plugin.json"),
        r#"{
            "schema_version": 1,
            "id": "community.dummy",
            "name": "Dummy",
            "version": "0.1.0",
            "publisher": "community",
            "trust": "user",
            "kind": ["background-service"],
            "min_corvid_version": "0.14.0",
            "entrypoint": { "unix": "run.sh" },
            "permissions": ["read.terminals"]
        }"#,
    )
    .unwrap();

    let reg_v1 =
        ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[dir.path().join("plugins")]));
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
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s|build-2\\n' \"$$\" > \"{}\"\nsleep 30\n",
            marker.display()
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();

    let reg_v2 =
        ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[dir.path().join("plugins")]));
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
    let script = plugin_dir.join("run.sh");
    std::fs::write(&script, "#!/bin/sh\nexit 1\n").unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();

    std::fs::write(
        plugin_dir.join("plugin.json"),
        r#"{
            "schema_version": 1,
            "id": "community.crashy",
            "name": "Crashy",
            "version": "0.1.0",
            "publisher": "community",
            "trust": "user",
            "kind": ["background-service"],
            "min_corvid_version": "0.14.0",
            "entrypoint": { "unix": "run.sh" },
            "permissions": ["read.terminals"]
        }"#,
    )
    .unwrap();

    let reg =
        ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[dir.path().join("plugins")]));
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
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho healthy > \"{}\"\nsleep 30\n",
            marker.display()
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();

    let reg_fixed =
        ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[dir.path().join("plugins")]));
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
    let script = plugin_dir.join("run.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\necho \"$$\" > \"{}\"\nsleep 30\n",
            marker.display()
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();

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
                "entrypoint": {{ "unix": "run.sh" }},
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
        ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[dir.path().join("plugins")]));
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
        ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[dir.path().join("plugins")]));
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

    let make_plugin = |folder: &str, id: &str, extra_json: &str| {
        let pdir = plugins_dir.join(folder);
        std::fs::create_dir_all(&pdir).unwrap();
        let script = pdir.join("run.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\necho \"{id}\" > \"{}/{id}/started.txt\"\nsleep 30\n",
                order_log.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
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
                    "entrypoint": {{ "unix": "run.sh" }},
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

    let reg_both = ExtensionRegistry::from_discovered(discover_in_dirs(
        &[],
        std::slice::from_ref(&plugins_dir),
    ));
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

    // Disable provider -> consumer is stopped and blocked once without spamming on repeat reconcile.
    let reg_disabled = ExtensionRegistry::from_discovered_with_disabled(
        discover_in_dirs(&[], std::slice::from_ref(&plugins_dir)),
        BTreeSet::from(["corvid.z-provider".to_owned()]),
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
