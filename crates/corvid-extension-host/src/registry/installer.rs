//! Verified, bounded plugin archive extraction and atomic install/uninstall.
//!
//! Enforces archive size, file count, and extracted byte limits before
//! publishing files, verifies expected SHA-256 digests prior to installation,
//! and sanitizes regular-file Unix modes (preserving executable bits while
//! stripping setuid/setgid/sticky bits and ensuring owner `rw`).

use std::collections::BTreeSet;
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use corvid_protocol::valid_plugin_id;
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::discovery::{discover_in_dirs, resolve_entrypoint};
use crate::manifest::{PluginKind, PluginManifest, PluginScope, PluginTrust};
use crate::permissions::PluginPermission;
use crate::state::{PluginInstallSource, PluginStoreState};

/// Maximum compressed plugin archive size accepted for verification (64 MiB).
pub const MAX_PLUGIN_ARCHIVE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum number of entries extracted from a single plugin archive.
pub const MAX_ARCHIVE_FILES: usize = 512;
/// Maximum total uncompressed size extracted from a single plugin archive (128 MiB).
pub const MAX_EXTRACTED_BYTES: u64 = 128 * 1024 * 1024;

/// Supported archive container formats for plugin distribution packages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveFormat {
    TarGz,
    Zip,
    Tar,
}

/// Summary row describing an installed or discovered plugin in CLI/UI inventory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginInventoryRecord {
    pub id: String,
    pub name: String,
    pub version: String,
    pub publisher: String,
    pub trust: PluginTrust,
    pub kind: Vec<PluginKind>,
    #[serde(default)]
    pub scope: BTreeSet<PluginScope>,
    #[serde(default)]
    pub permissions: BTreeSet<PluginPermission>,
    #[serde(default)]
    pub provides: BTreeSet<String>,
    #[serde(default)]
    pub requires: BTreeSet<String>,
    pub enabled: bool,
    pub executable_present: bool,
    #[serde(default)]
    pub description: Option<String>,
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub fn validate_sha256_hex(sha256: &str) -> Result<()> {
    ensure!(
        sha256.len() == 64
            && sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid SHA-256 digest"
    );
    Ok(())
}

pub fn parse_sha256sums(text: &str, asset_name: &str) -> Result<String> {
    let non_empty: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    if non_empty.len() == 1 && !non_empty[0].contains(char::is_whitespace) {
        let normalized = non_empty[0].to_ascii_lowercase();
        validate_sha256_hex(&normalized)?;
        return Ok(normalized);
    }
    for line in non_empty {
        let mut parts = line.splitn(2, char::is_whitespace);
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(rest) = parts.next() else {
            continue;
        };
        let filename = rest.trim_start().trim_start_matches('*');
        if filename == asset_name {
            let normalized = hash.to_ascii_lowercase();
            validate_sha256_hex(&normalized)?;
            return Ok(normalized);
        }
    }
    bail!("SHA256SUMS does not contain an entry for '{asset_name}'")
}

pub fn detect_archive_format(bytes: &[u8]) -> Result<ArchiveFormat> {
    if bytes.starts_with(&[0x1f, 0x8b]) {
        return Ok(ArchiveFormat::TarGz);
    }
    if bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06") {
        return Ok(ArchiveFormat::Zip);
    }
    if bytes.len() >= 265 && &bytes[257..262] == b"ustar" {
        return Ok(ArchiveFormat::Tar);
    }
    bail!("unsupported plugin archive format (expected .tar.gz, .tar, or .zip)")
}

pub fn inspect_archive_manifest(
    archive_bytes: &[u8],
    expected_sha256: &str,
    require_current_entrypoint: bool,
) -> Result<PluginManifest> {
    verify_archive_bytes(archive_bytes, expected_sha256)?;
    let staging = tempfile::tempdir()?;
    let root = extract_archive_to_dir(archive_bytes, staging.path())?;
    let manifest = PluginManifest::load_from_file(&root.join("plugin.json"), PluginTrust::User)?;
    if require_current_entrypoint {
        ensure!(
            resolve_entrypoint(&root, &manifest.entrypoint).is_some(),
            "plugin '{}' does not include an executable entrypoint for this platform",
            manifest.id
        );
    }
    Ok(manifest)
}

