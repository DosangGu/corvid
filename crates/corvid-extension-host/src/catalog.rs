use std::collections::BTreeSet;
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::installer::{parse_sha256sums, sha256_hex};
use crate::manifest::{PluginManifest, PluginScope};
use crate::permissions::PluginPermission;

pub const DEFAULT_REGISTRY_URL: &str =
    "https://raw.githubusercontent.com/DosangGu/corvid/main/plugins/registry.json";
pub const ENV_REGISTRY_URL: &str = "CORVID_PLUGIN_REGISTRY_URL";
pub const FIRST_PARTY_GITHUB_OWNER: &str = "DosangGu";

pub fn is_first_party_github_owner(owner: &str) -> bool {
    owner.eq_ignore_ascii_case(FIRST_PARTY_GITHUB_OWNER)
}

pub fn ensure_first_party_github_repo(parsed: &ParsedGitHubRepo) -> Result<()> {
    ensure!(
        is_first_party_github_owner(&parsed.owner),
        "only first-party ({FIRST_PARTY_GITHUB_OWNER}/*) plugin repositories are allowed; third-party repositories are currently disabled"
    );
    Ok(())
}

pub fn ensure_first_party_registry_url(url: &str) -> Result<()> {
    const ERR: &str = "only first-party (DosangGu/*) plugin registries are allowed; third-party registries are currently disabled";
    let trimmed = url.trim();
    ensure!(
        !trimmed.contains('\\')
            && !trimmed.contains('?')
            && !trimmed.contains('#')
            && !trimmed.to_ascii_lowercase().contains("%2e")
            && !trimmed.to_ascii_lowercase().contains("%2f")
            && !trimmed.to_ascii_lowercase().contains("%5c"),
        "{ERR}"
    );
    let parsed = url::Url::parse(trimmed).context(ERR)?;
    ensure!(
        parsed.scheme() == "https"
            && parsed.host_str() == Some("raw.githubusercontent.com")
            && parsed.port().is_none()
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.query().is_none()
            && parsed.fragment().is_none(),
        "{ERR}"
    );
    let segments: Vec<&str> = parsed.path_segments().context(ERR)?.collect();
    ensure!(
        segments.len() >= 3
            && segments
                .iter()
                .all(|seg| !seg.is_empty() && *seg != "." && *seg != "..")
            && is_first_party_github_owner(segments[0]),
        "{ERR}"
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

pub fn fetch_registry(url_override: Option<&str>) -> Result<RegistryIndex> {
    let env_url = std::env::var(ENV_REGISTRY_URL).ok();
    let url = url_override
        .or(env_url.as_deref())
        .unwrap_or(DEFAULT_REGISTRY_URL);
    ensure_first_party_registry_url(url)?;
    let bytes = download_https_bytes(url, MAX_REGISTRY_BYTES)?;
    let mut index: RegistryIndex = serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid plugin registry JSON from {url}"))?;
    ensure!(
        index.schema_version == 1,
        "unsupported plugin registry schema_version {}",
        index.schema_version
    );
    index.plugins.retain(|entry| {
        parse_github_repo(&entry.repo)
            .is_ok_and(|parsed| is_first_party_github_owner(&parsed.owner))
    });
    Ok(index)
}

pub fn fetch_github_release(repo: &str, tag: Option<&str>) -> Result<GitHubRelease> {
    let parsed = parse_github_repo(repo)?;
    ensure_first_party_github_repo(&parsed)?;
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
        format!("user:{FIRST_PARTY_GITHUB_OWNER}+topic:corvid-plugin")
    } else {
        format!(
            "user:{FIRST_PARTY_GITHUB_OWNER}+topic:corvid-plugin+{}",
            terms.join("+")
        )
    };
    let url = format!("https://api.github.com/search/repositories?q={q}&sort=stars&per_page=10");
    let bytes = download_https_bytes(&url, MAX_RELEASE_JSON_BYTES)?;
    let response: GitHubSearchResponse =
        serde_json::from_slice(&bytes).context("invalid GitHub repository search JSON")?;
    Ok(response
        .items
        .into_iter()
        .filter(|item| is_first_party_github_owner(&item.owner.login))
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
            homepage: item.html_url,
        })
        .collect())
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
    let parsed = parse_github_repo(repo)?;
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
        repo: parsed.slug(),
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
        assert_eq!(
            validate_github_repo("DosangGu/sample").unwrap(),
            ("DosangGu", "sample")
        );
        assert!(validate_github_repo("invalid").is_err());
        assert!(validate_github_repo("a/b/c").is_err());
        assert!(validate_github_repo("../evil").is_err());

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

    #[test]
    fn enforces_first_party_github_repos_and_registries() {
        assert!(is_first_party_github_owner("DosangGu"));
        assert!(is_first_party_github_owner("dosanggu"));
        assert!(!is_first_party_github_owner("thirdparty"));

        let fp = parse_github_repo("DosangGu/sample").unwrap();
        assert!(ensure_first_party_github_repo(&fp).is_ok());

        let tp = parse_github_repo("thirdparty/sample").unwrap();
        assert!(ensure_first_party_github_repo(&tp).is_err());

        assert!(ensure_first_party_registry_url(DEFAULT_REGISTRY_URL).is_ok());
        assert!(
            ensure_first_party_registry_url(
                "https://raw.githubusercontent.com/dosanggu/corvid/main/plugins/registry.json"
            )
            .is_ok()
        );
        assert!(
            ensure_first_party_registry_url(
                "https://raw.githubusercontent.com/evil/corvid/main/plugins/registry.json"
            )
            .is_err()
        );
        assert!(ensure_first_party_registry_url("https://evil.com/registry.json").is_err());
        assert!(
            ensure_first_party_registry_url(
                "https://raw.githubusercontent.com/DosangGu/../evil/repo/main/registry.json"
            )
            .is_err()
        );
        assert!(
            ensure_first_party_registry_url(
                "https://raw.githubusercontent.com/DosangGu/%2e%2e/evil/repo/main/registry.json"
            )
            .is_err()
        );
        assert!(
            ensure_first_party_registry_url(
                "https://user@raw.githubusercontent.com/DosangGu/corvid/main/plugins/registry.json"
            )
            .is_err()
        );
        assert!(
            ensure_first_party_registry_url(
                "http://raw.githubusercontent.com/DosangGu/corvid/main/plugins/registry.json"
            )
            .is_err()
        );

        let release_err = fetch_github_release("thirdparty/plugin", None).unwrap_err();
        assert!(release_err.to_string().contains("first-party"));

        let registry_err = fetch_registry(Some("https://evil.com/registry.json")).unwrap_err();
        assert!(registry_err.to_string().contains("first-party"));
    }
}
