use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use corvid_client::{DaemonInstallation, HostPlatform, InteractiveConnection, RemoteHost};
use corvid_extension_host::{
    MAX_PLUGIN_ARCHIVE_BYTES, PluginInstallSource, PluginScope, PluginStoreState, RegistryIndex,
    discover_in_dirs, download_and_verify_catalog_release, download_and_verify_release,
    fetch_registry, primary_user_plugins_dir, sha256_hex, validate_sha256_hex,
};
use corvid_protocol::{
    CompatibilityStatus, MIN_COMPATIBLE_DAEMON_VERSION, ProtocolFault, evaluate_compatibility,
};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;
use uuid::Uuid;

use crate::connection::daemon_prompt::{
    Operation, Prompts, client_too_old, has_fault, needs_upgrade,
};
use crate::error_format::format_desktop_error;

const MAX_BINARY: u64 = 32 * 1024 * 1024;
const MAX_MANIFEST: u64 = 16 * 1024;
const MAX_REMOTE_PLUGIN_BUNDLES: usize = 16;

#[cfg(test)]
mod tests;

pub async fn connect(
    host: RemoteHost,
    explicit: bool,
    expected_host: Option<&str>,
    prompts: &Prompts,
    progress: impl Fn(&str),
) -> Result<(RemoteHost, InteractiveConnection)> {
    let (host, link) = connect_daemon(host, explicit, expected_host, prompts, &progress).await?;
    verify_host(link.session().host_id.as_str(), expected_host)?;
    let host_id = link.session().host_id.clone();
    match evaluate_compatibility(
        env!("CARGO_PKG_VERSION"),
        MIN_COMPATIBLE_DAEMON_VERSION,
        link.session(),
    ) {
        CompatibilityStatus::CompatibleCurrent
        | CompatibilityStatus::CompatibleUpgradeAvailable { .. } => Ok((host, link)),
        CompatibilityStatus::IncompatibleDaemonTooOld {
            running_version,
            min_compatible_version,
        } => {
            let running = running_version.as_deref().unwrap_or("unknown");
            if !explicit {
                return Err(ProtocolFault::new(
                    "UpgradeRequired",
                    &format!(
                        "remote Corvid daemon ({running}) is below the minimum compatible version ({min_compatible_version})"
                    ),
                )
                .into());
            }
            let Some(platform) = upgradable_platform(&host) else {
                prompts
                    .manual_upgrade(
                        host.name(),
                        &format!(
                            "The running Corvid daemon ({running}) is incompatible with this Desktop build (minimum: {min_compatible_version}). This daemon is externally managed on the remote host; update it using its existing installation method, then reconnect."
                        ),
                    )
                    .await;
                return Err(ProtocolFault::new(
                    "UpgradeRequired",
                    "incompatible remote daemon requires manual upgrade",
                )
                .into());
            };
            let running_version = link.session().daemon_version.as_deref();
            let upgrade = match available_upgrade(&host, platform, &host_id, running_version).await
            {
                Ok(Some(upgrade)) => upgrade,
                Ok(None) => {
                    prompts
                        .manual_upgrade(
                            host.name(),
                            &format!(
                                "The running Corvid daemon ({running}) is incompatible with this Desktop build (minimum: {min_compatible_version}) and no compatible managed upgrade is available. Update the remote daemon manually and reconnect."
                            ),
                        )
                        .await;
                    return Err(ProtocolFault::new(
                        "UpgradeRequired",
                        "no compatible remote daemon upgrade available",
                    )
                    .into());
                }
                Err(error) => {
                    prompts
                        .manual_upgrade(host.name(), &format_desktop_error(&error))
                        .await;
                    return Err(error);
                }
            };
            prompts
                .confirm(Operation::Upgrade, host.name(), &upgrade_detail(&upgrade))
                .await?;
            drop(link);
            apply_upgrade(&host, platform, &upgrade, &progress).await?;
            let host = host.with_daemon(platform, DaemonInstallation::Managed);
            let link = host.interactive(Vec::new()).await?;
            verify_host(link.session().host_id.as_str(), Some(&host_id))?;
            Ok((host, link))
        }
        CompatibilityStatus::IncompatibleClientTooOld {
            client_version,
            daemon_version,
            min_compatible_version,
        } => {
            let daemon = daemon_version.as_deref().unwrap_or("newer");
            let detail = format!(
                "The remote Corvid daemon ({daemon}) requires client version {min_compatible_version} or newer (current Desktop: {client_version}). Upgrade Corvid Desktop."
            );
            if explicit {
                prompts.client_upgrade_required(host.name(), &detail).await;
            }
            Err(ProtocolFault::client_upgrade_required(
                daemon_version.as_deref(),
                &min_compatible_version,
            )
            .into())
        }
    }
}