pub fn install_verified_archive(
    archive_bytes: &[u8],
    expected_sha256: &str,
    bundled_dirs: &[PathBuf],
    user_plugins_dir: &Path,
    expected_plugin_id: Option<&str>,
) -> Result<PluginInventoryRecord> {
    install_verified_archive_with_metadata(
        archive_bytes,
        expected_sha256,
        bundled_dirs,
        user_plugins_dir,
        expected_plugin_id,
        None,
    )
}

pub fn install_verified_archive_with_metadata(
    archive_bytes: &[u8],
    expected_sha256: &str,
    bundled_dirs: &[PathBuf],
    user_plugins_dir: &Path,
    expected_plugin_id: Option<&str>,
    source: Option<PluginInstallSource>,
) -> Result<PluginInventoryRecord> {
    verify_archive_bytes(archive_bytes, expected_sha256)?;
    fs::create_dir_all(user_plugins_dir).with_context(|| {
        format!(
            "failed to create plugins directory {}",
            user_plugins_dir.display()
        )
    })?;

    let staging = tempfile::Builder::new()
        .prefix(".staging-")
        .tempdir_in(user_plugins_dir)?;
    let extracted_root = extract_archive_to_dir(archive_bytes, staging.path())?;
    let manifest =
        PluginManifest::load_from_file(&extracted_root.join("plugin.json"), PluginTrust::User)?;

    ensure!(
        !is_bundled_plugin_id(bundled_dirs, &manifest.id),
        "cannot overwrite bundled plugin '{}'",
        manifest.id
    );
    if let Some(expected_id) = expected_plugin_id {
        ensure!(
            manifest.id == expected_id,
            "archive plugin id '{}' does not match expected '{}'",
            manifest.id,
            expected_id
        );
    }

    let executable_path =
        resolve_entrypoint(&extracted_root, &manifest.entrypoint).with_context(|| {
            format!(
                "plugin '{}' does not include an executable entrypoint for this platform",
                manifest.id
            )
        })?;
    #[cfg(unix)]
    ensure_unix_executable(&executable_path)?;
    #[cfg(not(unix))]
    let _ = executable_path;

    let install_dir = user_plugins_dir.join(&manifest.id);
    if install_dir.symlink_metadata().is_ok() {
        let meta = fs::symlink_metadata(&install_dir)?;
        ensure!(
            !meta.file_type().is_symlink(),
            "refusing to replace symlinked plugin directory {}",
            install_dir.display()
        );
    }

    let backup_dir = if install_dir.exists() {
        let backup = user_plugins_dir.join(format!(".backup-{}", manifest.id));
        if backup.exists() {
            fs::remove_dir_all(&backup)?;
        }
        fs::rename(&install_dir, &backup)?;
        Some(backup)
    } else {
        None
    };

    let is_staging_root = extracted_root == staging.path();
    let move_result = fs::rename(&extracted_root, &install_dir);
    if let Err(err) = move_result {
        if let Some(backup) = backup_dir {
            let _ = fs::rename(&backup, &install_dir);
        }
        return Err(err).context("moving staged plugin into plugins directory");
    }
    if is_staging_root {
        let _ = staging.keep();
    }
    if let Some(backup) = backup_dir {
        let _ = fs::remove_dir_all(backup);
    }

    let mut state = PluginStoreState::load(user_plugins_dir)?;
    state.set_enabled(&manifest.id, true);
    state.set_approved_permissions(&manifest.id, manifest.permissions.clone());
    if let Some(install_source) = source {
        state.set_source(&manifest.id, install_source);
    }
    state.save(user_plugins_dir)?;

    Ok(PluginInventoryRecord {
        id: manifest.id.clone(),
        name: manifest.name.clone(),
        version: manifest.version.clone(),
        publisher: manifest.publisher.clone(),
        trust: manifest.trust,
        kind: manifest.kind.clone(),
        scope: manifest.scope.clone(),
        permissions: manifest.permissions.clone(),
        provides: manifest.provides.clone(),
        requires: manifest.requires.clone(),
        enabled: true,
        executable_present: true,
        description: manifest
            .contributions
            .settings
            .as_ref()
            .map(|s| s.description.clone()),
    })
}

