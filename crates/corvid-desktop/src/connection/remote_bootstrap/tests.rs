use super::*;

#[test]
fn compares_release_precedence_without_downgrading() {
    let current = env!("CARGO_PKG_VERSION");
    assert!(bundled_is_newer("0.1.2").unwrap());
    assert!(!bundled_is_newer(current).unwrap());
    assert!(!bundled_is_newer(&format!("{current}+repacked")).unwrap());
    assert!(!bundled_is_newer("999.0.0").unwrap());
    assert!(bundled_is_newer("not-a-version").is_err());
}

#[test]
fn reconnect_rediscovers_daemon_only_for_missing_or_explicit_recoverable_faults() {
    let relay_unavailable: anyhow::Error =
        ProtocolFault::new("RelayUnavailable", "missing relay").into();
    assert!(should_rediscover_daemon(&relay_unavailable, false));
    assert!(should_rediscover_daemon(&relay_unavailable, true));

    let daemon_unavailable: anyhow::Error =
        ProtocolFault::new("DaemonUnavailable", "daemon stopped").into();
    assert!(!should_rediscover_daemon(&daemon_unavailable, false));
    assert!(should_rediscover_daemon(&daemon_unavailable, true));

    let upgrade_required: anyhow::Error =
        ProtocolFault::new("UpgradeRequired", "daemon too old").into();
    assert!(!should_rediscover_daemon(&upgrade_required, false));
    assert!(should_rediscover_daemon(&upgrade_required, true));

    for code in ["Offline", "AuthenticationRequired", "HostKeyRequired"] {
        let fault: anyhow::Error = ProtocolFault::new(code, "failed").into();
        assert!(!should_rediscover_daemon(&fault, false));
        assert!(!should_rediscover_daemon(&fault, true));
    }

    let client_too_old: anyhow::Error =
        ProtocolFault::client_upgrade_required(Some("0.20.0"), "0.20.0").into();
    assert!(!should_rediscover_daemon(&client_too_old, true));
}

#[test]
fn cached_daemon_reflects_configured_ssh_alias() {
    use corvid_client::SshAlias;

    let alias = SshAlias::new("work-box".into()).unwrap();
    assert_eq!(cached_daemon(&RemoteHost::Ssh(alias.clone())), None);

    let cached = alias.with_daemon(HostPlatform::Linux, DaemonInstallation::Managed);
    assert_eq!(
        cached_daemon(&RemoteHost::Ssh(cached)),
        Some((HostPlatform::Linux, DaemonInstallation::Managed))
    );
}

