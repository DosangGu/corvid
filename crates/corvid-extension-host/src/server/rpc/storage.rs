use std::collections::BTreeMap;
use std::io::Read as _;
use std::sync::Arc;

use corvid_protocol::wire::envelope::Body;
use corvid_protocol::wire::{
    PluginConfigFileEntry, PluginHttpRequest, PluginStorageDelete, PluginStorageGet,
    PluginStorageResult, PluginStorageSet, ReadPluginConfigDirRequest, ReadPluginConfigDirResponse,
};
use corvid_protocol::{
    MAX_PLUGIN_CONFIG_FILE_BYTES, MAX_PLUGIN_CONFIG_FILES, MAX_PLUGIN_CONFIG_TOTAL_BYTES,
    valid_config_subdir,
};

use crate::permissions::PluginPermission;
use crate::server::http_proxy::execute_http_proxy;
use crate::storage::PluginStorageStore;

use super::{RpcContext, RpcResult, err_body, fault_body};

fn authorize_storage(
    ctx: &RpcContext<'_>,
    req_plugin_id: &str,
) -> RpcResult<Arc<PluginStorageStore>> {
    ctx.require_permission(
        PluginPermission::StoragePrivate,
        "session was not granted storage.private permission",
    )?;
    if req_plugin_id != ctx.plugin_id {
        return Err(err_body("InvalidArgument", "plugin_id mismatch"));
    }
    let pid = ctx.plugin_id.to_owned();
    let allowed = ctx.handle.with_state(move |inner| {
        inner
            .registry
            .has_permission(&pid, PluginPermission::StoragePrivate)
    });
    if !allowed {
        return Err(err_body(
            "PermissionDenied",
            "plugin lacks storage.private permission",
        ));
    }
    Ok(Arc::clone(&ctx.handle.storage))
}

pub(super) fn storage_get(ctx: &RpcContext<'_>, req: PluginStorageGet) -> Option<Body> {
    let storage = match authorize_storage(ctx, &req.plugin_id) {
        Ok(storage) => storage,
        Err(body) => return Some(*body),
    };
    let plugin_id_owned = ctx.plugin_id.to_owned();
    ctx.spawn_bg("corvid-plugin-storage", move || {
        match storage.get(&plugin_id_owned, &req.key) {
            Ok(value) => Ok(Body::PluginStorageResult(PluginStorageResult {
                found: value.is_some(),
                value,
            })),
            Err(fault) => Err(fault),
        }
    })
}

pub(super) fn storage_set(ctx: &RpcContext<'_>, req: PluginStorageSet) -> Option<Body> {
    let storage = match authorize_storage(ctx, &req.plugin_id) {
        Ok(storage) => storage,
        Err(body) => return Some(*body),
    };
    let plugin_id_owned = ctx.plugin_id.to_owned();
    ctx.spawn_bg("corvid-plugin-storage", move || {
        storage.set(&plugin_id_owned, &req.key, &req.value)?;
        Ok(Body::PluginStorageResult(PluginStorageResult {
            found: true,
            value: None,
        }))
    })
}

pub(super) fn storage_delete(ctx: &RpcContext<'_>, req: PluginStorageDelete) -> Option<Body> {
    let storage = match authorize_storage(ctx, &req.plugin_id) {
        Ok(storage) => storage,
        Err(body) => return Some(*body),
    };
    let plugin_id_owned = ctx.plugin_id.to_owned();
    ctx.spawn_bg("corvid-plugin-storage", move || {
        let found = storage.delete(&plugin_id_owned, &req.key)?;
        Ok(Body::PluginStorageResult(PluginStorageResult {
            found,
            value: None,
        }))
    })
}

pub(super) fn http_request(ctx: &RpcContext<'_>, req: PluginHttpRequest) -> Option<Body> {
    if let Err(body) = ctx.require_permission(
        PluginPermission::NetHttp,
        "session was not granted net.http permission",
    ) {
        return Some(*body);
    }
    if req.plugin_id != ctx.plugin_id {
        return Some(fault_body("InvalidArgument", "plugin_id mismatch"));
    }
    let pid = ctx.plugin_id.to_owned();
    let allowed_domains = ctx.handle.with_state(move |inner| {
        if !inner
            .registry
            .has_permission(&pid, PluginPermission::NetHttp)
        {
            return None;
        }
        Some(
            inner
                .registry
                .plugins()
                .iter()
                .find(|p| p.manifest.id == pid)
                .map(|p| p.manifest.sandbox.allow_http_domains.clone())
                .unwrap_or_default(),
        )
    });
    let Some(allowed_domains) = allowed_domains else {
        return Some(fault_body(
            "PermissionDenied",
            "plugin lacks net.http permission",
        ));
    };
    ctx.spawn_bg("corvid-http-proxy", move || {
        execute_http_proxy(&req, &allowed_domains).map(Body::PluginHttpResponse)
    })
}

