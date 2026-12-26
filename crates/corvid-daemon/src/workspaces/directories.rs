use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::runtime::executor::time::timeout;
use corvid_async::Semaphore;
use corvid_protocol::ProtocolFault;
use corvid_protocol::wire::{BrowseDirectories, DirectoryEntry, DirectoryListing};

const MAX_PATH: usize = 4096;
const MAX_ENTRIES: usize = 128;
const MAX_SCAN: usize = 8192;
const MAX_RESULT_BYTES: usize = 48 * 1024;
static QUERIES: Semaphore = Semaphore::new(4);

pub(crate) async fn browse(query: BrowseDirectories) -> Result<DirectoryListing, ProtocolFault> {
    perform(move || listing(query)).await
}

pub(crate) async fn resolve(input: String) -> Result<Vec<u8>, ProtocolFault> {
    perform(move || resolve_path(&input).map(|path| path.into_os_string().into_encoded_bytes()))
        .await
}

async fn perform<T: Send + 'static>(
    action: impl FnOnce() -> Result<T, ProtocolFault> + Send + 'static,
) -> Result<T, ProtocolFault> {
    let permit = QUERIES.try_acquire().ok_or_else(|| {
        ProtocolFault::new("DirectoryBusy", "Folder lookups are busy. Try again.")
    })?;
    timeout(
        Duration::from_secs(2),
        crate::runtime::executor::blocking(move || {
            let _permit = permit;
            action()
        }),
    )
    .await
    .map_err(|_| ProtocolFault::new("DirectoryTimeout", "Folder lookup timed out. Try again."))?
    .map_err(|_| ProtocolFault::new("DirectoryUnavailable", "Folder lookup failed."))?
}

fn resolve_path(input: &str) -> Result<PathBuf, ProtocolFault> {
    if input.is_empty() {
        return Err(invalid_path());
    }
    let path = absolute(input)?;
    let path = dunce::canonicalize(path).map_err(|error| inaccessible(&error))?;
    validate(&path)?;
    text_path(&path)?;
    Ok(path)
}

pub(crate) fn validate(path: &Path) -> Result<(), ProtocolFault> {
    if !fs::metadata(path)
        .map_err(|error| inaccessible(&error))?
        .is_dir()
    {
        return Err(ProtocolFault::new(
            "DirectoryNotFolder",
            "The selected path is not a folder on this host.",
        ));
    }
    #[cfg(unix)]
    nix::unistd::access(path, nix::unistd::AccessFlags::X_OK)
        .map_err(|error| inaccessible(&std::io::Error::from_raw_os_error(error as i32)))?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_TRAVERSE};
        fs::OpenOptions::new()
            .access_mode(FILE_TRAVERSE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .map_err(|error| inaccessible(&error))?;
    }
    Ok(())
}

fn home() -> Result<PathBuf, ProtocolFault> {
    std::env::home_dir()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| ProtocolFault::new("DirectoryUnavailable", "The host has no home folder."))
}

fn absolute(input: &str) -> Result<PathBuf, ProtocolFault> {
    if input.len() > MAX_PATH || input.chars().any(char::is_control) {
        return Err(invalid_path());
    }
    let path = Path::new(input);
    if path.is_absolute() {
        return Ok(path.to_owned());
    }
    // Windows drive-relative paths depend on process state. Require a full drive path.
    if matches!(
        path.components().next(),
        Some(std::path::Component::Prefix(_))
    ) {
        return Err(invalid_path());
    }
    if let Ok(relative) = path.strip_prefix("~") {
        Ok(home()?.join(relative))
    } else {
        Ok(home()?.join(path))
    }
}