pub fn uninstall_plugin(
    bundled_dirs: &[PathBuf],
    user_plugins_dir: &Path,
    plugin_id: &str,
) -> Result<bool> {
    ensure!(
        valid_plugin_id(plugin_id),
        "invalid plugin id '{plugin_id}'"
    );
    ensure!(
        !is_bundled_plugin_id(bundled_dirs, plugin_id),
        "cannot uninstall bundled plugin '{plugin_id}'"
    );
    let target = user_plugins_dir.join(plugin_id);
    if target.symlink_metadata().is_err() {
        return Ok(false);
    }
    let meta = fs::symlink_metadata(&target)?;
    ensure!(
        !meta.file_type().is_symlink() && meta.is_dir(),
        "refusing to remove non-directory plugin path {}",
        target.display()
    );
    fs::remove_dir_all(&target)?;

    let mut state = PluginStoreState::load(user_plugins_dir)?;
    if state.remove_plugin_metadata(plugin_id) {
        state.save(user_plugins_dir)?;
    }
    Ok(true)
}

pub fn list_installed_plugins(
    bundled_dirs: &[PathBuf],
    user_plugins_dir: &Path,
) -> Result<Vec<PluginInventoryRecord>> {
    let state = PluginStoreState::load(user_plugins_dir)?;
    let discovered = discover_in_dirs(bundled_dirs, &[user_plugins_dir.to_path_buf()]);
    Ok(discovered
        .into_iter()
        .map(|plugin| {
            let enabled = plugin.manifest.trust == PluginTrust::Bundled
                || state.is_enabled(&plugin.manifest.id);
            let executable_present = plugin.has_runnable_entrypoint();
            PluginInventoryRecord {
                id: plugin.manifest.id,
                name: plugin.manifest.name,
                version: plugin.manifest.version,
                publisher: plugin.manifest.publisher,
                trust: plugin.manifest.trust,
                kind: plugin.manifest.kind,
                scope: plugin.manifest.scope,
                permissions: plugin.manifest.permissions,
                provides: plugin.manifest.provides,
                requires: plugin.manifest.requires,
                enabled,
                executable_present,
                description: plugin
                    .manifest
                    .contributions
                    .settings
                    .map(|s| s.description),
            }
        })
        .collect())
}

fn is_bundled_plugin_id(bundled_dirs: &[PathBuf], plugin_id: &str) -> bool {
    !bundled_dirs.is_empty()
        && discover_in_dirs(bundled_dirs, &[])
            .into_iter()
            .any(|plugin| plugin.manifest.id == plugin_id)
}

pub(crate) fn enabled_dependents_from<'a, I>(
    plugins: I,
    target_plugin_id: &str,
) -> Vec<(String, Vec<String>)>
where
    I: IntoIterator<
        Item = (
            &'a str,
            bool,
            &'a std::collections::BTreeSet<String>,
            &'a std::collections::BTreeSet<String>,
        ),
    >,
{
    let items: Vec<_> = plugins.into_iter().collect();
    let Some((_, _, target_provides, _)) =
        items.iter().find(|(id, _, _, _)| *id == target_plugin_id)
    else {
        return Vec::new();
    };
    if target_provides.is_empty() {
        return Vec::new();
    }
    let remaining_provided: BTreeSet<&str> = items
        .iter()
        .filter(|(id, enabled, _, _)| *enabled && *id != target_plugin_id)
        .flat_map(|(_, _, provides, _)| provides.iter().map(String::as_str))
        .collect();
    let mut dependents: Vec<(String, Vec<String>)> = items
        .iter()
        .filter(|(id, enabled, _, _)| *enabled && *id != target_plugin_id)
        .filter_map(|(id, _, _, requires)| {
            let missing: Vec<String> = requires
                .iter()
                .filter(|req| {
                    target_provides.contains(*req) && !remaining_provided.contains(req.as_str())
                })
                .cloned()
                .collect();
            (!missing.is_empty()).then(|| ((*id).to_owned(), missing))
        })
        .collect();
    dependents.sort_by(|a, b| a.0.cmp(&b.0));
    dependents
}