pub async fn upgrade_connected(
    host: &RemoteHost,
    host_id: &str,
    running_version: Option<&str>,
    prompts: &Prompts,
    progress: impl Fn(&str),
) -> Result<bool> {
    let Some(platform) = upgradable_platform(host) else {
        prompts
            .manual_upgrade(
                host.name(),
                "This Corvid daemon is externally managed on the remote host. Update it using its existing installation method, then reconnect.",
            )
            .await;
        return Ok(false);
    };
    progress("Checking the remote Corvid version…");
    let Some(upgrade) = available_upgrade(host, platform, host_id, running_version).await? else {
        return Ok(false);
    };
    prompts
        .confirm(Operation::Upgrade, host.name(), &upgrade_detail(&upgrade))
        .await?;
    apply_upgrade(host, platform, &upgrade, &progress).await?;
    Ok(true)
}

fn cached_daemon(host: &RemoteHost) -> Option<(HostPlatform, DaemonInstallation)> {
    match host {
        RemoteHost::Ssh(alias) => alias.daemon(),
        RemoteHost::Wsl(distribution) => distribution
            .daemon()
            .map(|daemon| (HostPlatform::Linux, daemon)),
    }
}

fn should_rediscover_daemon(error: &anyhow::Error, explicit: bool) -> bool {
    has_fault(error, "RelayUnavailable")
        || (explicit && (has_fault(error, "DaemonUnavailable") || needs_upgrade(error)))
}

async fn connect_daemon(
    host: RemoteHost,
    explicit: bool,
    expected_host: Option<&str>,
    prompts: &Prompts,
    progress: impl Fn(&str),
) -> Result<(RemoteHost, InteractiveConnection)> {
    // Rely on version compatibility (evaluate_compatibility) instead of Hello.required_capabilities
    // so older compatible daemons complete the handshake and optional features stay negotiated.
    if cached_daemon(&host).is_some() {
        match host.interactive(Vec::new()).await {
            Ok(link) => return Ok((host, link)),
            Err(error) => {
                if client_too_old(&error) {
                    if explicit {
                        prompts
                            .client_upgrade_required(host.name(), &format_desktop_error(&error))
                            .await;
                    }
                    return Err(error);
                }
                if !should_rediscover_daemon(&error, explicit) {
                    return Err(error);
                }
            }
        }
    }

    progress("Checking the execution host…");
    let platform = host.probe_platform().await?;
    progress("Checking the remote Corvid installation…");
    let Some(daemon) = host.probe_daemon(platform).await? else {
        if !explicit {
            return Err(ProtocolFault::new(
                "RelayUnavailable",
                "Corvid is not installed on the remote host",
            )
            .into());
        }
        ensure!(
            expected_host.is_none(),
            "Corvid is missing on a previously configured host. Verify the connection before reinstalling"
        );
        return install_and_connect(host, platform, prompts, &progress).await;
    };

    let mut host = host.with_daemon(platform, daemon);
    let connection_error = match host.interactive(Vec::new()).await {
        Ok(link) => return Ok((host, link)),
        Err(error) => error,
    };
    if client_too_old(&connection_error) {
        if explicit {
            prompts
                .client_upgrade_required(host.name(), &format_desktop_error(&connection_error))
                .await;
        }
        return Err(connection_error);
    }
    if !explicit
        || (!needs_upgrade(&connection_error) && !has_fault(&connection_error, "DaemonUnavailable"))
    {
        return Err(connection_error);
    }

    let stopped = has_fault(&connection_error, "DaemonUnavailable");
    let offered_upgrade = if stopped && daemon == DaemonInstallation::Managed {
        prepare_upgrade(&host, platform, daemon, expected_host)
            .await
            .ok()
    } else {
        None
    };
    let upgrade = match offered_upgrade {
        Some(upgrade) => upgrade,
        None => {
            let error = if stopped {
                progress("Starting the Corvid daemon…");
                match host.ensure_daemon(platform, daemon).await {
                    Ok(()) => match host.interactive(Vec::new()).await {
                        Ok(link) => return Ok((host, link)),
                        Err(error) => error,
                    },
                    Err(error)
                        if daemon == DaemonInstallation::PathCli
                            && expected_host.is_none()
                            && has_fault(&error, "DaemonMissing") =>
                    {
                        return install_and_connect(host, platform, prompts, &progress).await;
                    }
                    Err(error) => error,
                }
            } else {
                connection_error
            };
            if client_too_old(&error) {
                prompts
                    .client_upgrade_required(host.name(), &format_desktop_error(&error))
                    .await;
                return Err(error);
            }
            if !needs_upgrade(&error) {
                return Err(error);
            }
            match prepare_upgrade(&host, platform, daemon, expected_host).await {
                Ok(upgrade) => upgrade,
                Err(error) => {
                    prompts
                        .manual_upgrade(host.name(), &format_desktop_error(&error))
                        .await;
                    return Err(error);
                }
            }
        }
    };
    prompts
        .confirm(Operation::Upgrade, host.name(), &upgrade_detail(&upgrade))
        .await?;
    apply_upgrade(&host, platform, &upgrade, &progress).await?;
    host = host.with_daemon(platform, DaemonInstallation::Managed);
    let link = host.interactive(Vec::new()).await?;
    Ok((host, link))
}