fn listing(query: BrowseDirectories) -> Result<DirectoryListing, ProtocolFault> {
    if query.validate_only {
        return description(&resolve_path(&query.path)?);
    }
    let path = absolute(&query.path)?;
    let separator = query.path.ends_with(std::path::is_separator);
    let (directory, prefix) = if query.complete
        && !separator
        && query.path != "~"
        && !query.path.is_empty()
        && let (Some(parent), Some(name)) = (path.parent(), path.file_name())
    {
        (parent, name.to_str().unwrap_or_default())
    } else {
        (path.as_path(), "")
    };
    let directory = dunce::canonicalize(directory).map_err(|error| inaccessible(&error))?;
    validate(&directory)?;
    let mut listing = description(&directory)?;
    let prefix_lower = prefix.to_lowercase();
    let mut matches: Vec<(u8, String, DirectoryEntry)> = Vec::new();
    let mut entries = fs::read_dir(&directory).map_err(|error| inaccessible(&error))?;
    for entry in entries.by_ref().take(MAX_SCAN) {
        let entry = entry.map_err(|error| inaccessible(&error))?;
        let name = entry.file_name();
        let Some(name) = name
            .to_str()
            .filter(|name| !name.chars().any(char::is_control))
        else {
            continue;
        };
        let name_lower = if prefix.is_empty() {
            name.to_lowercase()
        } else {
            let lower = name.to_lowercase();
            let Some(rank) = match_rank_lower(name, &lower, prefix, &prefix_lower) else {
                continue;
            };
            let kind = entry.file_type().map_err(|error| inaccessible(&error))?;
            if !query.show_hidden && !prefix.starts_with('.') && hidden(name, &entry) {
                continue;
            }
            let path = entry.path();
            if !(kind.is_dir() || kind.is_symlink() && path.is_dir()) {
                continue;
            }
            let Ok(path) = text_path(&path) else { continue };
            matches.push((
                rank,
                lower,
                DirectoryEntry {
                    name: name.to_owned(),
                    path,
                },
            ));
            continue;
        };
        let kind = entry.file_type().map_err(|error| inaccessible(&error))?;
        if !query.show_hidden && !prefix.starts_with('.') && hidden(name, &entry) {
            continue;
        }
        let path = entry.path();
        if !(kind.is_dir() || kind.is_symlink() && path.is_dir()) {
            continue;
        }
        let Ok(path) = text_path(&path) else { continue };
        matches.push((
            0,
            name_lower,
            DirectoryEntry {
                name: name.to_owned(),
                path,
            },
        ));
    }
    let scan_truncated = entries.next().is_some();
    matches.sort_unstable_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.name.cmp(&b.2.name))
    });
    let mut bytes = 0;
    for (_, _, entry) in matches {
        bytes += entry.path.len() + entry.name.len() + 16;
        if listing.entries.len() == MAX_ENTRIES || bytes > MAX_RESULT_BYTES {
            listing.truncated = true;
            break;
        }
        listing.entries.push(entry);
    }
    listing.truncated |= scan_truncated;
    Ok(listing)
}

fn hidden(name: &str, _entry: &fs::DirEntry) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;
        if _entry
            .metadata()
            .is_ok_and(|metadata| metadata.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0)
        {
            return true;
        }
    }
    name.starts_with('.')
}

fn description(directory: &Path) -> Result<DirectoryListing, ProtocolFault> {
    Ok(DirectoryListing {
        directory: text_path(directory)?,
        parent: directory.parent().and_then(|parent| text_path(parent).ok()),
        home: home().and_then(|home| text_path(&home)).unwrap_or_default(),
        folder_name: directory
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned),
        ..Default::default()
    })
}

fn match_rank_lower(name: &str, name_lower: &str, prefix: &str, prefix_lower: &str) -> Option<u8> {
    if prefix.is_empty() || name.starts_with(prefix) {
        Some(0)
    } else if name_lower.starts_with(prefix_lower) {
        Some(1)
    } else if name_lower.contains(prefix_lower) {
        Some(2)
    } else {
        None
    }
}

#[cfg(test)]
fn match_rank(name: &str, prefix: &str) -> Option<u8> {
    if prefix.is_empty() {
        return Some(0);
    }
    let name_lower = name.to_lowercase();
    let prefix_lower = prefix.to_lowercase();
    match_rank_lower(name, &name_lower, prefix, &prefix_lower)
}

fn text_path(path: &Path) -> Result<String, ProtocolFault> {
    path.to_str()
        .filter(|path| path.len() <= MAX_PATH && !path.chars().any(char::is_control))
        .map(str::to_owned)
        .ok_or_else(invalid_path)
}

fn invalid_path() -> ProtocolFault {
    ProtocolFault::new(
        "InvalidDirectory",
        "Enter a valid folder path on this host.",
    )
}