pub fn enabled_dependents_of(
    inventory: &[PluginInventoryRecord],
    target_plugin_id: &str,
) -> Vec<(String, Vec<String>)> {
    enabled_dependents_from(
        inventory
            .iter()
            .map(|p| (p.id.as_str(), p.enabled, &p.provides, &p.requires)),
        target_plugin_id,
    )
}

fn verify_archive_bytes(archive_bytes: &[u8], expected_sha256: &str) -> Result<()> {
    ensure!(
        !archive_bytes.is_empty() && archive_bytes.len() <= MAX_PLUGIN_ARCHIVE_BYTES,
        "plugin archive is empty or exceeds {} bytes",
        MAX_PLUGIN_ARCHIVE_BYTES
    );
    let normalized = expected_sha256.to_ascii_lowercase();
    validate_sha256_hex(&normalized)?;
    ensure!(
        sha256_hex(archive_bytes) == normalized,
        "plugin archive SHA-256 mismatch"
    );
    Ok(())
}

fn extract_archive_to_dir(archive_bytes: &[u8], dest: &Path) -> Result<PathBuf> {
    let format = detect_archive_format(archive_bytes)?;
    match format {
        ArchiveFormat::TarGz => {
            let decoder = GzDecoder::new(Cursor::new(archive_bytes))
                .take(MAX_EXTRACTED_BYTES.saturating_add(16 * 1024 * 1024));
            extract_tar_stream(decoder, dest)?;
        }
        ArchiveFormat::Tar => {
            extract_tar_stream(Cursor::new(archive_bytes), dest)?;
        }
        ArchiveFormat::Zip => {
            extract_zip_stream(archive_bytes, dest)?;
        }
    }
    locate_plugin_root(dest)
}

fn extract_tar_stream<R: Read>(reader: R, dest: &Path) -> Result<()> {
    let mut archive = tar::Archive::new(reader);
    let mut file_count = 0usize;
    let mut total_bytes = 0u64;

    for entry in archive.entries()? {
        let mut entry = entry?;
        let entry_type = entry.header().entry_type();
        let rel_path = sanitize_relative_path(&entry.path()?)?;
        if entry_type.is_dir() {
            file_count = file_count.saturating_add(1);
            ensure!(
                file_count <= MAX_ARCHIVE_FILES,
                "plugin archive exceeds maximum of {MAX_ARCHIVE_FILES} entries"
            );
            if let Some(rel) = rel_path {
                fs::create_dir_all(dest.join(rel))?;
            }
            continue;
        }
        ensure!(
            entry_type.is_file(),
            "plugin archive contains unsupported non-regular entry"
        );
        let Some(rel) = rel_path else {
            bail!("plugin archive contains invalid empty file path");
        };
        file_count = file_count.saturating_add(1);
        ensure!(
            file_count <= MAX_ARCHIVE_FILES,
            "plugin archive exceeds maximum of {MAX_ARCHIVE_FILES} files"
        );
        let size = entry.header().size()?;
        total_bytes = total_bytes.saturating_add(size);
        ensure!(
            total_bytes <= MAX_EXTRACTED_BYTES,
            "plugin archive extracted size exceeds {MAX_EXTRACTED_BYTES} bytes"
        );
        let out_path = dest.join(&rel);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut out = fs::File::create(&out_path)?;
        let mut limited = (&mut entry).take(size.saturating_add(1));
        let copied = std::io::copy(&mut limited, &mut out)?;
        ensure!(copied == size, "plugin tar entry size mismatch");
        #[cfg(unix)]
        if let Ok(raw_mode) = entry.header().mode() {
            apply_sanitized_unix_mode(&out_path, raw_mode)?;
        }
    }
    Ok(())
}