async fn install_and_connect(
    host: RemoteHost,
    platform: HostPlatform,
    prompts: &Prompts,
    progress: impl Fn(&str),
) -> Result<(RemoteHost, InteractiveConnection)> {
    let (binary, sha256) = read_bundle(&host, platform).await?;
    prompts
        .confirm(
            Operation::Install,
            host.name(),
            "Install and start Corvid on this host.",
        )
        .await?;
    progress("Installing Corvid on the execution host…");
    host.install_daemon(platform, env!("CARGO_PKG_VERSION"), &binary, &sha256)
        .await?;
    let host = host.with_daemon(platform, DaemonInstallation::Managed);
    progress("Starting the Corvid daemon…");
    host.ensure_daemon(platform, DaemonInstallation::Managed)
        .await?;
    sync_remote_plugins(&host, platform, DaemonInstallation::Managed, &progress).await;
    let link = host.interactive(Vec::new()).await?;
    Ok((host, link))
}

async fn apply_upgrade(
    host: &RemoteHost,
    platform: HostPlatform,
    upgrade: &Upgrade,
    progress: impl Fn(&str),
) -> Result<()> {
    progress("Upgrading the Corvid daemon on the execution host…");
    host.upgrade_managed_daemon(
        platform,
        env!("CARGO_PKG_VERSION"),
        &upgrade.binary,
        &upgrade.sha256,
        &upgrade.installed,
        upgrade.expected_host,
    )
    .await?;
    sync_remote_plugins(host, platform, DaemonInstallation::Managed, &progress).await;
    progress("Connecting to Corvid…");
    Ok(())
}

async fn sync_remote_plugins(
    host: &RemoteHost,
    platform: HostPlatform,
    daemon: DaemonInstallation,
    progress: &impl Fn(&str),
) {
    let target = match host.probe_daemon_target(platform).await {
        Ok(target) => target.to_owned(),
        Err(error) => {
            eprintln!("corvid-desktop: skipping remote plugin sync: {error:#}");
            return;
        }
    };
    let bundles = match corvid_async::task::spawn_blocking(move || {
        resolve_remote_plugin_bundles_for_host(&target)
    })
    .await
    {
        Ok(Ok(bundles)) => bundles,
        Ok(Err(error)) => {
            eprintln!("corvid-desktop: skipping remote plugin sync: {error:#}");
            return;
        }
        Err(error) => {
            eprintln!("corvid-desktop: skipping remote plugin sync: {error:#}");
            return;
        }
    };
    if bundles.is_empty() {
        return;
    }
    progress("Syncing remote plugins to the execution host…");
    for bundle in bundles {
        if let Err(error) = host
            .run_plugin_command(
                platform,
                daemon,
                &[
                    "install-stdin",
                    "--sha256",
                    &bundle.sha256,
                    "--id",
                    &bundle.id,
                    "--json",
                ],
                Some(&bundle.archive),
            )
            .await
        {
            eprintln!(
                "corvid-desktop: failed to sync remote plugin '{}' to {}: {error:#}",
                bundle.id,
                host.name()
            );
        }
    }
}