fn inaccessible(error: &std::io::Error) -> ProtocolFault {
    use std::io::ErrorKind;
    let (code, detail) = match error.kind() {
        ErrorKind::NotFound => (
            "DirectoryNotFound",
            "The folder no longer exists on this host.",
        ),
        ErrorKind::NotADirectory => (
            "DirectoryNotFolder",
            "The selected path is not a folder on this host.",
        ),
        ErrorKind::PermissionDenied => (
            "DirectoryDenied",
            "Access to the folder was denied on this host.",
        ),
        _ => (
            "DirectoryUnavailable",
            "The host could not open the folder.",
        ),
    };
    ProtocolFault::new(code, detail)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(listing: &DirectoryListing) -> Vec<&str> {
        listing
            .entries
            .iter()
            .map(|entry| entry.name.as_str())
            .collect()
    }

    #[test]
    fn ranks_exact_prefix_then_case_insensitive_prefix_then_substring() {
        assert_eq!(match_rank("corvid", ""), Some(0));
        assert_eq!(match_rank("corvid", "cor"), Some(0));
        assert_eq!(match_rank("Corvid", "cor"), Some(1));
        assert_eq!(match_rank("my-corvid-app", "cor"), Some(2));
        assert_eq!(match_rank("unrelated", "cor"), None);

        let dir = tempfile::tempdir().unwrap();
        for name in [
            "zebra",
            "corvid-main",
            "Corvid-wt",
            "my-corvid",
            "alpha-Corvid",
            "cor-tools",
        ] {
            fs::create_dir(dir.path().join(name)).unwrap();
        }
        let result = listing(BrowseDirectories {
            path: dir.path().join("cor").to_string_lossy().into_owned(),
            complete: true,
            show_hidden: false,
            validate_only: false,
        })
        .unwrap();
        assert_eq!(
            names(&result),
            vec![
                "cor-tools",
                "corvid-main",
                "Corvid-wt",
                "alpha-Corvid",
                "my-corvid",
            ]
        );
    }

    #[test]
    fn sorts_matches_before_truncating_to_max_entries() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..(MAX_ENTRIES + 25) {
            fs::create_dir(dir.path().join(format!("dir-{i:03}"))).unwrap();
        }
        fs::create_dir(dir.path().join("aaa-first")).unwrap();
        fs::create_dir(dir.path().join("zzz-last")).unwrap();

        let result = listing(BrowseDirectories {
            path: dir.path().to_string_lossy().into_owned(),
            complete: false,
            show_hidden: false,
            validate_only: false,
        })
        .unwrap();

        assert!(result.truncated);
        assert_eq!(result.entries.len(), MAX_ENTRIES);
        assert_eq!(result.entries[0].name, "aaa-first");
        assert!(!result.entries.iter().any(|entry| entry.name == "zzz-last"));
    }

    #[test]
    fn hidden_folders_follow_show_hidden_and_dot_prefix() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join(".hidden")).unwrap();
        fs::create_dir(dir.path().join("visible")).unwrap();

        let default_list = listing(BrowseDirectories {
            path: dir.path().to_string_lossy().into_owned(),
            complete: false,
            show_hidden: false,
            validate_only: false,
        })
        .unwrap();
        assert_eq!(names(&default_list), vec!["visible"]);

        let shown = listing(BrowseDirectories {
            path: dir.path().to_string_lossy().into_owned(),
            complete: false,
            show_hidden: true,
            validate_only: false,
        })
        .unwrap();
        assert_eq!(names(&shown), vec![".hidden", "visible"]);

        let dot_prefix = listing(BrowseDirectories {
            path: dir.path().join(".h").to_string_lossy().into_owned(),
            complete: true,
            show_hidden: false,
            validate_only: false,
        })
        .unwrap();
        assert_eq!(names(&dot_prefix), vec![".hidden"]);
    }

    #[test]
    fn trailing_separator_lists_directory_children() {
        let dir = tempfile::tempdir().unwrap();
        let child = dir.path().join("parent");
        fs::create_dir(&child).unwrap();
        fs::create_dir(child.join("beta")).unwrap();
        fs::create_dir(child.join("alpha")).unwrap();

        let mut path = child.to_string_lossy().into_owned();
        path.push(std::path::MAIN_SEPARATOR);
        let result = listing(BrowseDirectories {
            path,
            complete: true,
            show_hidden: false,
            validate_only: false,
        })
        .unwrap();

        assert_eq!(names(&result), vec!["alpha", "beta"]);
        assert_eq!(
            result.directory,
            dunce::canonicalize(&child).unwrap().to_str().unwrap()
        );
    }
}
