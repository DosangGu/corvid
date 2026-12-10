use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use sha2::{Digest, Sha256};

use crate::discovery::resolve_entrypoint;
use crate::manifest::MAX_PLUGINS;
use crate::manifest::{MAX_MANIFEST_BYTES, PluginManifest};
use crate::state::PluginStoreState;

pub const FINGERPRINT_HASH_LIMIT_BYTES: u64 = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreFingerprint {
    state_bytes: Option<Vec<u8>>,
    entries: Vec<PluginFingerprint>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginFingerprint {
    dir_name: String,
    manifest_bytes: Option<Vec<u8>>,
    executable_fp: Option<ExecutableFingerprint>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutableFingerprint {
    len: u64,
    mtime_nanos: Option<u128>,
    #[cfg(unix)]
    ctime_secs: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
    #[cfg(unix)]
    inode: u64,
    sha256: Option<[u8; 32]>,
}

pub fn executable_fingerprint(path: &Path, max_hash_bytes: u64) -> Option<ExecutableFingerprint> {
    let meta = std::fs::metadata(path).ok()?;
    let len = meta.len();
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos());
    #[cfg(unix)]
    let (ctime_secs, ctime_nsec, inode) = {
        use std::os::unix::fs::MetadataExt;
        (meta.ctime(), meta.ctime_nsec(), meta.ino())
    };
    let sha256 = if meta.is_file() && len <= max_hash_bytes {
        hash_file_sha256(path).ok()
    } else {
        None
    };
    Some(ExecutableFingerprint {
        len,
        mtime_nanos,
        #[cfg(unix)]
        ctime_secs,
        #[cfg(unix)]
        ctime_nsec,
        #[cfg(unix)]
        inode,
        sha256,
    })
}

fn hash_file_sha256(path: &Path) -> std::io::Result<[u8; 32]> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 16384];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hasher.finalize().into())
}

pub fn store_fingerprint(
    bundled_dirs: &[PathBuf],
    user_dirs: &[PathBuf],
    state_dir: Option<&Path>,
) -> StoreFingerprint {
    let state_bytes = state_dir.and_then(|dir| {
        let path = PluginStoreState::state_path(dir);
        let meta = std::fs::metadata(&path).ok()?;
        (meta.is_file() && meta.len() <= MAX_MANIFEST_BYTES).then(|| std::fs::read(&path).ok())?
    });

    let mut entries = Vec::new();
    for root in bundled_dirs.iter().chain(user_dirs.iter()) {
        let Ok(read_dir) = std::fs::read_dir(root) else {
            continue;
        };
        let mut children: Vec<PathBuf> = read_dir
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| path.is_dir())
            .collect();
        children.sort();
        for child in children {
            if entries.len() >= MAX_PLUGINS {
                break;
            }
            let dir_name = child
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let manifest_path = child.join("plugin.json");
            let manifest_bytes = std::fs::metadata(&manifest_path)
                .ok()
                .filter(|m| m.is_file() && m.len() <= MAX_MANIFEST_BYTES)
                .and_then(|_| std::fs::read(&manifest_path).ok());

            let executable_fp = manifest_bytes
                .as_deref()
                .and_then(|bytes| serde_json::from_slice::<PluginManifest>(bytes).ok())
                .and_then(|manifest| resolve_entrypoint(&child, &manifest.entrypoint))
                .and_then(|path| executable_fingerprint(&path, FINGERPRINT_HASH_LIMIT_BYTES));

            entries.push(PluginFingerprint {
                dir_name,
                manifest_bytes,
                executable_fp,
            });
        }
    }

    StoreFingerprint {
        state_bytes,
        entries,
    }
}