pub(super) fn read_config_dir(
    ctx: &RpcContext<'_>,
    req: ReadPluginConfigDirRequest,
) -> Option<Body> {
    if req.plugin_id != ctx.plugin_id {
        return Some(fault_body("InvalidArgument", "plugin_id mismatch"));
    }
    if !valid_config_subdir(&req.subdir) {
        return Some(fault_body("InvalidArgument", "invalid config subdir"));
    }
    let pid = ctx.plugin_id.to_owned();
    let subdir_for_check = req.subdir.clone();
    let allowed = ctx.handle.with_state(move |inner| {
        inner
            .registry
            .plugins()
            .iter()
            .find(|p| p.manifest.id == pid)
            .is_some_and(|p| {
                p.manifest
                    .sandbox
                    .read_config_subdirs
                    .contains(&subdir_for_check)
            })
    });
    if !allowed {
        return Some(fault_body(
            "PermissionDenied",
            "plugin manifest does not declare this config subdir",
        ));
    }
    let subdir_for_bg = req.subdir;
    ctx.spawn_bg("corvid-plugin-config-read", move || {
        let roots = crate::supervisor::policy::config_subdir_extra_ro_dirs(std::slice::from_ref(
            &subdir_for_bg,
        ));
        Ok(Body::ReadPluginConfigDirResponse(
            read_config_files_from_dirs(&roots),
        ))
    })
}

/// Reads regular non-symlink files from ordered config directories.
///
/// Earlier directories win on duplicate filenames. Files larger than
/// `MAX_PLUGIN_CONFIG_FILE_BYTES`, non-regular entries, and symlinks escaping
/// or placed in the directory are skipped. Collection stops once
/// `MAX_PLUGIN_CONFIG_FILES` or `MAX_PLUGIN_CONFIG_TOTAL_BYTES` is reached.
pub(crate) fn read_config_files_from_dirs(
    dirs: &[std::path::PathBuf],
) -> ReadPluginConfigDirResponse {
    let mut by_name: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut total_bytes = 0usize;

    for dir in dirs {
        let Ok(canonical_dir) = std::fs::canonicalize(dir) else {
            continue;
        };
        let Ok(entries) = std::fs::read_dir(&canonical_dir) else {
            continue;
        };
        let mut names: Vec<(String, std::path::PathBuf)> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                if name.is_empty() || name.starts_with('.') {
                    return None;
                }
                Some((name, entry.path()))
            })
            .collect();
        names.sort_by(|a, b| a.0.cmp(&b.0));

        for (name, path) in names {
            if by_name.contains_key(&name) {
                continue;
            }
            if by_name.len() >= MAX_PLUGIN_CONFIG_FILES {
                break;
            }
            let Ok(link_meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if link_meta.file_type().is_symlink() || !link_meta.file_type().is_file() {
                continue;
            }
            if link_meta.len() > MAX_PLUGIN_CONFIG_FILE_BYTES as u64 {
                continue;
            }
            let Ok(canonical_file) = std::fs::canonicalize(&path) else {
                continue;
            };
            if !canonical_file.starts_with(&canonical_dir) {
                continue;
            }
            let Ok(file) = std::fs::File::open(&canonical_file) else {
                continue;
            };
            let Ok(meta) = file.metadata() else {
                continue;
            };
            if !meta.is_file() || meta.len() > MAX_PLUGIN_CONFIG_FILE_BYTES as u64 {
                continue;
            }
            let mut content = Vec::with_capacity(meta.len() as usize);
            if file
                .take(MAX_PLUGIN_CONFIG_FILE_BYTES as u64 + 1)
                .read_to_end(&mut content)
                .is_err()
                || content.len() > MAX_PLUGIN_CONFIG_FILE_BYTES
            {
                continue;
            }
            let Some(next_total) = total_bytes.checked_add(content.len()) else {
                break;
            };
            if next_total > MAX_PLUGIN_CONFIG_TOTAL_BYTES {
                break;
            }
            total_bytes = next_total;
            by_name.insert(name, content);
        }
    }

    let files = by_name
        .into_iter()
        .map(|(name, content)| PluginConfigFileEntry { name, content })
        .collect();
    ReadPluginConfigDirResponse { files }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_config_files_sorts_deduplicates_skips_oversize_and_symlinks() {
        let dir1 = tempfile::tempdir().unwrap();
        let dir2 = tempfile::tempdir().unwrap();
        std::fs::write(dir1.path().join("b.json"), b"b1").unwrap();
        std::fs::write(dir1.path().join("a.json"), b"a1").unwrap();
        std::fs::write(dir2.path().join("b.json"), b"b2-shadowed").unwrap();
        std::fs::write(dir2.path().join("c.json"), b"c2").unwrap();
        std::fs::write(
            dir1.path().join("oversize.json"),
            vec![b'x'; MAX_PLUGIN_CONFIG_FILE_BYTES + 1],
        )
        .unwrap();
        std::fs::write(dir1.path().join(".hidden"), b"skip").unwrap();
        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            let secret = outside.path().join("secret.json");
            std::fs::write(&secret, b"secret").unwrap();
            std::os::unix::fs::symlink(&secret, dir1.path().join("link.json")).unwrap();
        }

        let missing = dir1.path().join("does-not-exist");
        let resp = read_config_files_from_dirs(&[
            dir1.path().to_path_buf(),
            dir2.path().to_path_buf(),
            missing,
        ]);
        let names: Vec<&str> = resp.files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, vec!["a.json", "b.json", "c.json"]);
        assert_eq!(resp.files[1].content, b"b1");
    }
}
