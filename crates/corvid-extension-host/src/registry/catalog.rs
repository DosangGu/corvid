//! Plugin catalog (`registry.json` v2/v1), open GitHub release resolution, and
//! Stream Deck bundle verification (`stream-deck-v*`).
//!
//! Resolves the highest compatible release entry matching the running Corvid
//! version (`min_corvid_version`..=`max_corvid_version`) and target triple,
//! computes transitive `provides`/`requires` dependencies, and classifies
//! plugin provenance (`PluginOrigin::FirstParty` vs `PluginOrigin::External`)
//! without restricting installs to first-party repositories.

use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::installer::{parse_sha256sums, sha256_hex};
use crate::manifest::{PluginManifest, PluginScope};
use crate::permissions::PluginPermission;
use crate::state::PluginInstallSource;

/// Default official GitHub Pages catalog URL.
pub const DEFAULT_REGISTRY_URL: &str = "https://dosanggu.github.io/corvid/registry.json";
/// Environment variable overriding the default plugin registry URL.
pub const ENV_REGISTRY_URL: &str = "CORVID_PLUGIN_REGISTRY_URL";
pub const FIRST_PARTY_GITHUB_OWNER: &str = "DosangGu";
pub const DEFAULT_STREAM_DECK_REPO: &str = "DosangGu/corvid";
pub const STREAM_DECK_TAG_PREFIX: &str = "stream-deck-v";
pub const STREAM_DECK_ASSET_PREFIX: &str = "app.corvid.streamdeck-";
pub const STREAM_DECK_ASSET_SUFFIX: &str = ".streamDeckPlugin";
pub const STREAM_DECK_MANIFEST_ENTRY: &str = "app.corvid.streamdeck.sdPlugin/manifest.json";
pub const STREAM_DECK_BUNDLE_UUID: &str = "app.corvid.streamdeck";

/// Provenance label displayed during install disclosure and consent prompts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginOrigin {
    FirstParty,
    External,
}

impl PluginOrigin {
    pub fn label(self) -> &'static str {
        match self {
            Self::FirstParty => "First-party",
            Self::External => "External",
        }
    }
}

pub fn is_first_party_github_owner(owner: &str) -> bool {
    owner.eq_ignore_ascii_case(FIRST_PARTY_GITHUB_OWNER)
}

pub fn classify_github_owner(owner: &str) -> PluginOrigin {
    if is_first_party_github_owner(owner) {
        PluginOrigin::FirstParty
    } else {
        PluginOrigin::External
    }
}

pub fn is_first_party_registry_url(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url.trim()) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let pages_host = format!(
        "{}.github.io",
        FIRST_PARTY_GITHUB_OWNER.to_ascii_lowercase()
    );
    if host.eq_ignore_ascii_case(&pages_host) {
        return parsed
            .path_segments()
            .is_some_and(|mut s| s.next().is_some_and(|seg| !seg.is_empty()));
    }
    if !matches!(host, "github.com" | "raw.githubusercontent.com") {
        return false;
    }
    parsed
        .path_segments()
        .and_then(|mut s| s.next())
        .is_some_and(is_first_party_github_owner)
}

pub fn ensure_first_party_github_repo(parsed: &ParsedGitHubRepo) -> Result<()> {
    ensure!(
        is_first_party_github_owner(&parsed.owner),
        "only first-party ({FIRST_PARTY_GITHUB_OWNER}/*) plugin repositories are allowed"
    );
    Ok(())
}

pub fn validate_registry_url(url: &str) -> Result<()> {
    const ERR: &str = "invalid plugin registry URL (must be a clean https:// URL)";
    let trimmed = url.trim();
    ensure!(
        !trimmed.is_empty()
            && !trimmed.contains('\\')
            && !trimmed.contains('?')
            && !trimmed.contains('#')
            && !trimmed.contains("/..")
            && !trimmed.contains("/./")
            && !trimmed.to_ascii_lowercase().contains("%2e")
            && !trimmed.to_ascii_lowercase().contains("%2f")
            && !trimmed.to_ascii_lowercase().contains("%5c"),
        "{ERR}"
    );
    let parsed = url::Url::parse(trimmed).context(ERR)?;
    ensure!(
        parsed.scheme() == "https"
            && parsed.host_str().is_some_and(|h| !h.is_empty())
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.query().is_none()
            && parsed.fragment().is_none(),
        "{ERR}"
    );
    let segments: Vec<&str> = parsed.path_segments().context(ERR)?.collect();
    ensure!(
        !segments.is_empty()
            && segments
                .iter()
                .all(|seg| !seg.is_empty() && *seg != "." && *seg != ".."),
        "{ERR}"
    );
    Ok(())
}