fn extract_zip_stream(archive_bytes: &[u8], dest: &Path) -> Result<()> {
    let mut archive = zip::ZipArchive::new(Cursor::new(archive_bytes))?;
    ensure!(
        archive.len() <= MAX_ARCHIVE_FILES * 2,
        "plugin archive exceeds maximum entry count"
    );
    let mut file_count = 0usize;
    let mut total_bytes = 0u64;

    for idx in 0..archive.len() {
        let mut entry = archive.by_index(idx)?;
        ensure!(
            !entry.is_symlink(),
            "plugin archive contains unsupported symlink entry"
        );
        let Some(name) = entry.enclosed_name() else {
            bail!("plugin archive contains unsafe zip entry path");
        };
        let Some(rel) = sanitize_relative_path(&name)? else {
            continue;
        };
        if entry.is_dir() {
            file_count = file_count.saturating_add(1);
            ensure!(
                file_count <= MAX_ARCHIVE_FILES,
                "plugin archive exceeds maximum of {MAX_ARCHIVE_FILES} entries"
            );
            fs::create_dir_all(dest.join(rel))?;
            continue;
        }
        file_count = file_count.saturating_add(1);
        ensure!(
            file_count <= MAX_ARCHIVE_FILES,
            "plugin archive exceeds maximum of {MAX_ARCHIVE_FILES} files"
        );
        let size = entry.size();
        let remaining = MAX_EXTRACTED_BYTES.saturating_sub(total_bytes);
        ensure!(
            size <= remaining,
            "plugin archive extracted size exceeds {MAX_EXTRACTED_BYTES} bytes"
        );
        let out_path = dest.join(&rel);
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut out = fs::File::create(&out_path)?;
        let mut limited = (&mut entry).take(size.min(remaining).saturating_add(1));
        let copied = std::io::copy(&mut limited, &mut out)?;
        ensure!(copied == size, "plugin zip entry size mismatch");
        #[cfg(unix)]
        if let Some(raw_mode) = entry.unix_mode() {
            apply_sanitized_unix_mode(&out_path, raw_mode)?;
        }
        total_bytes = total_bytes.saturating_add(copied);
    }
    Ok(())
}

#[cfg(unix)]
fn apply_sanitized_unix_mode(path: &Path, raw_mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    // Strip setuid/setgid/sticky bits and ensure owner read/write so upgrades/uninstalls succeed.
    let mode = (raw_mode & 0o777) | 0o600;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn sanitize_relative_path(path: &Path) -> Result<Option<PathBuf>> {
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("unsafe path in plugin archive: {}", path.display());
            }
        }
    }
    if clean.as_os_str().is_empty() {
        Ok(None)
    } else {
        Ok(Some(clean))
    }
}

fn locate_plugin_root(extracted: &Path) -> Result<PathBuf> {
    if extracted.join("plugin.json").is_file() {
        return Ok(extracted.to_path_buf());
    }
    let mut top_dirs = Vec::new();
    for entry in fs::read_dir(extracted)? {
        let entry = entry?;
        if entry.path().is_dir() {
            top_dirs.push(entry.path());
        }
    }
    if top_dirs.len() == 1 && top_dirs[0].join("plugin.json").is_file() {
        return Ok(top_dirs.remove(0));
    }
    bail!("plugin archive does not contain plugin.json at its root")
}

