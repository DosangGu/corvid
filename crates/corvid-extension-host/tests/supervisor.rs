#![cfg(all(unix, feature = "plugin-runtime"))]

use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;

use corvid_extension_host::discovery::discover_in_dirs;
use corvid_extension_host::host::ExtensionRegistry;
use corvid_extension_host::manifest::PluginScope;
use corvid_extension_host::supervisor::PluginSupervisor;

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
    assert!(errs.is_empty());
    assert!(supervisor.is_running("community.dummy"));

    for _ in 0..40 {
        if marker.is_file() && std::fs::metadata(&marker).unwrap().len() > 0 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let recorded = std::fs::read_to_string(&marker).unwrap();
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
    assert!(
        supervisor
            .reconcile_with_grace(
                &reg_v1,
                &dir.path().join("ext"),
                &HashSet::new(),
                Duration::ZERO,
            )
            .is_empty()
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
    assert!(
        supervisor
            .reconcile_with_grace(
                &reg_v2,
                &dir.path().join("ext"),
                &HashSet::new(),
                Duration::ZERO,
            )
            .is_empty()
    );
    for _ in 0..40 {
        if std::fs::read_to_string(&marker).is_ok_and(|s| s.trim() == "0.2.0") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), "0.2.0");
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
    assert!(
        supervisor
            .spawn_background_services(&reg, &dir.path().join("ext"))
            .is_empty()
    );
    assert!(supervisor.is_running("community.remote"));
    assert!(!supervisor.is_running("community.local"));
    for _ in 0..40 {
        if remote_marker.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(remote_marker.exists());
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
    assert!(
        supervisor
            .reconcile_with_grace(
                &reg_v1,
                &dir.path().join("ext"),
                &HashSet::new(),
                Duration::ZERO,
            )
            .is_empty()
    );

    let mut first_pid = None;
    for _ in 0..40 {
        if let Ok(content) = std::fs::read_to_string(&marker)
            && let Some((pid_str, tag)) = content.trim().split_once('|')
            && tag == "build-1"
        {
            first_pid = pid_str.parse::<u32>().ok();
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let first_pid = first_pid.expect("initial build should write marker");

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
    assert!(
        supervisor
            .reconcile_with_grace(
                &reg_v2,
                &dir.path().join("ext"),
                &HashSet::new(),
                Duration::ZERO,
            )
            .is_empty()
    );

    let mut second_pid = None;
    for _ in 0..40 {
        if let Ok(content) = std::fs::read_to_string(&marker)
            && let Some((pid_str, tag)) = content.trim().split_once('|')
            && tag == "build-2"
        {
            second_pid = pid_str.parse::<u32>().ok();
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let second_pid = second_pid.expect("reconcile should restart with new build");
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

    let mut paused_errors = 0;
    for _ in 0..12 {
        let errs = supervisor.spawn_background_services(&reg, &dir.path().join("ext"));
        paused_errors += errs.len();
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        paused_errors, 1,
        "paused plugin should report its pause error once instead of spamming"
    );
    assert!(
        supervisor
            .spawn_background_services(&reg, &dir.path().join("ext"))
            .is_empty()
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
    assert!(
        supervisor
            .reconcile_with_grace(
                &reg_fixed,
                &dir.path().join("ext"),
                &HashSet::new(),
                Duration::ZERO,
            )
            .is_empty()
    );
    assert!(supervisor.is_running("community.crashy"));
    for _ in 0..40 {
        if marker.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), "healthy");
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
    assert!(
        supervisor
            .reconcile_with_grace(
                &reg_1,
                &dir.path().join("ext"),
                &HashSet::new(),
                Duration::ZERO,
            )
            .is_empty()
    );

    let mut first_pid = None;
    for _ in 0..40 {
        if let Ok(pid) = std::fs::read_to_string(&marker)
            .unwrap_or_default()
            .trim()
            .parse::<u32>()
        {
            first_pid = Some(pid);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let first_pid = first_pid.expect("initial plugin should write pid");

    let _ = std::fs::remove_file(&marker);
    std::fs::write(
        plugin_dir.join("plugin.json"),
        manifest_with_perms(r#"["read.hosts"]"#),
    )
    .unwrap();
    let reg_2 =
        ExtensionRegistry::from_discovered(discover_in_dirs(&[], &[dir.path().join("plugins")]));
    assert!(
        supervisor
            .reconcile_with_grace(
                &reg_2,
                &dir.path().join("ext"),
                &HashSet::new(),
                Duration::ZERO,
            )
            .is_empty()
    );

    let mut second_pid = None;
    for _ in 0..40 {
        if let Ok(pid) = std::fs::read_to_string(&marker)
            .unwrap_or_default()
            .trim()
            .parse::<u32>()
        {
            second_pid = Some(pid);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let second_pid = second_pid.expect("reconcile should restart after permission change");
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
    assert!(errs.is_empty());
    assert!(supervisor.is_running("corvid.z-provider"));
    assert!(supervisor.is_running("corvid.a-consumer"));

    let provider_started = order_log.join("corvid.z-provider").join("started.txt");
    let consumer_started = order_log.join("corvid.a-consumer").join("started.txt");
    for _ in 0..40 {
        if provider_started.exists() && consumer_started.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        std::fs::read_to_string(&provider_started).unwrap().trim(),
        "corvid.z-provider"
    );
    assert_eq!(
        std::fs::read_to_string(&consumer_started).unwrap().trim(),
        "corvid.a-consumer"
    );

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
    assert!(errs_repeat.is_empty());

    // Re-enable provider -> both start again.
    let errs_re_enabled = supervisor.reconcile_with_grace(
        &reg_both,
        &dir.path().join("ext"),
        &HashSet::new(),
        Duration::ZERO,
    );
    assert!(errs_re_enabled.is_empty());
    assert!(supervisor.is_running("corvid.z-provider"));
    assert!(supervisor.is_running("corvid.a-consumer"));
    supervisor.shutdown_all();
}
