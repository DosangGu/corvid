use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

use corvid_protocol::{ProtocolFault, valid_plugin_id, valid_storage_key};
use serde::{Deserialize, Serialize};

pub const MAX_STORAGE_KEYS_PER_PLUGIN: usize = 256;
pub const MAX_STORAGE_VALUE_BYTES: usize = 192 * 1024;
pub const MAX_STORAGE_TOTAL_BYTES: usize = 4 * 1024 * 1024;

#[derive(Default, Serialize, Deserialize)]
struct StoredPluginData {
    schema_version: u32,
    entries: BTreeMap<String, String>,
}

/// Per-plugin isolated private key-value store managed by `ExtensionServer`.
pub struct PluginStorageStore {
    root: PathBuf,
    lock: Mutex<()>,
}

impl PluginStorageStore {
    pub fn new(root: PathBuf) -> Result<Self, ProtocolFault> {
        fs::create_dir_all(&root).map_err(|err| {
            ProtocolFault::new(
                "StorageUnavailable",
                &format!("failed to create plugin storage directory: {err}"),
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&root, fs::Permissions::from_mode(0o700));
        }
        Ok(Self {
            root,
            lock: Mutex::new(()),
        })
    }

    pub fn get(&self, plugin_id: &str, key: &str) -> Result<Option<Vec<u8>>, ProtocolFault> {
        validate_ids(plugin_id, key)?;
        let _guard = self.lock.lock().unwrap();
        let data = self.load(plugin_id)?;
        match data.entries.get(key) {
            Some(encoded) => {
                let bytes = hex::decode(encoded).map_err(|_| {
                    ProtocolFault::new("StorageCorrupted", "stored value is invalid")
                })?;
                Ok(Some(bytes))
            }
            None => Ok(None),
        }
    }

    pub fn set(&self, plugin_id: &str, key: &str, value: &[u8]) -> Result<(), ProtocolFault> {
        validate_ids(plugin_id, key)?;
        if value.len() > MAX_STORAGE_VALUE_BYTES {
            return Err(ProtocolFault::new(
                "QuotaExceeded",
                &format!("storage value exceeds {MAX_STORAGE_VALUE_BYTES} bytes"),
            ));
        }
        let _guard = self.lock.lock().unwrap();
        let mut data = self.load(plugin_id)?;
        if !data.entries.contains_key(key) && data.entries.len() >= MAX_STORAGE_KEYS_PER_PLUGIN {
            return Err(ProtocolFault::new(
                "QuotaExceeded",
                &format!("plugin storage exceeds {MAX_STORAGE_KEYS_PER_PLUGIN} keys"),
            ));
        }
        data.entries.insert(key.to_owned(), hex::encode(value));
        let total_decoded: usize = data.entries.values().map(|v| v.len() / 2).sum();
        if total_decoded > MAX_STORAGE_TOTAL_BYTES {
            return Err(ProtocolFault::new(
                "QuotaExceeded",
                &format!("plugin storage exceeds {MAX_STORAGE_TOTAL_BYTES} bytes"),
            ));
        }
        self.save(plugin_id, &data)
    }

    pub fn delete(&self, plugin_id: &str, key: &str) -> Result<bool, ProtocolFault> {
        validate_ids(plugin_id, key)?;
        let _guard = self.lock.lock().unwrap();
        let mut data = self.load(plugin_id)?;
        let removed = data.entries.remove(key).is_some();
        if removed {
            self.save(plugin_id, &data)?;
        }
        Ok(removed)
    }

    fn path_for(&self, plugin_id: &str) -> PathBuf {
        self.root.join(format!("{plugin_id}.json"))
    }

    fn load(&self, plugin_id: &str) -> Result<StoredPluginData, ProtocolFault> {
        let path = self.path_for(plugin_id);
        match fs::read(&path) {
            Ok(bytes) => {
                let parsed: StoredPluginData = serde_json::from_slice(&bytes).map_err(|_| {
                    ProtocolFault::new("StorageCorrupted", "failed to parse plugin storage file")
                })?;
                Ok(parsed)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(StoredPluginData {
                schema_version: 1,
                entries: BTreeMap::new(),
            }),
            Err(err) => Err(ProtocolFault::new(
                "StorageUnavailable",
                &format!("failed to read plugin storage: {err}"),
            )),
        }
    }

    fn save(&self, plugin_id: &str, data: &StoredPluginData) -> Result<(), ProtocolFault> {
        let mut to_write = StoredPluginData {
            schema_version: 1,
            entries: data.entries.clone(),
        };
        if to_write.schema_version == 0 {
            to_write.schema_version = 1;
        }
        let encoded = serde_json::to_vec(&to_write).map_err(|err| {
            ProtocolFault::new(
                "StorageUnavailable",
                &format!("failed to encode plugin storage: {err}"),
            )
        })?;
        let dest = self.path_for(plugin_id);
        let mut tmp = tempfile::Builder::new()
            .prefix(&format!(".{plugin_id}-"))
            .tempfile_in(&self.root)
            .map_err(|err| {
                ProtocolFault::new(
                    "StorageUnavailable",
                    &format!("failed to create storage temp file: {err}"),
                )
            })?;
        tmp.as_file_mut().write_all(&encoded).map_err(|err| {
            ProtocolFault::new(
                "StorageUnavailable",
                &format!("failed to write plugin storage: {err}"),
            )
        })?;
        tmp.as_file().sync_all().map_err(|err| {
            ProtocolFault::new(
                "StorageUnavailable",
                &format!("failed to sync plugin storage: {err}"),
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o600));
        }
        tmp.persist(&dest).map_err(|err| {
            ProtocolFault::new(
                "StorageUnavailable",
                &format!("failed to commit plugin storage: {}", err.error),
            )
        })?;
        Ok(())
    }
}

fn validate_ids(plugin_id: &str, key: &str) -> Result<(), ProtocolFault> {
    if !valid_plugin_id(plugin_id) {
        return Err(ProtocolFault::new("InvalidArgument", "invalid plugin_id"));
    }
    if !valid_storage_key(key) {
        return Err(ProtocolFault::new("InvalidArgument", "invalid storage key"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolates_plugins_roundtrips_and_enforces_quotas() {
        let dir = tempfile::tempdir().unwrap();
        let store = PluginStorageStore::new(dir.path().to_path_buf()).unwrap();

        assert_eq!(store.get("corvid.alpha", "token").unwrap(), None);
        store.set("corvid.alpha", "token", b"secret-a").unwrap();
        assert_eq!(
            store.get("corvid.alpha", "token").unwrap().as_deref(),
            Some(b"secret-a".as_slice())
        );
        // Different plugin cannot read alpha's keys.
        assert_eq!(store.get("corvid.beta", "token").unwrap(), None);

        assert!(store.delete("corvid.alpha", "token").unwrap());
        assert!(!store.delete("corvid.alpha", "token").unwrap());
        assert_eq!(store.get("corvid.alpha", "token").unwrap(), None);

        // Oversized value is rejected.
        let huge = vec![b'x'; MAX_STORAGE_VALUE_BYTES + 1];
        assert!(store.set("corvid.alpha", "big", &huge).is_err());

        // Key count limit is enforced.
        for i in 0..MAX_STORAGE_KEYS_PER_PLUGIN {
            store.set("corvid.quota", &format!("k_{i}"), b"v").unwrap();
        }
        assert!(store.set("corvid.quota", "overflow", b"v").is_err());
    }
}