#[cfg(unix)]
fn ensure_unix_executable(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let mut perms = fs::metadata(path)?.permissions();
    let mode = perms.mode();
    if mode & 0o111 == 0 {
        perms.set_mode(mode | 0o755);
        fs::set_permissions(path, perms)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::Compression;
    use flate2::write::GzEncoder;

    use super::*;

    fn sample_manifest_json(id: &str) -> String {
        format!(
            r#"{{
                "schema_version": 1,
                "id": "{id}",
                "name": "Sample Plugin",
                "version": "1.2.3",
                "publisher": "community",
                "trust": "user",
                "kind": ["background-service"],
                "scope": ["local", "remote"],
                "min_corvid_version": "0.14.0",
                "entrypoint": {{
                    "unix": "sample-bin",
                    "windows": "sample-bin.exe"
                }},
                "permissions": ["read.hosts", "read.terminals"]
            }}"#
        )
    }

    fn build_tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let gz = GzEncoder::new(Vec::new(), Compression::default());
        let mut builder = tar::Builder::new(gz);
        for (name, bytes) in entries {
            let mut header = tar::Header::new_ustar();
            header.set_entry_type(tar::EntryType::Regular);
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            builder.append_data(&mut header, name, *bytes).unwrap();
        }
        let gz = builder.into_inner().unwrap();
        gz.finish().unwrap()
    }

    #[test]
    fn parses_sha256sums_and_installs_lists_and_uninstalls_tar_gz() {
        let dir = tempfile::tempdir().unwrap();
        let manifest = sample_manifest_json("community.sample");
        let archive = build_tar_gz(&[
            ("sample/plugin.json", manifest.as_bytes()),
            ("sample/sample-bin", b"#!/bin/sh\nexit 0\n"),
            ("sample/sample-bin.exe", b"MZ"),
        ]);
        let sha = sha256_hex(&archive);
        let sums = format!("{sha}  sample-linux.tar.gz\n");
        assert_eq!(parse_sha256sums(&sums, "sample-linux.tar.gz").unwrap(), sha);

        let record =
            install_verified_archive(&archive, &sha, &[], dir.path(), Some("community.sample"))
                .unwrap();
        assert_eq!(record.id, "community.sample");
        assert_eq!(record.version, "1.2.3");
        assert!(record.enabled);
        assert!(record.scope.contains(&PluginScope::Remote));

        let listed = list_installed_plugins(&[], dir.path()).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "community.sample");

        assert!(uninstall_plugin(&[], dir.path(), "community.sample").unwrap());
        assert!(list_installed_plugins(&[], dir.path()).unwrap().is_empty());
    }

    #[test]
    fn rejects_sha_mismatch_and_zip_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let archive = build_tar_gz(&[(
            "plugin.json",
            sample_manifest_json("community.bad").as_bytes(),
        )]);
        let wrong_sha = "0".repeat(64);
        assert!(install_verified_archive(&archive, &wrong_sha, &[], dir.path(), None).is_err());

        let mut zip_buf = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut zip_buf);
            writer
                .start_file("../evil", zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"evil").unwrap();
            writer.finish().unwrap();
        }
        let zip_bytes = zip_buf.into_inner();
        let zip_sha = sha256_hex(&zip_bytes);
        assert!(install_verified_archive(&zip_bytes, &zip_sha, &[], dir.path(), None).is_err());
    }

    #[test]
    fn enabled_dependents_of_checks_missing_providers_and_ignores_disabled() {
        let make_rec =
            |id: &str, enabled: bool, provides: &[&str], requires: &[&str]| PluginInventoryRecord {
                id: id.into(),
                name: id.into(),
                version: "0.1.0".into(),
                publisher: "corvid".into(),
                trust: PluginTrust::User,
                kind: vec![PluginKind::BackgroundService],
                scope: BTreeSet::new(),
                permissions: BTreeSet::new(),
                provides: provides.iter().map(|s| (*s).to_owned()).collect(),
                requires: requires.iter().map(|s| (*s).to_owned()).collect(),
                enabled,
                executable_present: true,
                description: None,
            };

        let inv = vec![
            make_rec("corvid.ai-agents", true, &["ai.agents.v1"], &[]),
            make_rec("corvid.agent-deck", true, &[], &["ai.agents.v1"]),
            make_rec("corvid.disabled-consumer", false, &[], &["ai.agents.v1"]),
        ];
        assert_eq!(
            enabled_dependents_of(&inv, "corvid.ai-agents"),
            vec![(
                "corvid.agent-deck".to_owned(),
                vec!["ai.agents.v1".to_owned()]
            )]
        );

        // Alternate enabled provider satisfies the requirement.
        let mut with_alt = inv.clone();
        with_alt.push(make_rec(
            "corvid.ai-agents-alt",
            true,
            &["ai.agents.v1"],
            &[],
        ));
        assert!(enabled_dependents_of(&with_alt, "corvid.ai-agents").is_empty());
    }

    #[test]
    fn rejects_protected_bundled_install_uninstall_and_directory_bombs() {
        let dir = tempfile::tempdir().unwrap();
        let bundled_dir = dir.path().join("bundled");
        let user_dir = dir.path().join("user");
        let bundled_plugin = bundled_dir.join("agent-deck");
        std::fs::create_dir_all(&bundled_plugin).unwrap();
        let protected_manifest = sample_manifest_json("corvid.agent-deck");
        std::fs::write(bundled_plugin.join("plugin.json"), &protected_manifest).unwrap();

        let protected_archive = build_tar_gz(&[
            ("plugin.json", protected_manifest.as_bytes()),
            ("sample-bin", b"#!/bin/sh\nexit 0\n"),
        ]);
        let protected_sha = sha256_hex(&protected_archive);
        let bundled_dirs = std::slice::from_ref(&bundled_dir);
        assert!(
            install_verified_archive(
                &protected_archive,
                &protected_sha,
                bundled_dirs,
                &user_dir,
                None
            )
            .is_err()
        );
        assert!(uninstall_plugin(bundled_dirs, &user_dir, "corvid.agent-deck").is_err());

        // > 512 directory entries rejected as archive bomb.
        let mut zip_buf = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut zip_buf);
            for i in 0..=512 {
                writer
                    .add_directory(format!("d{i}/"), zip::write::SimpleFileOptions::default())
                    .unwrap();
            }
            writer.finish().unwrap();
        }
        let zip_bytes = zip_buf.into_inner();
        let zip_sha = sha256_hex(&zip_bytes);
        assert!(install_verified_archive(&zip_bytes, &zip_sha, &[], &user_dir, None).is_err());

        // Lying entry size (claims 0 bytes, actually decompresses > 0 bytes) is rejected.
        let mut lying_buf = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut lying_buf);
            writer
                .start_file("a.txt", zip::write::SimpleFileOptions::default())
                .unwrap();
            std::io::Write::write_all(&mut writer, b"actual payload bytes").unwrap();
            writer.finish().unwrap();
        }
        let mut raw = lying_buf.into_inner();
        let lfh = raw.windows(4).position(|w| w == b"PK\x03\x04").unwrap();
        raw[lfh + 22..lfh + 26].copy_from_slice(&0u32.to_le_bytes());
        let cdh = raw.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
        raw[cdh + 24..cdh + 28].copy_from_slice(&0u32.to_le_bytes());
        let dest = tempfile::tempdir().unwrap();
        assert!(extract_zip_stream(&raw, dest.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn preserves_sanitized_executable_modes_in_tar_and_zip_archives() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let manifest = sample_manifest_json("community.bundle");

        // Tar.gz with macOS .app helper layout + setuid/setgid bits that must be stripped.
        let gz = GzEncoder::new(Vec::new(), Compression::default());
        let mut builder = tar::Builder::new(gz);
        for (name, bytes, mode) in [
            ("bundle/plugin.json", manifest.as_bytes(), 0o644u32),
            ("bundle/sample-bin", b"#!/bin/sh\n".as_slice(), 0o4755u32),
            (
                "bundle/My.app/Contents/MacOS/helper",
                b"#!/bin/sh\n".as_slice(),
                0o2755u32,
            ),
        ] {
            let mut header = tar::Header::new_ustar();
            header.set_entry_type(tar::EntryType::Regular);
            header.set_size(bytes.len() as u64);
            header.set_mode(mode);
            builder.append_data(&mut header, name, bytes).unwrap();
        }
        let tar_bytes = builder.into_inner().unwrap().finish().unwrap();
        let tar_dest = dir.path().join("tar-out");
        let tar_root = extract_archive_to_dir(&tar_bytes, &tar_dest).unwrap();
        let bin_mode = fs::metadata(tar_root.join("sample-bin"))
            .unwrap()
            .permissions()
            .mode();
        let helper_mode = fs::metadata(tar_root.join("My.app/Contents/MacOS/helper"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(bin_mode & 0o7777, 0o755);
        assert_eq!(helper_mode & 0o7777, 0o755);

        // Zip with unix_permissions preserving 0o755 and stripping setuid 0o4755.
        let mut zip_buf = Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut zip_buf);
            writer
                .start_file(
                    "plugin.json",
                    zip::write::SimpleFileOptions::default().unix_permissions(0o644),
                )
                .unwrap();
            writer.write_all(manifest.as_bytes()).unwrap();
            writer
                .start_file(
                    "My.app/Contents/MacOS/helper",
                    zip::write::SimpleFileOptions::default().unix_permissions(0o4755),
                )
                .unwrap();
            writer.write_all(b"#!/bin/sh\n").unwrap();
            writer.finish().unwrap();
        }
        let zip_dest = dir.path().join("zip-out");
        let zip_root = extract_archive_to_dir(&zip_buf.into_inner(), &zip_dest).unwrap();
        let zip_helper_mode = fs::metadata(zip_root.join("My.app/Contents/MacOS/helper"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(zip_helper_mode & 0o7777, 0o755);
    }
}