fn daemon_installation(host: &RemoteHost) -> Option<(HostPlatform, DaemonInstallation)> {
    match host {
        RemoteHost::Ssh(alias) => alias.daemon(),
        RemoteHost::Wsl(distribution) => distribution
            .daemon()
            .map(|daemon| (HostPlatform::Linux, daemon)),
    }
}

fn upgradable_platform(host: &RemoteHost) -> Option<HostPlatform> {
    daemon_installation(host).and_then(|(platform, daemon)| {
        matches!(
            daemon,
            DaemonInstallation::Managed | DaemonInstallation::PathCli
        )
        .then_some(platform)
    })
}

fn verify_host(actual: &str, expected: Option<&str>) -> Result<()> {
    ensure!(
        expected.is_none_or(|expected| expected == actual),
        ProtocolFault::new(
            "HostMismatch",
            "the connection points to a different Corvid host"
        )
    );
    Ok(())
}

fn upgrade_detail(upgrade: &Upgrade) -> String {
    format!(
        "Corvid {} → {}\n\nTerminals keep running.\nClients reconnect after the upgrade.",
        upgrade.installed,
        env!("CARGO_PKG_VERSION"),
    )
}

struct Upgrade {
    installed: String,
    binary: Vec<u8>,
    sha256: String,
    expected_host: Option<Uuid>,
}

async fn available_upgrade(
    host: &RemoteHost,
    platform: HostPlatform,
    host_id: &str,
    running_version: Option<&str>,
) -> Result<Option<Upgrade>> {
    let daemon = daemon_installation(host)
        .map(|(_, daemon)| daemon)
        .unwrap_or(DaemonInstallation::Managed);
    let installed = match daemon {
        DaemonInstallation::Managed => {
            let on_disk = host
                .daemon_version(platform, DaemonInstallation::Managed)
                .await?;
            if bundled_is_newer(&on_disk)? {
                on_disk
            } else if let Some(running) =
                running_version.filter(|r| bundled_is_newer(r).unwrap_or(false))
            {
                running.to_owned()
            } else {
                return Ok(None);
            }
        }
        DaemonInstallation::PathCli => {
            let installed = match running_version {
                Some(running) => running.to_owned(),
                None => {
                    host.daemon_version(platform, DaemonInstallation::PathCli)
                        .await?
                }
            };
            if !bundled_is_newer(&installed)? {
                return Ok(None);
            }
            installed
        }
        DaemonInstallation::Path => return Ok(None),
    };
    load_upgrade(host, platform, installed, Some(host_id))
        .await
        .map(Some)
}

fn bundled_is_newer(installed: &str) -> Result<bool> {
    let current =
        Version::parse(installed).context("Could not verify the installed Corvid version")?;
    let bundled = Version::parse(env!("CARGO_PKG_VERSION"))?;
    Ok(current.cmp_precedence(&bundled).is_lt())
}

async fn prepare_upgrade(
    host: &RemoteHost,
    platform: HostPlatform,
    daemon: DaemonInstallation,
    expected_host: Option<&str>,
) -> Result<Upgrade> {
    ensure!(
        matches!(
            daemon,
            DaemonInstallation::Managed | DaemonInstallation::PathCli
        ),
        "This Corvid daemon is externally managed on the remote host. Update it using its existing installation method, then reconnect."
    );
    let installed = host.daemon_version(platform, daemon).await?;
    ensure!(
        bundled_is_newer(&installed)?,
        "The execution host has Corvid {installed} and this Desktop build is {}. Use a compatible Desktop build or update the execution host manually.",
        env!("CARGO_PKG_VERSION"),
    );
    load_upgrade(host, platform, installed, expected_host).await
}