pub fn ensure_first_party_registry_url(url: &str) -> Result<()> {
    validate_registry_url(url)?;
    ensure!(
        is_first_party_registry_url(url),
        "only first-party ({FIRST_PARTY_GITHUB_OWNER}/*) plugin registries are allowed"
    );
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedGitHubRepo {
    pub owner: String,
    pub repo: String,
    pub tag: Option<String>,
}

impl ParsedGitHubRepo {
    pub fn slug(&self) -> String {
        format!("{}/{}", self.owner, self.repo)
    }
}

const MAX_REGISTRY_BYTES: u64 = 2 * 1024 * 1024;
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
pub struct CatalogReleaseAsset {
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogReleaseEntry {
    pub version: String,
    pub tag: String,
    pub min_corvid_version: String,
    #[serde(default)]
    pub max_corvid_version: Option<String>,
    #[serde(default)]
    pub permissions: BTreeSet<PluginPermission>,
    #[serde(default)]
    pub assets: BTreeMap<String, CatalogReleaseAsset>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogPluginEntry {
    pub id: String,
    pub name: String,
    pub description: String,
    pub publisher: String,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub latest_version: Option<String>,
    #[serde(default)]
    pub scope: BTreeSet<PluginScope>,
    #[serde(default)]
    pub permissions: BTreeSet<PluginPermission>,
    #[serde(default)]
    pub provides: BTreeSet<String>,
    #[serde(default)]
    pub requires: BTreeSet<String>,
    #[serde(default)]
    pub recommended: bool,
    #[serde(default)]
    pub releases: Vec<CatalogReleaseEntry>,
    #[serde(default)]
    pub homepage: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubRelease {
    pub tag_name: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub assets: Vec<ReleaseAsset>,
}

#[derive(Clone, Debug)]
pub struct PreparedStreamDeckBundle {
    pub tag_name: String,
    pub version: String,
    pub asset_name: String,
    pub sha256: String,
    pub bytes: Vec<u8>,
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
    pub origin: PluginOrigin,
    pub source: PluginInstallSource,
}

#[derive(Clone, Debug)]
pub struct AvailablePluginUpdate {
    pub plugin_id: String,
    pub current_version: String,
    pub next_version: String,
    pub origin: PluginOrigin,
    pub source: PluginInstallSource,
    pub prepared: PreparedPluginPackage,
}

pub fn parse_github_repo(input: &str) -> Result<ParsedGitHubRepo> {
    let mut trimmed = input.trim();
    ensure!(
        !trimmed.is_empty(),
        "enter a GitHub repository ('owner/repo') or URL"
    );
    if let Some(rest) = trimmed.strip_prefix("https://") {
        trimmed = rest
            .strip_prefix("github.com/")
            .or_else(|| rest.strip_prefix("www.github.com/"))
            .context("only https://github.com/<owner>/<repo> URLs are supported")?;
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        trimmed = rest
            .strip_prefix("github.com/")
            .or_else(|| rest.strip_prefix("www.github.com/"))
            .context("only github.com/<owner>/<repo> URLs are supported")?;
    } else if let Some(rest) = trimmed
        .strip_prefix("github.com/")
        .or_else(|| trimmed.strip_prefix("www.github.com/"))
    {
        trimmed = rest;
    }

    let without_fragment = trimmed.split('#').next().unwrap_or(trimmed);
    let without_query = without_fragment
        .split('?')
        .next()
        .unwrap_or(without_fragment);
    let clean = without_query.trim_matches('/');
    let segments: Vec<&str> = clean.split('/').filter(|s| !s.is_empty()).collect();
    ensure!(
        segments.len() >= 2,
        "repository must be in 'owner/repo' or 'https://github.com/owner/repo' format"
    );

    let owner = segments[0];
    let repo = segments[1].strip_suffix(".git").unwrap_or(segments[1]);
    ensure!(
        valid_repo_segment(owner) && valid_repo_segment(repo),
        "invalid GitHub repository '{owner}/{repo}'"
    );

    let tag = match segments.get(2..) {
        Some([]) | None => None,
        Some(["releases"]) | Some(["releases", "latest"]) => None,
        Some(["releases", "tag", tag]) => {
            ensure!(valid_release_tag(tag), "invalid release tag '{tag}'");
            Some((*tag).to_owned())
        }
        _ => bail!("unsupported GitHub URL path; use 'https://github.com/{owner}/{repo}'"),
    };

    Ok(ParsedGitHubRepo {
        owner: owner.to_owned(),
        repo: repo.to_owned(),
        tag,
    })
}

fn valid_release_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag.len() <= 128
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'))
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

pub fn effective_registry_url(url_override: Option<&str>) -> String {
    let env_url = std::env::var(ENV_REGISTRY_URL).ok();
    url_override
        .or(env_url.as_deref())
        .unwrap_or(DEFAULT_REGISTRY_URL)
        .trim()
        .to_owned()
}

pub fn fetch_registry(url_override: Option<&str>) -> Result<RegistryIndex> {
    let url = effective_registry_url(url_override);
    validate_registry_url(&url)?;
    let bytes = download_https_bytes(&url, MAX_REGISTRY_BYTES)?;
    let index: RegistryIndex = serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid plugin registry JSON from {url}"))?;
    ensure!(
        matches!(index.schema_version, 1 | 2),
        "unsupported plugin registry schema_version {}",
        index.schema_version
    );
    Ok(index)
}

pub fn fetch_github_release(repo: &str, tag: Option<&str>) -> Result<GitHubRelease> {
    let parsed = parse_github_repo(repo)?;
    let effective_tag = tag.or(parsed.tag.as_deref());
    let url = match effective_tag {
        Some(tag) => {
            ensure!(valid_release_tag(tag), "invalid release tag '{tag}'");
            format!(
                "https://api.github.com/repos/{}/{}/releases/tags/{tag}",
                parsed.owner, parsed.repo
            )
        }
        None => format!(
            "https://api.github.com/repos/{}/{}/releases/latest",
            parsed.owner, parsed.repo
        ),
    };
    let bytes = download_https_bytes(&url, MAX_RELEASE_JSON_BYTES).map_err(|err| {
        if err.to_string().contains("HTTP 404") {
            anyhow::anyhow!(
                "No published GitHub Release found for '{}/{}'.",
                parsed.owner,
                parsed.repo
            )
        } else {
            err
        }
    })?;
    serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid GitHub release JSON from {url}"))
}

#[derive(Deserialize)]
struct GitHubSearchResponse {
    #[serde(default)]
    items: Vec<GitHubSearchRepo>,
}

#[derive(Deserialize)]
struct GitHubSearchRepo {
    full_name: String,
    name: String,
    #[serde(default)]
    description: Option<String>,
    owner: GitHubSearchOwner,
    #[serde(default)]
    html_url: Option<String>,
}

#[derive(Deserialize)]
struct GitHubSearchOwner {
    login: String,
}

pub fn search_github_plugins(query: &str) -> Result<Vec<CatalogPluginEntry>> {
    let terms: Vec<&str> = query
        .split_whitespace()
        .filter(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
        .take(5)
        .collect();
    let q = if terms.is_empty() {
        "topic:corvid-plugin".to_owned()
    } else {
        format!("topic:corvid-plugin+{}", terms.join("+"))
    };
    let url = format!("https://api.github.com/search/repositories?q={q}&sort=stars&per_page=10");
    let bytes = download_https_bytes(&url, MAX_RELEASE_JSON_BYTES)?;
    let response: GitHubSearchResponse =
        serde_json::from_slice(&bytes).context("invalid GitHub repository search JSON")?;
    Ok(response
        .items
        .into_iter()
        .map(|item| CatalogPluginEntry {
            id: item.full_name.clone(),
            name: item.name,
            description: item
                .description
                .unwrap_or_else(|| "GitHub plugin repository".to_owned()),
            publisher: item.owner.login,
            repo: item.full_name,
            latest_version: None,
            scope: BTreeSet::new(),
            permissions: BTreeSet::new(),
            provides: BTreeSet::new(),
            requires: BTreeSet::new(),
            recommended: false,
            releases: Vec::new(),
            homepage: item.html_url,
        })
        .collect())
}

fn core_version_tuple(raw: &str) -> Result<(u64, u64, u64)> {
    let v = semver::Version::parse(raw.trim())
        .with_context(|| format!("invalid SemVer version '{raw}'"))?;
    Ok((v.major, v.minor, v.patch))
}

fn select_asset_for_target<'a>(
    assets: &'a BTreeMap<String, CatalogReleaseAsset>,
    target_triple: &str,
) -> Option<&'a CatalogReleaseAsset> {
    if let Some(asset) = assets.get(target_triple) {
        return Some(asset);
    }
    target_triple
        .strip_suffix("-musl")
        .and_then(|prefix| assets.get(&format!("{prefix}-gnu")))
}

pub fn select_compatible_release<'a>(
    entry: &'a CatalogPluginEntry,
    corvid_version: &str,
    target_triple: &str,
) -> Result<(&'a CatalogReleaseEntry, &'a CatalogReleaseAsset)> {
    let cur = core_version_tuple(corvid_version)?;
    let mut best: Option<(
        semver::Version,
        &'a CatalogReleaseEntry,
        &'a CatalogReleaseAsset,
    )> = None;

    for release in &entry.releases {
        let Ok(ver) = semver::Version::parse(release.version.trim()) else {
            continue;
        };
        let Ok(min_ver) = core_version_tuple(&release.min_corvid_version) else {
            continue;
        };
        if cur < min_ver {
            continue;
        }
        if let Some(max_raw) = release.max_corvid_version.as_deref() {
            let Ok(max_ver) = core_version_tuple(max_raw) else {
                continue;
            };
            if cur > max_ver {
                continue;
            }
        }
        let Some(asset) = select_asset_for_target(&release.assets, target_triple) else {
            continue;
        };
        let replace = best.as_ref().is_none_or(|(best_ver, _, _)| ver > *best_ver);
        if replace {
            best = Some((ver, release, asset));
        }
    }

    best.map(|(_, release, asset)| (release, asset))
        .with_context(|| {
            format!(
                "no release of '{}' is compatible with Corvid {} for target '{}'",
                entry.id, corvid_version, target_triple
            )
        })
}

pub fn resolve_catalog_dependencies<'a>(
    index: &'a RegistryIndex,
    plugin_id: &str,
    installed_provides: &BTreeSet<String>,
) -> Vec<&'a CatalogPluginEntry> {
    let mut ordered = Vec::new();
    let mut visiting = BTreeSet::new();
    let mut visited = BTreeSet::new();
    let mut available_provides = installed_provides.clone();

    fn visit<'a>(
        index: &'a RegistryIndex,
        target_id: &str,
        visiting: &mut BTreeSet<String>,
        visited: &mut BTreeSet<String>,
        available_provides: &mut BTreeSet<String>,
        ordered: &mut Vec<&'a CatalogPluginEntry>,
    ) {
        if visited.contains(target_id) || !visiting.insert(target_id.to_owned()) {
            return;
        }
        if let Some(entry) = index.plugins.iter().find(|p| p.id == target_id) {
            for req in &entry.requires {
                if available_provides.contains(req) {
                    continue;
                }
                if let Some(provider) = index
                    .plugins
                    .iter()
                    .find(|cand| cand.id != entry.id && cand.provides.contains(req))
                {
                    visit(
                        index,
                        &provider.id,
                        visiting,
                        visited,
                        available_provides,
                        ordered,
                    );
                    available_provides.extend(provider.provides.iter().cloned());
                }
            }
            ordered.push(entry);
            available_provides.extend(entry.provides.iter().cloned());
        }
        visiting.remove(target_id);
        visited.insert(target_id.to_owned());
    }

    visit(
        index,
        plugin_id,
        &mut visiting,
        &mut visited,
        &mut available_provides,
        &mut ordered,
    );
    ordered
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

