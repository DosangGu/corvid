//! Locate and install the standalone daemon for the client release.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use corvid_protocol::unix::RuntimeDir as StateDirectory;
#[cfg(windows)]
use corvid_protocol::windows::StateDirectory;

use crate::{Product, RELEASES, download, layout, version};

const MAX_DAEMON_BYTES: u64 = 32 * 1024 * 1024;

pub const EXECUTABLE: &str = if cfg!(windows) {
    "corvidd.exe"
} else {
    "corvidd"
};

/// Resolve bundled and managed daemons without making a network request.
pub fn find(client: &Path, state: &Path, client_version: &str) -> Result<Option<PathBuf>> {
    if let Some(bundled) = layout::bundled_daemon(client)? {
        return Ok(Some(bundled));
    }

    let directory = install_directory(state, client_version)?;
    match fs::symlink_metadata(&directory) {
        Ok(_) => {
            let _private = StateDirectory::open(&directory)?;
            installed(&directory)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("locating the installed Corvid daemon"),
    }
}

/// Resolve a bundled or installed managed daemon whose version is at least
/// `min_compatible_version`, preferring `target_version` and otherwise picking
/// the highest compatible installed version.
pub fn find_compatible(
    client: &Path,
    state: &Path,
    min_compatible_version: &str,
    target_version: &str,
) -> Result<Option<PathBuf>> {
    if let Some(bundled) = layout::bundled_daemon(client)? {
        return Ok(Some(bundled));
    }

    let min_version = version(min_compatible_version)?;
    let exact_dir = install_directory(state, target_version)?;
    if let Ok(Some(binary)) = open_installed(&exact_dir) {
        return Ok(Some(binary));
    }

    Ok(scan_installed(state, Some(&min_version))?.map(|(_, path)| path))
}

/// Return the highest SemVer-precedence managed daemon installed under `state/daemon-bin`.
pub fn highest_installed(state: &Path) -> Result<Option<(semver::Version, PathBuf)>> {
    scan_installed(state, None)
}

fn scan_installed(
    state: &Path,
    min_version: Option<&semver::Version>,
) -> Result<Option<(semver::Version, PathBuf)>> {
    let target = crate::target(Product::Tui)?;
    let root = state.join("daemon-bin");
    match fs::symlink_metadata(&root) {
        Ok(_) => {
            let _private = StateDirectory::open(&root)?;
        }
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("locating installed Corvid daemons"),
    }

    let mut best: Option<(semver::Version, PathBuf)> = None;
    for entry in fs::read_dir(&root).context("reading installed Corvid daemon versions")? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(candidate_version) = version(&name) else {
            continue;
        };
        if min_version.is_some_and(|min| candidate_version.cmp_precedence(min).is_lt()) {
            continue;
        }
        let candidate_dir = entry.path().join(target);
        let Ok(Some(binary)) = open_installed(&candidate_dir) else {
            continue;
        };
        if best
            .as_ref()
            .is_none_or(|(best_ver, _)| candidate_version.cmp_precedence(best_ver).is_gt())
        {
            best = Some((candidate_version, binary));
        }
    }

    Ok(best)
}

fn open_installed(directory: &Path) -> Result<Option<PathBuf>> {
    match fs::symlink_metadata(directory) {
        Ok(_) => {
            let _private = StateDirectory::open(directory)?;
            installed(directory)
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("locating the installed Corvid daemon"),
    }
}

/// Install the matching release daemon into a private, versioned directory.
/// Callers obtain user consent before invoking this function.
pub fn install(state: &Path, client_version: &str) -> Result<PathBuf> {
    let directory = install_directory(state, client_version)?;
    let _private = StateDirectory::create_all(&directory)?;
    if let Some(binary) = installed(&directory)? {
        return Ok(binary);
    }

    let release =
        crate::check(Some(client_version)).context("finding the matching Corvid daemon release")?;
    let target = crate::target(Product::Tui)?;
    let suffix = if cfg!(windows) { ".exe" } else { "" };
    let name = format!("corvidd-{}-{target}{suffix}", release.version);
    let asset = release.asset(&name)?;
    ensure!(
        asset.size <= MAX_DAEMON_BYTES,
        "Corvid daemon exceeds the allowed size"
    );

    let temporary = tempfile::NamedTempFile::new_in(&directory)?;
    download::file(
        &format!("{RELEASES}/download/v{}/{name}", release.version),
        temporary.path(),
        asset.size,
    )?;
    download::verify_file(temporary.path(), asset.size, &asset.sha256)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o700))?;
    }
    temporary.as_file().sync_all()?;

    let path = directory.join(EXECUTABLE);
    match temporary.persist_noclobber(&path) {
        Ok(_) => Ok(path),
        Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {
            let binary =
                installed(&directory)?.context("concurrent daemon installation disappeared")?;
            download::verify_file(&binary, asset.size, &asset.sha256)?;
            Ok(binary)
        }
        Err(error) => Err(error.error).context("publishing the Corvid daemon"),
    }
}

pub fn install_directory(state: &Path, client_version: &str) -> Result<PathBuf> {
    Ok(state
        .join("daemon-bin")
        .join(version(client_version)?.to_string())
        .join(crate::target(Product::Tui)?))
}

fn installed(directory: &Path) -> Result<Option<PathBuf>> {
    let path = directory.join(EXECUTABLE);
    match fs::symlink_metadata(&path) {
        Ok(metadata) => {
            ensure!(
                metadata.is_file() && !metadata.file_type().is_symlink(),
                "installed daemon must be a regular file"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                ensure!(
                    metadata.permissions().mode() & 0o777 == 0o700,
                    "installed daemon must be private and executable"
                );
            }
            Ok(Some(path))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("checking the installed Corvid daemon"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_fake_daemon(state: &Path, ver: &str) -> Result<PathBuf> {
        let dir = install_directory(state, ver)?;
        let _private = StateDirectory::create_all(&dir)?;
        let path = dir.join(EXECUTABLE);
        fs::write(&path, b"daemon")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        }
        Ok(path)
    }

    #[test]
    fn find_compatible_prefers_exact_target_then_highest_compatible_version() -> Result<()> {
        let temp = tempfile::tempdir_in(std::env::home_dir().context("locating home directory")?)?;
        let client = temp.path().join("bin").join("corvid");
        let state = temp.path().join("state");
        let _private = StateDirectory::create_all(&state.join("daemon-bin"))?;

        // Ignore incompatible old version, non-semver dir, and missing target dir.
        write_fake_daemon(&state, "0.1.3")?;
        fs::create_dir_all(state.join("daemon-bin").join("not-a-version"))?;
        fs::create_dir_all(state.join("daemon-bin").join("0.9.0"))?;

        assert_eq!(find_compatible(&client, &state, "0.1.4", "0.10.1")?, None);

        let v015 = write_fake_daemon(&state, "0.1.5")?;
        let v090 = write_fake_daemon(&state, "0.9.0")?;
        assert_eq!(
            find_compatible(&client, &state, "0.1.4", "0.10.1")?,
            Some(v090.clone())
        );

        let exact = write_fake_daemon(&state, "0.10.1")?;
        assert_eq!(
            find_compatible(&client, &state, "0.1.4", "0.10.1")?,
            Some(exact)
        );
        // Ensure older version is still picked if exact is absent for a newer target.
        assert_eq!(
            find_compatible(&client, &state, "0.1.4", "0.11.0")?,
            Some(install_directory(&state, "0.10.1")?.join(EXECUTABLE))
        );
        assert!(v015.exists());
        Ok(())
    }
}
