use std::collections::BTreeSet;
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::installer::{parse_sha256sums, sha256_hex};
use crate::manifest::{PluginManifest, PluginScope};
use crate::permissions::PluginPermission;

pub const DEFAULT_REGISTRY_URL: &str =
    "https://raw.githubusercontent.com/DosangGu/corvid-plugins/main/registry.json";
pub const ENV_REGISTRY_URL: &str = "CORVID_PLUGIN_REGISTRY_URL";

const MAX_REGISTRY_BYTES: u64 = 1024 * 1024;
const MAX_RELEASE_JSON_BYTES: u64 = 2 * 1024 * 1024;
const MAX_SHA256SUMS_BYTES: u64 = 256 * 1024;
const MAX_PLUGIN_DOWNLOAD_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryIndex {
    pub schema_version: u32,
    #[serde(default)]
    pub plugins: Vec<CatalogPluginEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogPluginEntry {
    pub id: String,
    pub name: String,
    pub description: String,
    pub publisher: String,
    pub repo: String,
    #[serde(default)]
    pub latest_version: Option<String>,
    #[serde(default)]
    pub scope: BTreeSet<PluginScope>,
    #[serde(default)]
    pub permissions: BTreeSet<PluginPermission>,
    #[serde(default)]
    pub homepage: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubRelease {
    pub tag_name: String,
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub browser_download_url: String,
    pub size: u64,
}

#[derive(Clone, Debug)]
pub struct PreparedPluginPackage {
    pub repo: String,
    pub tag_name: String,
    pub asset_name: String,
    pub sha256: String,
    pub archive_bytes: Vec<u8>,
    pub manifest: PluginManifest,
}

pub fn validate_github_repo(repo: &str) -> Result<(&str, &str)> {
    let trimmed = repo.trim();
    let (owner, name) = trimmed
        .split_once('/')
        .context("repository must be in 'owner/repo' format")?;
    ensure!(
        !owner.is_empty()
            && !name.is_empty()
            && !name.contains('/')
            && valid_repo_segment(owner)
            && valid_repo_segment(name),
        "invalid GitHub repository '{trimmed}'"
    );
    Ok((owner, name))
}

fn valid_repo_segment(segment: &str) -> bool {
    segment.len() <= 100
        && !segment.starts_with('.')
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub fn current_plugin_target() -> Result<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Ok("x86_64-unknown-linux-musl"),
        ("linux", "aarch64") => Ok("aarch64-unknown-linux-musl"),
        ("macos", "aarch64") => Ok("aarch64-apple-darwin"),
        ("macos", "x86_64") => Ok("x86_64-apple-darwin"),
        ("windows", "x86_64") => Ok("x86_64-pc-windows-msvc"),
        ("windows", "aarch64") => Ok("aarch64-pc-windows-msvc"),
        (os, arch) => bail!("unsupported plugin platform {os}/{arch}"),
    }
}

pub fn fetch_registry(url_override: Option<&str>) -> Result<RegistryIndex> {
    let env_url = std::env::var(ENV_REGISTRY_URL).ok();
    let url = url_override
        .or(env_url.as_deref())
        .unwrap_or(DEFAULT_REGISTRY_URL);
    let bytes = download_https_bytes(url, MAX_REGISTRY_BYTES)?;
    let index: RegistryIndex = serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid plugin registry JSON from {url}"))?;
    ensure!(
        index.schema_version == 1,
        "unsupported plugin registry schema_version {}",
        index.schema_version
    );
    Ok(index)
}

pub fn fetch_github_release(repo: &str, tag: Option<&str>) -> Result<GitHubRelease> {
    let (owner, name) = validate_github_repo(repo)?;
    let url = match tag {
        Some(tag) => {
            ensure!(
                !tag.is_empty()
                    && tag.bytes().all(
                        |b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+')
                    ),
                "invalid release tag '{tag}'"
            );
            format!("https://api.github.com/repos/{owner}/{name}/releases/tags/{tag}")
        }
        None => format!("https://api.github.com/repos/{owner}/{name}/releases/latest"),
    };
    let bytes = download_https_bytes(&url, MAX_RELEASE_JSON_BYTES)?;
    serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid GitHub release JSON from {url}"))
}

pub fn select_release_asset(
    release: &GitHubRelease,
    target_triple: &str,
) -> Result<(ReleaseAsset, ReleaseAsset)> {
    let expected_suffixes = [
        format!("-{target_triple}.tar.gz"),
        format!("-{target_triple}.zip"),
        format!("-{target_triple}.tar"),
    ];
    let mut selected = None;
    for suffix in &expected_suffixes {
        if let Some(asset) = release
            .assets
            .iter()
            .find(|asset| asset.name.ends_with(suffix))
        {
            selected = Some(asset.clone());
            break;
        }
    }

    // Fallback for musl/gnu alias on Linux x86_64 / aarch64.
    if selected.is_none()
        && let Some(gnu_triple) = target_triple.strip_suffix("-musl")
    {
        let gnu_suffix = format!("-{gnu_triple}-gnu.tar.gz");
        selected = release
            .assets
            .iter()
            .find(|asset| asset.name.ends_with(&gnu_suffix))
            .cloned();
    }

    let asset = selected.with_context(|| {
        format!(
            "release '{}' has no plugin asset matching target '{target_triple}'",
            release.tag_name
        )
    })?;

    let per_asset_sha = format!("{}.sha256", asset.name);
    let checksums = release
        .assets
        .iter()
        .find(|candidate| candidate.name == "SHA256SUMS")
        .or_else(|| {
            release
                .assets
                .iter()
                .find(|candidate| candidate.name == per_asset_sha)
        })
        .cloned()
        .with_context(|| format!("release is missing SHA256SUMS or '{per_asset_sha}' asset"))?;

    Ok((asset, checksums))
}

pub fn download_and_verify_release(
    repo: &str,
    tag: Option<&str>,
    target_triple: &str,
) -> Result<PreparedPluginPackage> {
    let release = fetch_github_release(repo, tag)?;
    let (asset, checksums_asset) = select_release_asset(&release, target_triple)?;
    ensure!(
        asset.size > 0 && asset.size <= MAX_PLUGIN_DOWNLOAD_BYTES,
        "plugin asset '{}' size {} exceeds limit",
        asset.name,
        asset.size
    );

    let checksums_bytes =
        download_https_bytes(&checksums_asset.browser_download_url, MAX_SHA256SUMS_BYTES)?;
    let checksums_text =
        std::str::from_utf8(&checksums_bytes).context("SHA256SUMS must be valid UTF-8")?;
    let expected_sha256 = parse_sha256sums(checksums_text, &asset.name)?;

    let archive_bytes =
        download_https_bytes(&asset.browser_download_url, MAX_PLUGIN_DOWNLOAD_BYTES)?;
    ensure!(
        sha256_hex(&archive_bytes) == expected_sha256,
        "downloaded plugin archive '{}' failed SHA-256 verification",
        asset.name
    );

    let manifest =
        crate::installer::inspect_archive_manifest(&archive_bytes, &expected_sha256, false)?;

    Ok(PreparedPluginPackage {
        repo: repo.trim().to_owned(),
        tag_name: release.tag_name,
        asset_name: asset.name,
        sha256: expected_sha256,
        archive_bytes,
        manifest,
    })
}

fn download_https_bytes(url: &str, limit: u64) -> Result<Vec<u8>> {
    ensure!(url.starts_with("https://"), "downloads require HTTPS");
    let temp = tempfile::NamedTempFile::new()?;
    let mut cmd = Command::new(if cfg!(windows) { "curl.exe" } else { "curl" });
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    if url.starts_with("https://api.github.com/") {
        cmd.args(["--header", "Accept: application/vnd.github+json"]);
    }
    let output = cmd
        .args([
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--connect-timeout",
            "15",
            "--max-time",
            "120",
            "--retry",
            "2",
            "--user-agent",
            "corvid-plugin-installer",
            "--max-filesize",
        ])
        .arg(limit.to_string())
        .arg("--output")
        .arg(temp.path())
        .arg(url)
        .output()
        .context("starting curl; install curl to download plugins")?;
    ensure!(
        output.status.success(),
        "download failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let bytes = std::fs::read(temp.path())?;
    ensure!(bytes.len() as u64 <= limit, "download exceeds size limit");
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_github_repos_and_selects_matching_asset() {
        assert_eq!(
            validate_github_repo("DosangGu/sample").unwrap(),
            ("DosangGu", "sample")
        );
        assert!(validate_github_repo("invalid").is_err());
        assert!(validate_github_repo("a/b/c").is_err());
        assert!(validate_github_repo("../evil").is_err());

        let release = GitHubRelease {
            tag_name: "v0.1.0".into(),
            assets: vec![
                ReleaseAsset {
                    name: "SHA256SUMS".into(),
                    browser_download_url: "https://example.com/SHA256SUMS".into(),
                    size: 128,
                },
                ReleaseAsset {
                    name: "sample-0.1.0-x86_64-unknown-linux-musl.tar.gz".into(),
                    browser_download_url: "https://example.com/linux.tar.gz".into(),
                    size: 1024,
                },
            ],
        };
        let (asset, sums) = select_release_asset(&release, "x86_64-unknown-linux-musl").unwrap();
        assert_eq!(asset.name, "sample-0.1.0-x86_64-unknown-linux-musl.tar.gz");
        assert_eq!(sums.name, "SHA256SUMS");

        let per_asset_release = GitHubRelease {
            tag_name: "v0.1.0".into(),
            assets: vec![
                ReleaseAsset {
                    name: "sample-0.1.0-x86_64-unknown-linux-musl.tar.gz".into(),
                    browser_download_url: "https://example.com/linux.tar.gz".into(),
                    size: 1024,
                },
                ReleaseAsset {
                    name: "sample-0.1.0-x86_64-unknown-linux-musl.tar.gz.sha256".into(),
                    browser_download_url: "https://example.com/linux.tar.gz.sha256".into(),
                    size: 65,
                },
            ],
        };
        let (asset, sums) =
            select_release_asset(&per_asset_release, "x86_64-unknown-linux-musl").unwrap();
        assert_eq!(asset.name, "sample-0.1.0-x86_64-unknown-linux-musl.tar.gz");
        assert_eq!(
            sums.name,
            "sample-0.1.0-x86_64-unknown-linux-musl.tar.gz.sha256"
        );
    }
}