// The fixture supplies an isolated managed installation, real daemon/relay, and
// a local SSH command shim. It records upgrade dispatch instead of replacing
// the daemon; daemon handoff itself is covered by the runtime lifecycle tests.
#[cfg(target_os = "linux")]
#[compio::test]
#[ignore = "run with tests/platform/linux/test_remote_update.py"]
async fn connected_managed_installations_offer_updates() -> Result<()> {
    use corvid_async::mpsc;
    use corvid_client::SshAlias;

    let root = std::path::PathBuf::from(std::env::var("CORVID_REMOTE_UPDATE_FIXTURE")?);
    let version = root.join("installed-version");
    let queried = root.join("version-queried");
    let upgraded = root.join("upgraded.json");
    let host = RemoteHost::Ssh(SshAlias::new("corvid-update-test".into())?);
    let connect = |explicit, expected: Option<String>, decision| {
        let host = host.clone();
        async move {
            let (sender, mut receiver) = mpsc::unbounded_channel();
            let prompts = Prompts(sender);
            let connection = super::connect(host, explicit, expected.as_deref(), &prompts, |_| {});
            corvid_async::pin!(connection);
            let mut messages = Vec::new();
            loop {
                corvid_async::select! {
                    result = &mut connection => return (result, messages),
                    Some(prompt) = receiver.recv() => {
                        messages.push((prompt.action, prompt.message));
                        let _ = prompt.decision.send(decision);
                    }
                }
            }
        }
    };

    let upgrade = |connected_host: RemoteHost, host_id: String, decision| async move {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let prompts = Prompts(sender);
        let operation = super::upgrade_connected(&connected_host, &host_id, None, &prompts, |_| {});
        corvid_async::pin!(operation);
        let mut messages = Vec::new();
        loop {
            corvid_async::select! {
                result = &mut operation => return (result, messages),
                Some(prompt) = receiver.recv() => {
                    messages.push((prompt.action, prompt.message));
                    let _ = prompt.decision.send(decision);
                }
            }
        }
    };

    std::fs::write(&version, "0.1.2")?;
    let (result, messages) = connect(true, None, false).await;
    let (managed_host, link) = result?;
    let host_id = link.session().host_id.clone();
    assert!(messages.is_empty());
    assert!(!queried.exists());
    assert!(!upgraded.exists());
    drop(link);

    // Reconnects and PATH installations must not prompt or inspect the version on connect.
    let (result, messages) = connect(false, Some(host_id.clone()), true).await;
    result?;
    assert!(messages.is_empty());
    assert!(!queried.exists());

    // Connecting with a cached daemon skips platform/daemon probes and emits no probe progress.
    let (sender, _) = mpsc::unbounded_channel();
    let prompts = Prompts(sender);
    let progress = std::cell::RefCell::new(Vec::new());
    let (_, link) = super::connect(
        managed_host.clone(),
        false,
        Some(host_id.as_str()),
        &prompts,
        |msg| progress.borrow_mut().push(msg.to_owned()),
    )
    .await?;
    assert!(progress.borrow().is_empty());
    drop(link);

    // Verify the saved host before querying or changing an installation.
    let (result, messages) = connect(true, Some(Uuid::new_v4().to_string()), true).await;
    assert!(has_fault(
        &result.err().context("accepted a different host")?,
        "HostMismatch"
    ));
    assert!(messages.is_empty());
    assert!(!queried.exists());

    // Explicit selective upgrade prompts and respects cancellation.
    let (result, messages) = upgrade(managed_host.clone(), host_id.clone(), false).await;
    assert!(result.is_err());
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].0, Some("Upgrade"));
    assert!(messages[0].1.contains("0.1.2 →"));
    assert!(queried.exists());
    assert!(!upgraded.exists());

    // Standalone corvidd on PATH offers manual instructions on explicit upgrade without querying.
    std::fs::write(root.join("path-installation"), "")?;
    std::fs::remove_file(&queried)?;
    let (result, messages) = connect(true, Some(host_id.clone()), true).await;
    let (path_host, link) = result?;
    assert!(messages.is_empty());
    drop(link);
    let (result, messages) = upgrade(path_host, host_id.clone(), true).await;
    assert!(!result?);
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].0, None);
    assert!(!queried.exists());
    assert!(!upgraded.exists());
    std::fs::remove_file(root.join("path-installation"))?;

    // CLI-only corvid on PATH connects as PathCli and can upgrade into daemon-bin.
    std::fs::write(root.join("path-cli-installation"), "")?;
    let (result, messages) = connect(true, Some(host_id.clone()), true).await;
    let (path_cli_host, link) = result?;
    assert!(messages.is_empty());
    drop(link);
    let (result, messages) = upgrade(path_cli_host, host_id.clone(), true).await;
    assert!(result?);
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].0, Some("Upgrade"));
    std::fs::remove_file(&upgraded)?;
    std::fs::remove_file(root.join("path-cli-installation"))?;
    std::fs::write(&version, "0.1.2")?;

    for installed in [env!("CARGO_PKG_VERSION"), "999.0.0"] {
        std::fs::write(&version, installed)?;
        let (result, messages) = upgrade(managed_host.clone(), host_id.clone(), true).await;
        assert!(!result?);
        assert!(messages.is_empty());
        assert!(!upgraded.exists());
    }

    // A failed check or bundle validation reports the problem and does not dispatch an upgrade.
    std::fs::write(&version, "invalid")?;
    let (result, _) = upgrade(managed_host.clone(), host_id.clone(), true).await;
    assert!(result.is_err());
    assert!(!upgraded.exists());

    std::fs::write(&version, "0.1.2")?;
    let bundle = root.join("bundle-file");
    let bundle = std::path::PathBuf::from(std::fs::read_to_string(bundle)?);
    let original = std::fs::read(&bundle)?;
    std::fs::write(&bundle, "invalid bundle")?;
    let (result, _) = upgrade(managed_host.clone(), host_id.clone(), true).await;
    assert!(result.is_err());
    assert!(!upgraded.exists());
    std::fs::write(&bundle, original)?;

    let (result, messages) = upgrade(managed_host, host_id.clone(), true).await;
    assert!(result?);
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].0, Some("Upgrade"));
    let dispatch: serde_json::Value = serde_json::from_slice(&std::fs::read(upgraded)?)?;
    assert_eq!(dispatch["target_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(dispatch["previous_version"], "0.1.2");
    assert_eq!(dispatch["expected_host"], host_id);
    assert_eq!(dispatch["verified_payload"], true);
    Ok(())
}

fn build_synthetic_plugin_tar_gz(
    manifest_bytes: &[u8],
    bin_name: &str,
    bin_bytes: &[u8],
) -> Result<Vec<u8>> {
    let mut tar_buf = Vec::new();
    let gz = flate2::write::GzEncoder::new(&mut tar_buf, flate2::Compression::default());
    let mut tar = tar::Builder::new(gz);
    let mut h1 = tar::Header::new_gnu();
    h1.set_size(manifest_bytes.len() as u64);
    h1.set_mode(0o644);
    h1.set_cksum();
    tar.append_data(&mut h1, "plugin.json", manifest_bytes)?;

    let mut h2 = tar::Header::new_gnu();
    h2.set_size(bin_bytes.len() as u64);
    h2.set_mode(0o755);
    h2.set_cksum();
    tar.append_data(&mut h2, bin_name, bin_bytes)?;
    tar.into_inner()?.finish()?;
    Ok(tar_buf)
}

#[test]
fn remote_plugin_cache_writes_verifies_and_installs_archives() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let cache_dir = temp.path().join("plugin-cache");
    let (target, bin_name) = if cfg!(windows) {
        ("x86_64-pc-windows-msvc", "corvid-ai-agents.exe")
    } else {
        ("x86_64-unknown-linux-musl", "corvid-ai-agents")
    };

    // Cache miss returns Ok(None) cleanly.
    assert!(
        read_cached_remote_plugin(&cache_dir, "corvid.ai-agents", "0.1.0", target, None)?.is_none()
    );

    let manifest_bytes = br#"{
  "schema_version": 1,
  "id": "corvid.ai-agents",
  "name": "AI Agents",
  "version": "0.1.0",
  "publisher": "corvid",
  "kind": ["background-service"],
  "scope": ["local", "remote"],
  "min_corvid_version": "0.18.0",
  "entrypoint": {
    "unix": "corvid-ai-agents",
    "windows": "corvid-ai-agents.exe",
    "args": []
  },
  "provides": ["ai.agents.v1", "ai.sessions.v1"],
  "permissions": ["read.hosts", "read.terminals", "read.user_vars", "storage.private"]
}"#;
    let tar_buf = build_synthetic_plugin_tar_gz(
        manifest_bytes,
        bin_name,
        b"#!/bin/sh\necho corvid-ai-agents\n",
    )?;
    let sha256 = hex::encode(Sha256::digest(&tar_buf));

    let cached_path = write_cached_remote_plugin(
        &cache_dir,
        "corvid.ai-agents",
        "0.1.0",
        target,
        &sha256,
        &tar_buf,
    )?;
    assert!(cached_path.is_file());

    let bundle = read_cached_remote_plugin(
        &cache_dir,
        "corvid.ai-agents",
        "0.1.0",
        target,
        Some(&sha256),
    )?
    .expect("cached plugin bundle should be returned");
    assert_eq!(bundle.id, "corvid.ai-agents");
    assert_eq!(bundle.archive, tar_buf);
    assert_eq!(bundle.sha256, sha256);

    // Installing via install_verified_archive makes the plugin discoverable for PluginScope::Remote.
    let remote_plugins_dir = temp.path().join("remote-plugins");
    let record = corvid_extension_host::install_verified_archive(
        &bundle.archive,
        &bundle.sha256,
        &[],
        &remote_plugins_dir,
        Some("corvid.ai-agents"),
    )?;
    assert_eq!(record.id, "corvid.ai-agents");
    let registry = corvid_extension_host::ExtensionRegistry::discover_in_dirs_for_scope(
        &[],
        std::slice::from_ref(&remote_plugins_dir),
        Some(&remote_plugins_dir),
        corvid_extension_host::PluginScope::Remote,
    );
    assert!(
        registry
            .plugins()
            .iter()
            .any(|plugin| plugin.manifest.id == "corvid.ai-agents")
    );

    // Path traversal segments must be rejected.
    assert!(
        write_cached_remote_plugin(
            &cache_dir,
            "corvid.ai-agents",
            "../escape",
            target,
            &sha256,
            &tar_buf,
        )
        .is_err()
    );

    // Tampered cached payload must fail SHA-256 verification.
    std::fs::write(&cached_path, b"corrupted archive bytes")?;
    assert!(
        read_cached_remote_plugin(
            &cache_dir,
            "corvid.ai-agents",
            "0.1.0",
            target,
            Some(&sha256),
        )
        .is_err()
    );

    Ok(())
}