pub fn select_latest_stream_deck_release(
    releases: &[GitHubRelease],
) -> Result<(&GitHubRelease, semver::Version, ReleaseAsset, ReleaseAsset)> {
    let mut best_stable: Option<(&GitHubRelease, semver::Version, ReleaseAsset, ReleaseAsset)> =
        None;
    let mut best_pre: Option<(&GitHubRelease, semver::Version, ReleaseAsset, ReleaseAsset)> = None;

    for release in releases {
        if release.draft {
            continue;
        }
        let Some(raw_version) = release.tag_name.strip_prefix(STREAM_DECK_TAG_PREFIX) else {
            continue;
        };
        let Ok(version) = semver::Version::parse(raw_version) else {
            continue;
        };
        let Some(asset) = release.assets.iter().find(|asset| {
            asset.name.starts_with(STREAM_DECK_ASSET_PREFIX)
                && asset.name.ends_with(STREAM_DECK_ASSET_SUFFIX)
        }) else {
            continue;
        };
        let per_asset_sha = format!("{}.sha256", asset.name);
        let Some(checksums) = release
            .assets
            .iter()
            .find(|candidate| candidate.name == "SHA256SUMS")
            .or_else(|| {
                release
                    .assets
                    .iter()
                    .find(|candidate| candidate.name == per_asset_sha)
            })
        else {
            continue;
        };

        let slot = if version.pre.is_empty() {
            &mut best_stable
        } else {
            &mut best_pre
        };
        let replace = slot
            .as_ref()
            .is_none_or(|(_, best_ver, _, _)| version > *best_ver);
        if replace {
            *slot = Some((release, version, asset.clone(), checksums.clone()));
        }
    }

    best_stable
        .or(best_pre)
        .context("No published Stream Deck plugin release (stream-deck-v*) found.")
}