async fn load_upgrade(
    host: &RemoteHost,
    platform: HostPlatform,
    installed: String,
    expected_host: Option<&str>,
) -> Result<Upgrade> {
    let (binary, sha256) = read_bundle(host, platform).await?;
    Ok(Upgrade {
        installed,
        binary,
        sha256,
        expected_host: expected_host.map(Uuid::parse_str).transpose()?,
    })
}

#[derive(Deserialize)]
struct Manifest {
    schema_version: u32,
    target: String,
    version: String,
    size: u64,
    sha256: String,
}

pub(crate) async fn read_bundle(
    host: &RemoteHost,
    platform: HostPlatform,
) -> Result<(Vec<u8>, String)> {
    let target = host.probe_daemon_target(platform).await?;
    let binary_name = match platform {
        HostPlatform::Windows => "corvid.exe",
        HostPlatform::Linux | HostPlatform::Macos => "corvid",
    };
    let exe = std::env::current_exe()?;
    let directory = corvid_update::layout::for_executable(&exe)?.remote_runtime(target);
    let missing_msg = format!(
        "The {target} daemon bundle is unavailable. Extract the matching daemon bundle beside Corvid Desktop"
    );
    read_verified_bundle_file(
        &directory,
        "manifest.json",
        binary_name,
        target,
        &missing_msg,
    )
}

pub(crate) struct VerifiedRemotePluginBundle {
    pub(crate) id: String,
    pub(crate) archive: Vec<u8>,
    pub(crate) sha256: String,
}

fn valid_cache_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment.len() <= 128
        && !segment.starts_with('.')
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'))
}

pub(crate) fn default_remote_plugin_cache_dir() -> Result<PathBuf> {
    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA")
            .or_else(|| std::env::var_os("APPDATA"))
            .filter(|v| !v.is_empty())
            .context("LOCALAPPDATA and APPDATA are not set")?;
        Ok(PathBuf::from(base).join("corvid").join("plugin-cache"))
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .context("HOME is not set")?;
        Ok(PathBuf::from(home)
            .join("Library")
            .join("Caches")
            .join("corvid")
            .join("plugin-cache"))
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
            return Ok(PathBuf::from(xdg).join("corvid").join("plugin-cache"));
        }
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .context("HOME is not set")?;
        Ok(PathBuf::from(home)
            .join(".cache")
            .join("corvid")
            .join("plugin-cache"))
    }
}

fn cache_entry_dir(
    cache_dir: &Path,
    plugin_id: &str,
    version: &str,
    target: &str,
) -> Result<PathBuf> {
    ensure!(
        corvid_protocol::valid_plugin_id(plugin_id),
        "invalid cached plugin id '{plugin_id}'"
    );
    ensure!(
        valid_cache_segment(version),
        "invalid cached plugin version '{version}'"
    );
    ensure!(
        valid_cache_segment(target),
        "invalid cached plugin target '{target}'"
    );
    Ok(cache_dir.join(plugin_id).join(version).join(target))
}

fn read_verified_cache_file(
    path: &Path,
    plugin_id: &str,
    expected_sha256: &str,
) -> Result<VerifiedRemotePluginBundle> {
    let max_archive = MAX_PLUGIN_ARCHIVE_BYTES as u64;
    let file = File::open(path)
        .with_context(|| format!("opening cached plugin archive '{}'", path.display()))?;
    let mut archive = Vec::new();
    file.take(max_archive + 1).read_to_end(&mut archive)?;
    ensure!(
        archive.len() as u64 <= max_archive,
        "cached plugin archive '{}' exceeds size limit",
        path.display()
    );
    let actual_sha256 = sha256_hex(&archive);
    ensure!(
        actual_sha256 == expected_sha256,
        "cached plugin archive for '{plugin_id}' failed SHA-256 verification"
    );
    Ok(VerifiedRemotePluginBundle {
        id: plugin_id.to_owned(),
        archive,
        sha256: actual_sha256,
    })
}