#[test]
fn remote_code_guide_archive_installs_and_discovers_with_implied_permissions() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let cache_dir = temp.path().join("plugin-cache");
    let (target, bin_name) = if cfg!(windows) {
        ("x86_64-pc-windows-msvc", "corvid-code-guide.exe")
    } else {
        ("x86_64-unknown-linux-musl", "corvid-code-guide")
    };

    let manifest_bytes = br#"{
  "schema_version": 1,
  "id": "corvid.code-guide",
  "name": "Code Guide",
  "version": "0.1.0",
  "publisher": "corvid",
  "kind": ["background-service"],
  "scope": ["local", "remote"],
  "min_corvid_version": "0.24.0",
  "entrypoint": {
    "unix": "corvid-code-guide",
    "windows": "corvid-code-guide.exe",
    "args": []
  },
  "provides": ["code.guide.v1"],
  "permissions": ["read.workspace_files", "read.terminals", "storage.private"],
  "contributions": {
    "companion_panes": [
      {
        "plugin_id": "corvid.code-reader",
        "view_kind": "code_reader"
      }
    ]
  }
}"#;
    let tar_buf = build_synthetic_plugin_tar_gz(
        manifest_bytes,
        bin_name,
        b"#!/bin/sh\necho corvid-code-guide\n",
    )?;
    let sha256 = hex::encode(Sha256::digest(&tar_buf));

    write_cached_remote_plugin(
        &cache_dir,
        "corvid.code-guide",
        "0.1.0",
        target,
        &sha256,
        &tar_buf,
    )?;

    let bundle = read_cached_remote_plugin(&cache_dir, "corvid.code-guide", "0.1.0", target, None)?
        .expect("cached code-guide bundle should be returned");
    assert_eq!(bundle.id, "corvid.code-guide");

    let remote_plugins_dir = temp.path().join("remote-plugins");
    let record = corvid_extension_host::install_verified_archive(
        &bundle.archive,
        &bundle.sha256,
        &[],
        &remote_plugins_dir,
        Some("corvid.code-guide"),
    )?;
    assert_eq!(record.id, "corvid.code-guide");

    let registry = corvid_extension_host::ExtensionRegistry::discover_in_dirs_for_scope(
        &[],
        std::slice::from_ref(&remote_plugins_dir),
        Some(&remote_plugins_dir),
        corvid_extension_host::PluginScope::Remote,
    );
    let guide = registry
        .plugins()
        .iter()
        .find(|plugin| plugin.manifest.id == "corvid.code-guide")
        .expect("corvid.code-guide should be discovered in remote scope");
    assert!(
        guide
            .manifest
            .permissions
            .contains(&corvid_extension_host::PluginPermission::ServiceProvide)
    );
    assert!(
        guide
            .manifest
            .permissions
            .contains(&corvid_extension_host::PluginPermission::UiPane)
    );
    assert!(
        guide
            .manifest
            .contributions
            .companion_panes
            .iter()
            .any(|c| c.plugin_id == "corvid.code-reader" && c.view_kind == "code_reader")
    );

    Ok(())
}