pub fn verify_stream_deck_archive(bytes: &[u8], expected_sha256: &str) -> Result<()> {
    let normalized = expected_sha256.to_ascii_lowercase();
    crate::installer::validate_sha256_hex(&normalized)?;
    ensure!(
        sha256_hex(bytes) == normalized,
        "downloaded Stream Deck plugin failed SHA-256 verification"
    );

    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .context("downloaded Stream Deck plugin is not a valid ZIP archive")?;
    let manifest_file = archive
        .by_name(STREAM_DECK_MANIFEST_ENTRY)
        .with_context(|| format!("archive is missing {STREAM_DECK_MANIFEST_ENTRY}"))?;
    let manifest: serde_json::Value = serde_json::from_reader(manifest_file)
        .with_context(|| format!("invalid JSON in {STREAM_DECK_MANIFEST_ENTRY}"))?;
    ensure!(
        manifest.get("UUID").and_then(serde_json::Value::as_str) == Some(STREAM_DECK_BUNDLE_UUID),
        "Stream Deck manifest UUID does not match {STREAM_DECK_BUNDLE_UUID}"
    );
    Ok(())
}

pub fn download_and_verify_stream_deck_release(repo: &str) -> Result<PreparedStreamDeckBundle> {
    let parsed = parse_github_repo(repo)?;
    let url = format!(
        "https://api.github.com/repos/{}/{}/releases?per_page=30",
        parsed.owner, parsed.repo
    );
    let bytes = download_https_bytes(&url, MAX_RELEASE_JSON_BYTES)?;
    let releases: Vec<GitHubRelease> = serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid GitHub releases JSON from {url}"))?;
    let (release, version, asset, checksums_asset) = select_latest_stream_deck_release(&releases)?;
    ensure!(
        asset.size > 0 && asset.size <= MAX_PLUGIN_DOWNLOAD_BYTES,
        "Stream Deck asset '{}' size {} exceeds limit",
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
    verify_stream_deck_archive(&archive_bytes, &expected_sha256)?;

    Ok(PreparedStreamDeckBundle {
        tag_name: release.tag_name.clone(),
        version: version.to_string(),
        asset_name: asset.name,
        sha256: expected_sha256,
        bytes: archive_bytes,
    })
}

pub fn download_and_verify_release(
    repo: &str,
    tag: Option<&str>,
    target_triple: &str,
) -> Result<PreparedPluginPackage> {
    let parsed = parse_github_repo(repo)?;
    let origin = classify_github_owner(&parsed.owner);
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
    let slug = parsed.slug();
    let source = PluginInstallSource::GitHubRepo {
        repo: slug.clone(),
        installed_version: manifest.version.clone(),
        installed_tag: Some(release.tag_name.clone()),
    };

    Ok(PreparedPluginPackage {
        repo: slug,
        tag_name: release.tag_name,
        asset_name: asset.name,
        sha256: expected_sha256,
        archive_bytes,
        manifest,
        origin,
        source,
    })
}

pub fn download_and_verify_catalog_release(
    registry_url: &str,
    entry: &CatalogPluginEntry,
    corvid_version: &str,
    target_triple: &str,
) -> Result<PreparedPluginPackage> {
    if entry.releases.is_empty() {
        ensure!(
            !entry.repo.is_empty(),
            "catalog entry '{}' has neither releases nor a GitHub repository",
            entry.id
        );
        return download_and_verify_release(&entry.repo, None, target_triple);
    }

    let (release, asset) = select_compatible_release(entry, corvid_version, target_triple)?;
    ensure!(
        asset.url.starts_with("https://"),
        "plugin asset URL must use HTTPS"
    );
    ensure!(
        asset.size == 0 || asset.size <= MAX_PLUGIN_DOWNLOAD_BYTES,
        "plugin asset '{}' size {} exceeds limit",
        asset.url,
        asset.size
    );
    let expected_sha256 = asset.sha256.to_ascii_lowercase();
    crate::installer::validate_sha256_hex(&expected_sha256)?;

    let archive_bytes = download_https_bytes(&asset.url, MAX_PLUGIN_DOWNLOAD_BYTES)?;
    if asset.size > 0 {
        ensure!(
            archive_bytes.len() as u64 == asset.size,
            "downloaded plugin archive '{}' size mismatch",
            asset.url
        );
    }
    ensure!(
        sha256_hex(&archive_bytes) == expected_sha256,
        "downloaded plugin archive '{}' failed SHA-256 verification",
        asset.url
    );

    let manifest =
        crate::installer::inspect_archive_manifest(&archive_bytes, &expected_sha256, false)?;
    ensure!(
        manifest.id == entry.id,
        "archive plugin id '{}' does not match catalog entry '{}'",
        manifest.id,
        entry.id
    );

    let origin = if is_first_party_registry_url(registry_url) {
        PluginOrigin::FirstParty
    } else {
        PluginOrigin::External
    };
    let asset_name = asset.url.rsplit('/').next().unwrap_or(&entry.id).to_owned();
    let source = PluginInstallSource::Registry {
        registry_url: registry_url.to_owned(),
        plugin_id: entry.id.clone(),
        installed_version: manifest.version.clone(),
        installed_tag: Some(release.tag.clone()),
    };

    Ok(PreparedPluginPackage {
        repo: if entry.repo.is_empty() {
            registry_url.to_owned()
        } else {
            entry.repo.clone()
        },
        tag_name: release.tag.clone(),
        asset_name,
        sha256: expected_sha256,
        archive_bytes,
        manifest,
        origin,
        source,
    })
}

pub fn check_plugin_update(
    plugin_id: &str,
    current_version: &str,
    source: &PluginInstallSource,
    corvid_version: &str,
    target_triple: &str,
) -> Result<Option<AvailablePluginUpdate>> {
    let cur_semver = semver::Version::parse(current_version.trim())
        .with_context(|| format!("invalid current version '{current_version}'"))?;

    let prepared = match source {
        PluginInstallSource::Registry { registry_url, .. } => {
            let index = fetch_registry(Some(registry_url))?;
            let entry = index
                .plugins
                .iter()
                .find(|entry| entry.id == plugin_id)
                .with_context(|| {
                    format!("plugin '{plugin_id}' is no longer listed in {registry_url}")
                })?;
            download_and_verify_catalog_release(registry_url, entry, corvid_version, target_triple)?
        }
        PluginInstallSource::GitHubRepo { repo, .. } => {
            download_and_verify_release(repo, None, target_triple)?
        }
        PluginInstallSource::Local => return Ok(None),
    };

    let next_semver = semver::Version::parse(prepared.manifest.version.trim())?;
    if next_semver <= cur_semver {
        return Ok(None);
    }

    Ok(Some(AvailablePluginUpdate {
        plugin_id: plugin_id.to_owned(),
        current_version: current_version.to_owned(),
        next_version: prepared.manifest.version.clone(),
        origin: prepared.origin,
        source: prepared.source.clone(),
        prepared,
    }))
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
    cmd.args(["--disable", "--globoff", "--path-as-is"]);
    if url.starts_with("https://api.github.com/") {
        cmd.args(["--header", "Accept: application/vnd.github+json"]);
    }
    let output = cmd
        .args([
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
            "--write-out",
            "%{http_code}",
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
        "network request failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let status: u16 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .unwrap_or(0);
    match status {
        200..=299 => {}
        404 => bail!("resource not found (HTTP 404)"),
        403 | 429 => {
            bail!("GitHub rate limit or access restriction (HTTP {status}). Try again later.")
        }
        other => bail!("download failed (HTTP {other})"),
    }
    let bytes = std::fs::read(temp.path())?;
    ensure!(bytes.len() as u64 <= limit, "download exceeds size limit");
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_github_repos_and_selects_matching_asset() {
        assert!(parse_github_repo("invalid").is_err());
        assert!(parse_github_repo("a/b/c").is_err());
        assert!(parse_github_repo("../evil").is_err());

        let p1 = parse_github_repo("DosangGu/sample").unwrap();
        assert_eq!(p1.slug(), "DosangGu/sample");
        assert_eq!(p1.tag, None);

        let p2 = parse_github_repo("https://github.com/DosangGu/sample.git/").unwrap();
        assert_eq!(p2.slug(), "DosangGu/sample");
        assert_eq!(p2.tag, None);

        let p3 = parse_github_repo("https://github.com/DosangGu/sample/releases/tag/v1.2.3?foo=1")
            .unwrap();
        assert_eq!(p3.slug(), "DosangGu/sample");
        assert_eq!(p3.tag.as_deref(), Some("v1.2.3"));

        let p4 = parse_github_repo("github.com/DosangGu/sample/releases/latest").unwrap();
        assert_eq!(p4.slug(), "DosangGu/sample");
        assert_eq!(p4.tag, None);

        assert!(parse_github_repo("https://gitlab.com/DosangGu/sample").is_err());
        assert!(parse_github_repo("https://github.com/DosangGu/sample/issues").is_err());

        let release = GitHubRelease {
            tag_name: "v0.1.0".into(),
            draft: false,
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
    }

    #[test]
    fn validates_open_registry_urls_and_classifies_origins() {
        assert_eq!(classify_github_owner("DosangGu"), PluginOrigin::FirstParty);
        assert_eq!(classify_github_owner("dosanggu"), PluginOrigin::FirstParty);
        assert_eq!(classify_github_owner("thirdparty"), PluginOrigin::External);

        assert!(validate_registry_url(DEFAULT_REGISTRY_URL).is_ok());
        assert!(validate_registry_url("https://plugins.example.com/registry.json").is_ok());
        assert!(is_first_party_registry_url(DEFAULT_REGISTRY_URL));
        assert!(is_first_party_registry_url(
            "https://github.com/DosangGu/corvid/releases/download/plugin-registry/registry.json"
        ));
        assert!(!is_first_party_registry_url(
            "https://evil.github.io/corvid/registry.json"
        ));
        assert!(!is_first_party_registry_url(
            "https://plugins.example.com/registry.json"
        ));

        assert!(validate_registry_url("http://plugins.example.com/registry.json").is_err());
        assert!(validate_registry_url("https://user@example.com/registry.json").is_err());
        assert!(validate_registry_url("https://example.com/../registry.json").is_err());
        assert!(validate_registry_url("https://example.com/%2e%2e/registry.json").is_err());
        assert!(validate_registry_url("https://example.com/registry.json?foo=1").is_err());
    }

    #[test]
    fn selects_compatible_catalog_release_and_resolves_dependencies() {
        let index: RegistryIndex = serde_json::from_str(
            r#"{
                "schema_version": 2,
                "plugins": [
                    {
                        "id": "corvid.ai-agents",
                        "name": "AI Agents",
                        "description": "Base agent service",
                        "publisher": "corvid",
                        "provides": ["ai.agents.v1"],
                        "recommended": true,
                        "releases": [
                            {
                                "version": "0.1.0",
                                "tag": "plugin-ai-agents-v0.1.0",
                                "min_corvid_version": "0.24.0",
                                "max_corvid_version": "0.24.99",
                                "assets": {
                                    "x86_64-unknown-linux-musl": {
                                        "url": "https://example.com/ai-0.1.0.tar.gz",
                                        "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                                        "size": 100
                                    }
                                }
                            },
                            {
                                "version": "0.2.0",
                                "tag": "plugin-ai-agents-v0.2.0",
                                "min_corvid_version": "0.25.0",
                                "assets": {
                                    "x86_64-unknown-linux-musl": {
                                        "url": "https://example.com/ai-0.2.0.tar.gz",
                                        "sha256": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                                        "size": 200
                                    }
                                }
                            }
                        ]
                    },
                    {
                        "id": "corvid.agent-deck",
                        "name": "Agent Deck",
                        "description": "Deck UI",
                        "publisher": "corvid",
                        "requires": ["ai.agents.v1"],
                        "recommended": true,
                        "releases": [
                            {
                                "version": "0.1.0",
                                "tag": "plugin-agent-deck-v0.1.0",
                                "min_corvid_version": "0.24.0",
                                "assets": {
                                    "x86_64-unknown-linux-gnu": {
                                        "url": "https://example.com/deck-0.1.0.tar.gz",
                                        "sha256": "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
                                        "size": 300
                                    }
                                }
                            }
                        ]
                    }
                ]
            }"#,
        )
        .unwrap();

        let ai = &index.plugins[0];
        let (r_old, _) =
            select_compatible_release(ai, "0.24.5", "x86_64-unknown-linux-musl").unwrap();
        assert_eq!(r_old.version, "0.1.0");
        let (r_new, _) =
            select_compatible_release(ai, "0.25.0", "x86_64-unknown-linux-musl").unwrap();
        assert_eq!(r_new.version, "0.2.0");

        // Linux -musl target falls back to -gnu asset when -musl is absent.
        let deck = &index.plugins[1];
        let (r_deck, _) =
            select_compatible_release(deck, "0.24.5", "x86_64-unknown-linux-musl").unwrap();
        assert_eq!(r_deck.version, "0.1.0");

        // Dependency resolution places provider before consumer.
        let plan = resolve_catalog_dependencies(&index, "corvid.agent-deck", &BTreeSet::new());
        let ids: Vec<&str> = plan.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids, vec!["corvid.ai-agents", "corvid.agent-deck"]);

        let already_installed = BTreeSet::from(["ai.agents.v1".to_owned()]);
        let plan2 = resolve_catalog_dependencies(&index, "corvid.agent-deck", &already_installed);
        let ids2: Vec<&str> = plan2.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(ids2, vec!["corvid.agent-deck"]);
    }

    #[test]
    fn selects_latest_stream_deck_release_and_verifies_archive() {
        use std::io::Write as _;

        let release = |tag: &str, draft: bool, asset_name: &str, sha_name: &str| GitHubRelease {
            tag_name: tag.to_owned(),
            draft,
            assets: vec![
                ReleaseAsset {
                    name: asset_name.to_owned(),
                    browser_download_url: format!("https://example.com/{asset_name}"),
                    size: 123,
                },
                ReleaseAsset {
                    name: sha_name.to_owned(),
                    browser_download_url: format!("https://example.com/{sha_name}"),
                    size: 64,
                },
            ],
        };
        let releases = vec![
            release("v0.26.0", false, "corvid.tar.gz", "corvid.tar.gz.sha256"),
            release(
                "stream-deck-v0.3.0",
                true,
                "app.corvid.streamdeck-0.3.0.streamDeckPlugin",
                "SHA256SUMS",
            ),
            release(
                "stream-deck-v0.2.0-rc.1",
                false,
                "app.corvid.streamdeck-0.2.0-rc.1.streamDeckPlugin",
                "SHA256SUMS",
            ),
            release(
                "stream-deck-v0.1.0",
                false,
                "app.corvid.streamdeck-0.1.0.streamDeckPlugin",
                "app.corvid.streamdeck-0.1.0.streamDeckPlugin.sha256",
            ),
        ];

        let (selected, version, asset, checksum) =
            select_latest_stream_deck_release(&releases).unwrap();
        assert_eq!(selected.tag_name, "stream-deck-v0.1.0");
        assert_eq!(version, semver::Version::new(0, 1, 0));
        assert_eq!(asset.name, "app.corvid.streamdeck-0.1.0.streamDeckPlugin");
        assert_eq!(
            checksum.name,
            "app.corvid.streamdeck-0.1.0.streamDeckPlugin.sha256"
        );

        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut buf);
            let options = zip::write::SimpleFileOptions::default();
            writer
                .start_file(STREAM_DECK_MANIFEST_ENTRY, options)
                .unwrap();
            writer
                .write_all(br#"{"UUID":"app.corvid.streamdeck","Version":"0.1.0.0"}"#)
                .unwrap();
            writer.finish().unwrap();
        }
        let valid_bytes = buf.into_inner();
        let valid_sha = sha256_hex(&valid_bytes);
        verify_stream_deck_archive(&valid_bytes, &valid_sha).unwrap();
        assert!(verify_stream_deck_archive(&valid_bytes, &"0".repeat(64)).is_err());

        let mut missing_buf = std::io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut missing_buf);
            let options = zip::write::SimpleFileOptions::default();
            writer.start_file("other/file.txt", options).unwrap();
            writer.write_all(b"nope").unwrap();
            writer.finish().unwrap();
        }
        let missing_bytes = missing_buf.into_inner();
        let missing_sha = sha256_hex(&missing_bytes);
        assert!(verify_stream_deck_archive(&missing_bytes, &missing_sha).is_err());
    }
}
