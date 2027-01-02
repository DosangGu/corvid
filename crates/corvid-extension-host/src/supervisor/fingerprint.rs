use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use sha2::{Digest, Sha256};

use crate::discovery::{resolve_entrypoint, resolve_wasm_entrypoint};
use crate::manifest::MAX_PLUGINS;
use crate::manifest::{MAX_MANIFEST_BYTES, PluginManifest, PluginRuntime};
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
    let link_meta = std::fs::symlink_metadata(path).ok()?;
    if link_meta.file_type().is_symlink() || !link_meta.file_type().is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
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
    let sha256 = if len <= max_hash_bytes {
        hash_file_sha256(file, max_hash_bytes).ok().flatten()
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

fn hash_file_sha256(file: std::fs::File, max_hash_bytes: u64) -> std::io::Result<Option<[u8; 32]>> {
    let mut limited = file.take(max_hash_bytes.saturating_add(1));
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    let mut buf = [0u8; 16384];
    loop {
        let read = limited.read(&mut buf)?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if total > max_hash_bytes {
            return Ok(None);
        }
        hasher.update(&buf[..read]);
    }
    Ok(Some(hasher.finalize().into()))
}

fn read_bounded_regular_file(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let link_meta = std::fs::symlink_metadata(path).ok()?;
    if link_meta.file_type().is_symlink() || !link_meta.file_type().is_file() {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(max_bytes as usize));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= max_bytes).then_some(bytes)
}

pub fn store_fingerprint(
    bundled_dirs: &[PathBuf],
    user_dirs: &[PathBuf],
    state_dir: Option<&Path>,
) -> StoreFingerprint {
    let state_bytes = state_dir.and_then(|dir| {
        let path = PluginStoreState::state_path(dir);
        read_bounded_regular_file(&path, MAX_MANIFEST_BYTES)
    });

    let mut entries = Vec::new();
    for root in bundled_dirs.iter().chain(user_dirs.iter()) {
        let Ok(read_dir) = std::fs::read_dir(root) else {
            continue;
        };
        let mut children: Vec<PathBuf> = read_dir
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| {
                std::fs::symlink_metadata(path)
                    .ok()
                    .is_some_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
            })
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
            let manifest_bytes = read_bounded_regular_file(&manifest_path, MAX_MANIFEST_BYTES);

            let executable_fp = manifest_bytes
                .as_deref()
                .and_then(|bytes| serde_json::from_slice::<PluginManifest>(bytes).ok())
                .filter(|manifest| manifest.validate().is_ok())
                .and_then(|manifest| match manifest.runtime {
                    PluginRuntime::Native => resolve_entrypoint(&child, &manifest.entrypoint),
                    PluginRuntime::Wasm => resolve_wasm_entrypoint(&child, &manifest.entrypoint),
                })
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