pub(crate) fn write_cached_remote_plugin(
    cache_dir: &Path,
    plugin_id: &str,
    version: &str,
    target: &str,
    sha256: &str,
    bytes: &[u8],
) -> Result<PathBuf> {
    let normalized_sha = sha256.to_ascii_lowercase();
    validate_sha256_hex(&normalized_sha)?;
    ensure!(
        bytes.len() <= MAX_PLUGIN_ARCHIVE_BYTES,
        "remote plugin archive for '{plugin_id}' exceeds size limit"
    );
    ensure!(
        sha256_hex(bytes) == normalized_sha,
        "remote plugin archive for '{plugin_id}' failed SHA-256 verification before caching"
    );
    let dir = cache_entry_dir(cache_dir, plugin_id, version, target)?;
    fs::create_dir_all(&dir)?;
    let dest = dir.join(format!("{normalized_sha}.archive"));
    let mut temp = NamedTempFile::new_in(&dir)?;
    temp.write_all(bytes)?;
    temp.flush()?;
    temp.persist(&dest)
        .map_err(|err| err.error)
        .with_context(|| format!("persisting cached plugin archive '{}'", dest.display()))?;
    Ok(dest)
}

pub(crate) fn read_cached_remote_plugin(
    cache_dir: &Path,
    plugin_id: &str,
    version: &str,
    target: &str,
    expected_sha256: Option<&str>,
) -> Result<Option<VerifiedRemotePluginBundle>> {
    let dir = cache_entry_dir(cache_dir, plugin_id, version, target)?;
    if let Some(raw_sha) = expected_sha256 {
        let normalized = raw_sha.to_ascii_lowercase();
        validate_sha256_hex(&normalized)?;
        let path = dir.join(format!("{normalized}.archive"));
        if !path.is_file() {
            return Ok(None);
        }
        return read_verified_cache_file(&path, plugin_id, &normalized).map(Some);
    }

    let Ok(entries) = fs::read_dir(&dir) else {
        return Ok(None);
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    paths.sort();
    for path in paths {
        if !path.is_file() {
            continue;
        }
        let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
            continue;
        };
        if ext != "archive" {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let candidate_sha = stem.to_ascii_lowercase();
        if validate_sha256_hex(&candidate_sha).is_err() {
            continue;
        }
        return read_verified_cache_file(&path, plugin_id, &candidate_sha).map(Some);
    }
    Ok(None)
}

pub(crate) fn resolve_remote_plugin_bundles_for_host(
    target: &str,
) -> Result<Vec<VerifiedRemotePluginBundle>> {
    let user_plugins_dir = primary_user_plugins_dir()?;
    let store_state = PluginStoreState::load(&user_plugins_dir)?;
    let discovered = discover_in_dirs(&[], std::slice::from_ref(&user_plugins_dir));
    let cache_dir = default_remote_plugin_cache_dir().ok();
    let mut registry_cache: HashMap<String, RegistryIndex> = HashMap::new();
    let mut verified = Vec::new();

    for plugin in discovered {
        if verified.len() >= MAX_REMOTE_PLUGIN_BUNDLES {
            break;
        }
        let plugin_id = &plugin.manifest.id;
        if !store_state.is_enabled(plugin_id)
            || !plugin.manifest.scope.contains(&PluginScope::Remote)
        {
            continue;
        }

        let resolved = match store_state.sources.get(plugin_id) {
            Some(PluginInstallSource::Registry {
                registry_url,
                plugin_id: source_id,
                installed_version,
                ..
            }) => resolve_registry_plugin_for_target(
                cache_dir.as_deref(),
                &mut registry_cache,
                registry_url,
                source_id,
                installed_version,
                target,
            ),
            Some(PluginInstallSource::GitHubRepo {
                repo,
                installed_version,
                installed_tag,
            }) => resolve_github_plugin_for_target(
                cache_dir.as_deref(),
                plugin_id,
                repo,
                installed_version,
                installed_tag.as_deref(),
                target,
            ),
            Some(PluginInstallSource::Local) | None => {
                eprintln!(
                    "corvid-desktop: skipping remote sync for '{plugin_id}' (no recorded registry or GitHub source)"
                );
                continue;
            }
        };

        match resolved {
            Ok(bundle) => verified.push(bundle),
            Err(error) => {
                eprintln!(
                    "corvid-desktop: failed to prepare remote plugin '{plugin_id}' for {target}: {error:#}"
                );
            }
        }
    }

    Ok(verified)
}

fn resolve_registry_plugin_for_target(
    cache_dir: Option<&Path>,
    registry_cache: &mut HashMap<String, RegistryIndex>,
    registry_url: &str,
    plugin_id: &str,
    installed_version: &str,
    target: &str,
) -> Result<VerifiedRemotePluginBundle> {
    if let Some(cache) = cache_dir
        && let Ok(Some(bundle)) =
            read_cached_remote_plugin(cache, plugin_id, installed_version, target, None)
    {
        return Ok(bundle);
    }

    if !registry_cache.contains_key(registry_url) {
        let index = fetch_registry(Some(registry_url))?;
        registry_cache.insert(registry_url.to_owned(), index);
    }
    let index = registry_cache
        .get(registry_url)
        .context("missing cached registry index")?;
    let entry = index
        .plugins
        .iter()
        .find(|candidate| candidate.id == plugin_id)
        .with_context(|| format!("plugin '{plugin_id}' not found in registry '{registry_url}'"))?;

    let package = download_and_verify_catalog_release(
        registry_url,
        entry,
        env!("CARGO_PKG_VERSION"),
        target,
    )?;
    if let Some(cache) = cache_dir
        && let Err(error) = write_cached_remote_plugin(
            cache,
            &package.manifest.id,
            &package.manifest.version,
            target,
            &package.sha256,
            &package.archive_bytes,
        )
    {
        eprintln!(
            "corvid-desktop: failed to cache remote plugin '{}': {error:#}",
            package.manifest.id
        );
    }

    Ok(VerifiedRemotePluginBundle {
        id: package.manifest.id,
        archive: package.archive_bytes,
        sha256: package.sha256,
    })
}

fn resolve_github_plugin_for_target(
    cache_dir: Option<&Path>,
    plugin_id: &str,
    repo: &str,
    installed_version: &str,
    installed_tag: Option<&str>,
    target: &str,
) -> Result<VerifiedRemotePluginBundle> {
    if let Some(cache) = cache_dir
        && let Ok(Some(bundle)) =
            read_cached_remote_plugin(cache, plugin_id, installed_version, target, None)
    {
        return Ok(bundle);
    }

    let package = download_and_verify_release(repo, installed_tag, target)?;
    if let Some(cache) = cache_dir
        && let Err(error) = write_cached_remote_plugin(
            cache,
            &package.manifest.id,
            &package.manifest.version,
            target,
            &package.sha256,
            &package.archive_bytes,
        )
    {
        eprintln!(
            "corvid-desktop: failed to cache remote plugin '{}': {error:#}",
            package.manifest.id
        );
    }

    Ok(VerifiedRemotePluginBundle {
        id: package.manifest.id,
        archive: package.archive_bytes,
        sha256: package.sha256,
    })
}

fn read_verified_bundle_file(
    directory: &Path,
    manifest_name: &str,
    payload_name: &str,
    target: &str,
    missing_context: &str,
) -> Result<(Vec<u8>, String)> {
    let file =
        File::open(directory.join(manifest_name)).with_context(|| missing_context.to_owned())?;
    let mut manifest_bytes = Vec::new();
    file.take(MAX_MANIFEST + 1)
        .read_to_end(&mut manifest_bytes)?;
    ensure!(
        manifest_bytes.len() as u64 <= MAX_MANIFEST,
        "bundle manifest is too large"
    );
    let manifest: Manifest =
        serde_json::from_slice(&manifest_bytes).context("reading the bundle manifest")?;
    ensure!(
        manifest.schema_version == 1
            && manifest.target == target
            && (1..=MAX_BINARY).contains(&manifest.size),
        "invalid bundle manifest"
    );
    ensure!(
        manifest.version == env!("CARGO_PKG_VERSION"),
        "The bundle is version {}. Use the bundle for this Desktop build ({})",
        manifest.version,
        env!("CARGO_PKG_VERSION")
    );

    let file = File::open(directory.join(payload_name)).context("opening the bundled payload")?;
    let mut bytes = Vec::new();
    file.take(manifest.size + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 == manifest.size,
        "bundled payload size did not match"
    );
    let sha256 = hex::encode(Sha256::digest(&bytes));
    ensure!(
        sha256 == manifest.sha256,
        "bundled payload SHA-256 did not match"
    );
    Ok((bytes, sha256))
}
