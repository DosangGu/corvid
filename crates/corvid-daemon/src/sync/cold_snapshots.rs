use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use corvid_async::watch;
use corvid_core::Viewport;
use corvid_vt::{KittyGraphicsPolicy, TerminalScreen};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::runtime::platform::StateDirectory;

const SNAPSHOT_DIR: &str = "snapshots";
const POLICY_FILE: &str = "snapshot_policy.json";
const POLICY_SCHEMA_VERSION: u32 = 1;
const MAX_POLICY_BYTES: u64 = 4096;

const FILE_MAGIC: &[u8; 8] = b"CVDSNAP1";
const FILE_SCHEMA_VERSION: u32 = 1;
const FILE_PREFIX_LEN: usize = 12;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const EXTENSION: &str = ".csnp";

const DEFAULT_TTL_HOURS: u32 = 168;
const MIN_TTL_HOURS: u32 = 1;
const MAX_TTL_HOURS: u32 = 720;

const DEFAULT_MAX_COMPRESSED_TEXT_BYTES: u64 = 4 * 1024 * 1024;
const DEFAULT_MAX_COMPRESSED_KITTY_BYTES: u64 = 8 * 1024 * 1024;
const DEFAULT_MAX_UNCOMPRESSED_TEXT_BYTES: u64 = 16 * 1024 * 1024;
const DEFAULT_MAX_UNCOMPRESSED_KITTY_BYTES: u64 = 48 * 1024 * 1024;

const DEFAULT_MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
const MIN_TOTAL_BYTES: u64 = 4 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 512 * 1024 * 1024;

const DEFAULT_CHECKPOINT_INTERVAL_SECS: u64 = 60;
const MIN_CHECKPOINT_INTERVAL_SECS: u64 = 15;
const MAX_CHECKPOINT_INTERVAL_SECS: u64 = 3600;
pub(crate) const IDLE_DEBOUNCE: Duration = Duration::from_secs(4);
pub(crate) const MAX_DIRTY_STALENESS: Duration = Duration::from_secs(300);
pub(crate) const SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const PERSIST_ENV_VAR: &str = "CORVID_PERSIST_SNAPSHOTS";

/// Boot-time override resolved from CLI flags and `CORVID_PERSIST_SNAPSHOTS`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColdSnapshotBootOverride {
    /// Respect the persisted `snapshot_policy.json` (which defaults to disabled).
    #[default]
    Inherit,
    /// Hard-disable disk snapshots regardless of persisted policy or runtime RPCs.
    ForceOff,
    /// Enable disk snapshots by default at startup (while respecting bounds/TTL settings).
    ForceOn,
}

impl ColdSnapshotBootOverride {
    pub fn from_env() -> Self {
        std::env::var(PERSIST_ENV_VAR)
            .ok()
            .and_then(|raw| parse_bool_flag(&raw))
            .map_or(Self::Inherit, |enabled| {
                if enabled {
                    Self::ForceOn
                } else {
                    Self::ForceOff
                }
            })
    }

    pub fn from_cli_and_env(persist: bool, no_persist: bool) -> Self {
        if no_persist {
            Self::ForceOff
        } else if persist {
            Self::ForceOn
        } else {
            Self::from_env()
        }
    }
}

fn parse_bool_flag(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "0" | "false" | "off" | "no" => Some(false),
        "1" | "true" | "on" | "yes" => Some(true),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ColdSnapshotPolicy {
    #[serde(default)]
    pub(crate) enabled: bool,
    #[serde(default)]
    pub(crate) include_kitty_images: bool,
    #[serde(default = "default_ttl_hours")]
    pub(crate) ttl_hours: u32,
    #[serde(default = "default_max_total_bytes")]
    pub(crate) max_total_bytes: u64,
    #[serde(default = "default_checkpoint_interval_secs")]
    pub(crate) checkpoint_interval_secs: u64,
}

impl Default for ColdSnapshotPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            include_kitty_images: false,
            ttl_hours: default_ttl_hours(),
            max_total_bytes: default_max_total_bytes(),
            checkpoint_interval_secs: default_checkpoint_interval_secs(),
        }
    }
}

impl ColdSnapshotPolicy {
    pub(crate) fn normalized(self) -> Self {
        Self {
            enabled: self.enabled,
            include_kitty_images: self.include_kitty_images,
            ttl_hours: self.ttl_hours.clamp(MIN_TTL_HOURS, MAX_TTL_HOURS),
            max_total_bytes: self.max_total_bytes.clamp(MIN_TOTAL_BYTES, MAX_TOTAL_BYTES),
            checkpoint_interval_secs: self
                .checkpoint_interval_secs
                .clamp(MIN_CHECKPOINT_INTERVAL_SECS, MAX_CHECKPOINT_INTERVAL_SECS),
        }
    }
}

fn default_ttl_hours() -> u32 {
    DEFAULT_TTL_HOURS
}

fn default_max_total_bytes() -> u64 {
    DEFAULT_MAX_TOTAL_BYTES
}

fn default_checkpoint_interval_secs() -> u64 {
    DEFAULT_CHECKPOINT_INTERVAL_SECS
}

#[derive(Serialize, Deserialize)]
struct StoredPolicy {
    schema_version: u32,
    #[serde(flatten)]
    policy: ColdSnapshotPolicy,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct ColdSnapshotHeader {
    schema_version: u32,
    host_id: String,
    pane_id: Uuid,
    saved_unix_secs: u64,
    expires_unix_secs: u64,
    cols: u16,
    rows: u16,
    uncompressed_bytes: u64,
    includes_kitty_images: bool,
    owner_uid: Option<u32>,
    ghostty_compat_version: String,
    sha256: String,
}

#[derive(Clone)]
pub(crate) struct ColdSnapshotSeed {
    pub(crate) gzip_payload: Vec<u8>,
    pub(crate) max_uncompressed_bytes: u64,
    pub(crate) kitty_policy: KittyGraphicsPolicy,
    pub(crate) banner_label: String,
    pub(crate) viewport: Option<Viewport>,
}

#[derive(Clone)]
pub(crate) struct ExportedColdSnapshot {
    pub(crate) gzip_payload: Vec<u8>,
    pub(crate) cols: u16,
    pub(crate) rows: u16,
    pub(crate) uncompressed_bytes: u64,
    pub(crate) includes_kitty_images: bool,
}

enum ColdSnapshotOp {
    SavedTimestamps(async_channel::Sender<HashMap<Uuid, u64>>),
    PolicyState(async_channel::Sender<corvid_protocol::wire::SnapshotPolicyState>),
    SetPolicy {
        next: ColdSnapshotPolicy,
        bytes: Vec<u8>,
        reply: async_channel::Sender<Result<ColdSnapshotPolicy>>,
    },
    SaveBlob {
        pane_id: Uuid,
        blob: Vec<u8>,
        reply: async_channel::Sender<Result<()>>,
    },
    LoadForRestore {
        pane_id: Uuid,
        now_secs: u64,
        reply: async_channel::Sender<Option<ColdSnapshotSeed>>,
    },
    RemovePane {
        pane_id: Uuid,
        reply: async_channel::Sender<()>,
    },
    ClearPane {
        pane_id: Uuid,
        reply: async_channel::Sender<Result<corvid_protocol::wire::SnapshotsCleared>>,
    },
    ClearAll(async_channel::Sender<Result<corvid_protocol::wire::SnapshotsCleared>>),
    GcOnStartup {
        valid_panes: HashSet<Uuid>,
        reply: async_channel::Sender<()>,
    },
    #[cfg(test)]
    PruneAt {
        valid_panes: Option<HashSet<Uuid>>,
        keep_pane: Option<Uuid>,
        max_total_bytes: u64,
        now_secs: u64,
        reply: async_channel::Sender<()>,
    },
}

struct ColdSnapshotActor {
    state_dir: PathBuf,
    host_id: String,
    boot_override: ColdSnapshotBootOverride,
    policy: ColdSnapshotPolicy,
    policy_tx: watch::Sender<ColdSnapshotPolicy>,
    saved_index: HashMap<Uuid, (u64, u64)>,
}

pub(crate) struct ColdSnapshotManager {
    host_id: String,
    boot_override: ColdSnapshotBootOverride,
    policy_rx: watch::Receiver<ColdSnapshotPolicy>,
    cmd_tx: async_channel::Sender<ColdSnapshotOp>,
}

impl ColdSnapshotManager {
    pub(crate) fn load(
        state_dir: &Path,
        host_id: String,
        boot_override: ColdSnapshotBootOverride,
    ) -> Result<Self> {
        let mut policy = ColdSnapshotPolicy::default();
        if state_dir.try_exists()? {
            let dir = StateDirectory::open(state_dir)?;
            if let Some(bytes) = dir.read_private_file(POLICY_FILE, MAX_POLICY_BYTES)? {
                if let Ok(stored) = serde_json::from_slice::<StoredPolicy>(&bytes)
                    && stored.schema_version == POLICY_SCHEMA_VERSION
                {
                    policy = stored.policy.normalized();
                } else {
                    eprintln!("corvid daemon: ignoring incompatible {POLICY_FILE}");
                }
            }
        }
        if boot_override == ColdSnapshotBootOverride::ForceOn {
            policy.enabled = true;
        }
        let (policy_tx, policy_rx) = watch::channel(policy);
        let (cmd_tx, cmd_rx) = async_channel::unbounded();
        let actor = ColdSnapshotActor {
            state_dir: state_dir.to_path_buf(),
            host_id: host_id.clone(),
            boot_override,
            policy,
            policy_tx,
            saved_index: HashMap::new(),
        };
        std::thread::Builder::new()
            .name("corvid-cold-snapshots-actor".into())
            .spawn(move || actor.run(cmd_rx))
            .context("starting cold snapshot actor")?;
        Ok(Self {
            host_id,
            boot_override,
            policy_rx,
            cmd_tx,
        })
    }

    fn call<R>(&self, build: impl FnOnce(async_channel::Sender<R>) -> ColdSnapshotOp) -> Option<R> {
        let (reply_tx, reply_rx) = async_channel::bounded(1);
        self.cmd_tx.try_send(build(reply_tx)).ok()?;
        reply_rx.recv_blocking().ok()
    }

    pub(crate) fn locked_off(&self) -> bool {
        locked_off_for(self.boot_override)
    }

    pub(crate) fn locked_reason(&self) -> Option<&'static str> {
        locked_reason_for(self.boot_override)
    }

    pub(crate) fn effective_policy(&self) -> (ColdSnapshotPolicy, bool) {
        effective_policy_for(*self.policy_rx.borrow(), self.boot_override)
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.effective_policy().0.enabled
    }

    pub(crate) fn saved_timestamps(&self) -> HashMap<Uuid, u64> {
        self.call(ColdSnapshotOp::SavedTimestamps)
            .unwrap_or_default()
    }

    pub(crate) fn policy_state(&self) -> corvid_protocol::wire::SnapshotPolicyState {
        self.call(ColdSnapshotOp::PolicyState).unwrap_or_else(|| {
            let (policy, locked_off) = self.effective_policy();
            corvid_protocol::wire::SnapshotPolicyState {
                policy: Some(policy_to_wire(policy)),
                locked_off,
                locked_reason: self.locked_reason().map(str::to_owned),
                stored_panes: 0,
                stored_bytes: 0,
                oldest_saved_unix_secs: None,
                newest_saved_unix_secs: None,
            }
        })
    }

    pub(crate) fn set_policy(&self, next: ColdSnapshotPolicy) -> Result<ColdSnapshotPolicy> {
        let next = next.normalized();
        ensure!(
            !self.locked_off() || !next.enabled,
            "cold snapshot persistence is locked off on this daemon"
        );
        let stored = StoredPolicy {
            schema_version: POLICY_SCHEMA_VERSION,
            policy: next,
        };
        let bytes = serde_json::to_vec_pretty(&stored)?;
        self.call(|reply| ColdSnapshotOp::SetPolicy { next, bytes, reply })
            .context("cold snapshot actor is unavailable")?
    }

    pub(crate) fn save_exported(
        &self,
        pane_id: Uuid,
        exported: &ExportedColdSnapshot,
    ) -> Result<()> {
        let (policy, _) = self.effective_policy();
        if !policy.enabled {
            return Ok(());
        }
        let max_compressed = max_compressed_bytes(exported.includes_kitty_images);
        let max_uncompressed = max_uncompressed_bytes(exported.includes_kitty_images);
        ensure!(
            exported.gzip_payload.len() as u64 <= max_compressed
                && exported.uncompressed_bytes <= max_uncompressed,
            "cold snapshot exceeds per-pane bounds"
        );

        let now = now_unix_secs();
        let header = ColdSnapshotHeader {
            schema_version: FILE_SCHEMA_VERSION,
            host_id: self.host_id.clone(),
            pane_id,
            saved_unix_secs: now,
            expires_unix_secs: now.saturating_add(u64::from(policy.ttl_hours) * 3600),
            cols: exported.cols,
            rows: exported.rows,
            uncompressed_bytes: exported.uncompressed_bytes,
            includes_kitty_images: exported.includes_kitty_images,
            owner_uid: current_owner_uid(),
            ghostty_compat_version: corvid_vt::GHOSTTY_COMPAT_VERSION.to_owned(),
            sha256: sha256_hex(&exported.gzip_payload),
        };
        let header_bytes = serde_json::to_vec(&header)?;
        ensure!(
            header_bytes.len() <= MAX_HEADER_BYTES,
            "cold snapshot header exceeds limit"
        );

        let mut blob =
            Vec::with_capacity(FILE_PREFIX_LEN + header_bytes.len() + exported.gzip_payload.len());
        blob.extend_from_slice(FILE_MAGIC);
        blob.extend_from_slice(&(header_bytes.len() as u32).to_le_bytes());
        blob.extend_from_slice(&header_bytes);
        blob.extend_from_slice(&exported.gzip_payload);

        self.call(|reply| ColdSnapshotOp::SaveBlob {
            pane_id,
            blob,
            reply,
        })
        .context("cold snapshot actor is unavailable")?
    }

    pub(crate) fn load_for_restore(&self, pane_id: Uuid) -> Option<ColdSnapshotSeed> {
        self.load_for_restore_at(pane_id, now_unix_secs())
    }

    fn load_for_restore_at(&self, pane_id: Uuid, now_secs: u64) -> Option<ColdSnapshotSeed> {
        let (policy, _) = self.effective_policy();
        if !policy.enabled {
            return None;
        }
        self.call(|reply| ColdSnapshotOp::LoadForRestore {
            pane_id,
            now_secs,
            reply,
        })
        .flatten()
    }

    pub(crate) fn remove_pane(&self, pane_id: Uuid) {
        let _ = self.call(|reply| ColdSnapshotOp::RemovePane { pane_id, reply });
    }

    pub(crate) fn clear_pane(
        &self,
        pane_id: Uuid,
    ) -> Result<corvid_protocol::wire::SnapshotsCleared> {
        self.call(|reply| ColdSnapshotOp::ClearPane { pane_id, reply })
            .context("cold snapshot actor is unavailable")?
    }

    pub(crate) fn clear_all(&self) -> Result<corvid_protocol::wire::SnapshotsCleared> {
        self.call(ColdSnapshotOp::ClearAll)
            .context("cold snapshot actor is unavailable")?
    }

    pub(crate) fn gc_on_startup(&self, valid_panes: &HashSet<Uuid>) {
        let _ = self.call(|reply| ColdSnapshotOp::GcOnStartup {
            valid_panes: valid_panes.clone(),
            reply,
        });
    }

    #[cfg(test)]
    fn prune_at(
        &self,
        valid_panes: Option<&HashSet<Uuid>>,
        keep_pane: Option<Uuid>,
        max_total_bytes: u64,
        now_secs: u64,
    ) {
        let _ = self.call(|reply| ColdSnapshotOp::PruneAt {
            valid_panes: valid_panes.cloned(),
            keep_pane,
            max_total_bytes,
            now_secs,
            reply,
        });
    }
}

fn locked_off_for(boot_override: ColdSnapshotBootOverride) -> bool {
    boot_override == ColdSnapshotBootOverride::ForceOff || running_as_root()
}

fn locked_reason_for(boot_override: ColdSnapshotBootOverride) -> Option<&'static str> {
    if running_as_root() {
        Some("Running as root disables disk snapshot persistence.")
    } else if boot_override == ColdSnapshotBootOverride::ForceOff {
        Some("Disabled by daemon startup flag or CORVID_PERSIST_SNAPSHOTS.")
    } else {
        None
    }
}

fn effective_policy_for(
    mut policy: ColdSnapshotPolicy,
    boot_override: ColdSnapshotBootOverride,
) -> (ColdSnapshotPolicy, bool) {
    if locked_off_for(boot_override) {
        policy.enabled = false;
        return (policy, true);
    }
    (policy, false)
}

impl ColdSnapshotActor {
    fn run(mut self, rx: async_channel::Receiver<ColdSnapshotOp>) {
        while let Ok(op) = rx.recv_blocking() {
            match op {
                ColdSnapshotOp::SavedTimestamps(reply) => {
                    let timestamps = self
                        .saved_index
                        .iter()
                        .map(|(pane, (saved_secs, _))| (*pane, *saved_secs))
                        .collect();
                    let _ = reply.try_send(timestamps);
                }
                ColdSnapshotOp::PolicyState(reply) => {
                    let _ = reply.try_send(self.policy_state());
                }
                ColdSnapshotOp::SetPolicy { next, bytes, reply } => {
                    let _ = reply.try_send(self.set_policy(next, &bytes));
                }
                ColdSnapshotOp::SaveBlob {
                    pane_id,
                    blob,
                    reply,
                } => {
                    let _ = reply.try_send(self.save_blob(pane_id, &blob));
                }
                ColdSnapshotOp::LoadForRestore {
                    pane_id,
                    now_secs,
                    reply,
                } => {
                    let _ = reply.try_send(self.load_for_restore_at(pane_id, now_secs));
                }
                ColdSnapshotOp::RemovePane { pane_id, reply } => {
                    self.remove_pane(pane_id);
                    let _ = reply.try_send(());
                }
                ColdSnapshotOp::ClearPane { pane_id, reply } => {
                    let _ = reply.try_send(self.clear_pane(pane_id));
                }
                ColdSnapshotOp::ClearAll(reply) => {
                    let _ = reply.try_send(self.clear_all());
                }
                ColdSnapshotOp::GcOnStartup { valid_panes, reply } => {
                    self.gc_on_startup(&valid_panes);
                    let _ = reply.try_send(());
                }
                #[cfg(test)]
                ColdSnapshotOp::PruneAt {
                    valid_panes,
                    keep_pane,
                    max_total_bytes,
                    now_secs,
                    reply,
                } => {
                    let dir_path = self.snapshots_dir();
                    if dir_path.try_exists().unwrap_or(false)
                        && let Ok(dir) = StateDirectory::open(&dir_path)
                    {
                        self.prune_with_dir_at(
                            &dir,
                            valid_panes.as_ref(),
                            keep_pane,
                            max_total_bytes,
                            now_secs,
                        );
                    }
                    let _ = reply.try_send(());
                }
            }
        }
    }

    fn effective_policy(&self) -> (ColdSnapshotPolicy, bool) {
        effective_policy_for(self.policy, self.boot_override)
    }

    fn policy_state(&mut self) -> corvid_protocol::wire::SnapshotPolicyState {
        let (policy, locked_off) = self.effective_policy();
        let locked_reason = locked_reason_for(self.boot_override).map(str::to_owned);
        if policy.enabled {
            let dir_path = self.snapshots_dir();
            if dir_path.try_exists().unwrap_or(false)
                && let Ok(dir) = StateDirectory::open(&dir_path)
            {
                self.prune_with_dir(&dir, None, None, policy.max_total_bytes);
            } else {
                self.saved_index.clear();
            }
        }
        let stored_panes = u32::try_from(self.saved_index.len()).unwrap_or(u32::MAX);
        let stored_bytes = self
            .saved_index
            .values()
            .fold(0u64, |acc, (_, bytes)| acc.saturating_add(*bytes));
        let oldest_saved_unix_secs = self.saved_index.values().map(|(ts, _)| *ts).min();
        let newest_saved_unix_secs = self.saved_index.values().map(|(ts, _)| *ts).max();
        corvid_protocol::wire::SnapshotPolicyState {
            policy: Some(policy_to_wire(policy)),
            locked_off,
            locked_reason,
            stored_panes,
            stored_bytes,
            oldest_saved_unix_secs,
            newest_saved_unix_secs,
        }
    }

    fn set_policy(&mut self, next: ColdSnapshotPolicy, bytes: &[u8]) -> Result<ColdSnapshotPolicy> {
        let dir = StateDirectory::create_all(&self.state_dir)?;
        dir.replace_private_file(POLICY_FILE, bytes)?;
        self.policy = next;
        self.policy_tx.send_replace(next);
        if !next.enabled {
            let _ = self.clear_all();
        }
        Ok(self.effective_policy().0)
    }

    fn save_blob(&mut self, pane_id: Uuid, blob: &[u8]) -> Result<()> {
        let (latest_policy, _) = self.effective_policy();
        if !latest_policy.enabled {
            return Ok(());
        }
        let dir = StateDirectory::create_all(&self.snapshots_dir())?;
        dir.replace_private_file(&file_name(pane_id), blob)?;
        self.prune_with_dir(&dir, None, Some(pane_id), latest_policy.max_total_bytes);
        Ok(())
    }

    fn load_for_restore_at(&mut self, pane_id: Uuid, now_secs: u64) -> Option<ColdSnapshotSeed> {
        let (policy, _) = self.effective_policy();
        if !policy.enabled {
            return None;
        }
        let snapshots_dir = self.snapshots_dir();
        if !snapshots_dir.try_exists().ok()? {
            return None;
        }
        let dir = StateDirectory::open(&snapshots_dir).ok()?;
        let name = file_name(pane_id);
        let max_blob = max_file_bytes(true);
        let bytes = match dir.read_private_file(&name, max_blob) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                self.saved_index.remove(&pane_id);
                return None;
            }
            Err(_) => {
                let _ = dir.remove_private_file(&name);
                self.saved_index.remove(&pane_id);
                return None;
            }
        };
        let Ok((header, gzip_payload)) = parse_blob(&bytes) else {
            let _ = dir.remove_private_file(&name);
            self.saved_index.remove(&pane_id);
            return None;
        };
        if !self.header_valid(&header, Some(pane_id), now_secs)
            || sha256_hex(gzip_payload) != header.sha256
        {
            let _ = dir.remove_private_file(&name);
            self.saved_index.remove(&pane_id);
            return None;
        }
        let allow_kitty = policy.include_kitty_images && header.includes_kitty_images;
        let kitty_policy = if allow_kitty {
            KittyGraphicsPolicy::remote()
        } else {
            KittyGraphicsPolicy::disabled()
        };
        Some(ColdSnapshotSeed {
            gzip_payload: gzip_payload.to_vec(),
            max_uncompressed_bytes: max_uncompressed_bytes(header.includes_kitty_images),
            kitty_policy,
            banner_label: format_utc_timestamp(header.saved_unix_secs),
            viewport: Viewport::new(header.cols, header.rows).ok(),
        })
    }

    fn remove_pane(&mut self, pane_id: Uuid) {
        self.saved_index.remove(&pane_id);
        let dir_path = self.snapshots_dir();
        if !dir_path.try_exists().unwrap_or(false) {
            return;
        }
        if let Ok(dir) = StateDirectory::open(&dir_path) {
            let _ = dir.remove_private_file(&file_name(pane_id));
        }
    }

    fn clear_pane(&mut self, pane_id: Uuid) -> Result<corvid_protocol::wire::SnapshotsCleared> {
        self.saved_index.remove(&pane_id);
        let dir_path = self.snapshots_dir();
        if !dir_path.try_exists()? {
            return Ok(corvid_protocol::wire::SnapshotsCleared {
                removed_count: 0,
                freed_bytes: 0,
            });
        }
        let dir = StateDirectory::open(&dir_path)?;
        let name = file_name(pane_id);
        let file_bytes = dir
            .read_private_file_prefix(&name, 0)
            .ok()
            .flatten()
            .map_or(0, |(_, total_len)| total_len);
        let removed = dir.remove_private_file(&name)?;
        Ok(corvid_protocol::wire::SnapshotsCleared {
            removed_count: u32::from(removed),
            freed_bytes: if removed { file_bytes } else { 0 },
        })
    }

    fn clear_all(&mut self) -> Result<corvid_protocol::wire::SnapshotsCleared> {
        self.saved_index.clear();
        let dir_path = self.snapshots_dir();
        if !dir_path.try_exists()? {
            return Ok(corvid_protocol::wire::SnapshotsCleared {
                removed_count: 0,
                freed_bytes: 0,
            });
        }
        let dir = StateDirectory::open(&dir_path)?;
        let mut removed_count = 0u32;
        let mut freed_bytes = 0u64;
        for name in dir.list_private_file_names()? {
            if !name.ends_with(EXTENSION) {
                continue;
            }
            let file_bytes = dir
                .read_private_file_prefix(&name, 0)
                .ok()
                .flatten()
                .map_or(0, |(_, total_len)| total_len);
            if dir.remove_private_file(&name)? {
                removed_count = removed_count.saturating_add(1);
                freed_bytes = freed_bytes.saturating_add(file_bytes);
            }
        }
        Ok(corvid_protocol::wire::SnapshotsCleared {
            removed_count,
            freed_bytes,
        })
    }

    fn gc_on_startup(&mut self, valid_panes: &HashSet<Uuid>) {
        let (policy, _) = self.effective_policy();
        if !policy.enabled {
            let _ = self.clear_all();
            return;
        }
        let dir_path = self.snapshots_dir();
        if !dir_path.try_exists().unwrap_or(false) {
            return;
        }
        if let Ok(dir) = StateDirectory::open(&dir_path) {
            self.prune_with_dir(&dir, Some(valid_panes), None, policy.max_total_bytes);
        }
    }

    fn prune_with_dir(
        &mut self,
        dir: &StateDirectory,
        valid_panes: Option<&HashSet<Uuid>>,
        keep_pane: Option<Uuid>,
        max_total_bytes: u64,
    ) {
        self.prune_with_dir_at(
            dir,
            valid_panes,
            keep_pane,
            max_total_bytes,
            now_unix_secs(),
        );
    }

    fn prune_with_dir_at(
        &mut self,
        dir: &StateDirectory,
        valid_panes: Option<&HashSet<Uuid>>,
        keep_pane: Option<Uuid>,
        max_total_bytes: u64,
        now_secs: u64,
    ) {
        let Ok(names) = dir.list_private_file_names() else {
            return;
        };
        struct Entry {
            name: String,
            pane_id: Uuid,
            saved_unix_secs: u64,
            file_bytes: u64,
        }
        let mut valid = Vec::new();
        let mut total_bytes = 0u64;
        for name in names {
            let Some(expected_pane) = parse_file_pane_id(&name) else {
                if name.ends_with(EXTENSION) {
                    let _ = dir.remove_private_file(&name);
                }
                continue;
            };
            if valid_panes.is_some_and(|panes| !panes.contains(&expected_pane)) {
                let _ = dir.remove_private_file(&name);
                continue;
            }
            let Ok(Some((prefix, total_len))) =
                dir.read_private_file_prefix(&name, (FILE_PREFIX_LEN + MAX_HEADER_BYTES) as u64)
            else {
                let _ = dir.remove_private_file(&name);
                continue;
            };
            let Ok((header, _)) = parse_header_prefix(&prefix) else {
                let _ = dir.remove_private_file(&name);
                continue;
            };
            if !self.header_valid(&header, Some(expected_pane), now_secs)
                || total_len > max_file_bytes(header.includes_kitty_images)
            {
                let _ = dir.remove_private_file(&name);
                continue;
            }
            total_bytes = total_bytes.saturating_add(total_len);
            valid.push(Entry {
                name,
                pane_id: header.pane_id,
                saved_unix_secs: header.saved_unix_secs,
                file_bytes: total_len,
            });
        }
        if total_bytes > max_total_bytes {
            valid.sort_by_key(|entry| (entry.saved_unix_secs, entry.pane_id));
            let mut evicted = HashSet::new();
            for entry in &valid {
                if total_bytes <= max_total_bytes {
                    break;
                }
                if keep_pane == Some(entry.pane_id) {
                    continue;
                }
                if dir.remove_private_file(&entry.name).unwrap_or(false) {
                    total_bytes = total_bytes.saturating_sub(entry.file_bytes);
                    evicted.insert(entry.pane_id);
                }
            }
            valid.retain(|entry| !evicted.contains(&entry.pane_id));
        }
        let rebuilt: HashMap<Uuid, (u64, u64)> = valid
            .into_iter()
            .map(|entry| (entry.pane_id, (entry.saved_unix_secs, entry.file_bytes)))
            .collect();
        self.saved_index = rebuilt;
    }

    fn header_valid(
        &self,
        header: &ColdSnapshotHeader,
        expected_pane: Option<Uuid>,
        now_secs: u64,
    ) -> bool {
        header.schema_version == FILE_SCHEMA_VERSION
            && header.host_id == self.host_id
            && expected_pane.is_none_or(|pane| header.pane_id == pane)
            && owner_uid_matches(header.owner_uid)
            && now_secs <= header.expires_unix_secs
            && header.uncompressed_bytes <= max_uncompressed_bytes(header.includes_kitty_images)
            && header.ghostty_compat_version == corvid_vt::GHOSTTY_COMPAT_VERSION
    }

    fn snapshots_dir(&self) -> PathBuf {
        self.state_dir.join(SNAPSHOT_DIR)
    }
}

pub(crate) fn policy_from_wire(
    config: &corvid_protocol::wire::SnapshotPolicyConfig,
) -> ColdSnapshotPolicy {
    ColdSnapshotPolicy {
        enabled: config.enabled,
        include_kitty_images: config.include_kitty_images,
        ttl_hours: config.ttl_hours,
        max_total_bytes: config.max_total_bytes,
        checkpoint_interval_secs: config.checkpoint_interval_secs,
    }
    .normalized()
}

pub(crate) fn policy_to_wire(
    policy: ColdSnapshotPolicy,
) -> corvid_protocol::wire::SnapshotPolicyConfig {
    corvid_protocol::wire::SnapshotPolicyConfig {
        enabled: policy.enabled,
        include_kitty_images: policy.include_kitty_images,
        ttl_hours: policy.ttl_hours,
        max_total_bytes: policy.max_total_bytes,
        checkpoint_interval_secs: policy.checkpoint_interval_secs,
    }
}

pub(crate) fn compress_cold_snapshot(
    screen: &TerminalScreen,
    include_kitty_images: bool,
    max_compressed_bytes: u64,
) -> Result<ExportedColdSnapshot> {
    let limit = max_compressed_bytes.min(max_compressed_bytes_cap(include_kitty_images));
    let mut encoder = GzEncoder::new(LimitWriter::new(Vec::new(), limit), Compression::fast());
    let export = screen.export_cold_snapshot(&mut encoder, include_kitty_images)?;
    let writer = encoder.finish()?;
    let gzip_payload = writer.into_inner();
    ensure!(
        export.uncompressed_bytes <= max_uncompressed_bytes(export.includes_kitty_images),
        "cold snapshot uncompressed size exceeds limit"
    );
    Ok(ExportedColdSnapshot {
        gzip_payload,
        cols: export.cols,
        rows: export.rows,
        uncompressed_bytes: export.uncompressed_bytes,
        includes_kitty_images: export.includes_kitty_images,
    })
}

pub(crate) fn decompress_cold_snapshot(
    gzip_payload: &[u8],
    max_uncompressed: u64,
) -> Result<Vec<u8>> {
    let decoder = GzDecoder::new(io::Cursor::new(gzip_payload));
    let mut out = Vec::new();
    decoder
        .take(max_uncompressed.saturating_add(1))
        .read_to_end(&mut out)?;
    ensure!(
        out.len() as u64 <= max_uncompressed,
        "decompressed cold snapshot exceeds limit"
    );
    Ok(out)
}

pub(crate) fn max_compressed_bytes(include_kitty_images: bool) -> u64 {
    if include_kitty_images {
        DEFAULT_MAX_COMPRESSED_KITTY_BYTES
    } else {
        DEFAULT_MAX_COMPRESSED_TEXT_BYTES
    }
}

fn max_compressed_bytes_cap(include_kitty_images: bool) -> u64 {
    max_compressed_bytes(include_kitty_images)
}

fn max_uncompressed_bytes(include_kitty_images: bool) -> u64 {
    if include_kitty_images {
        DEFAULT_MAX_UNCOMPRESSED_KITTY_BYTES
    } else {
        DEFAULT_MAX_UNCOMPRESSED_TEXT_BYTES
    }
}

fn max_file_bytes(include_kitty_images: bool) -> u64 {
    (FILE_PREFIX_LEN + MAX_HEADER_BYTES) as u64 + max_compressed_bytes(include_kitty_images)
}

fn file_name(pane_id: Uuid) -> String {
    format!("{pane_id}{EXTENSION}")
}

fn parse_file_pane_id(name: &str) -> Option<Uuid> {
    let raw = name.strip_suffix(EXTENSION)?;
    Uuid::parse_str(raw).ok()
}

fn parse_header_prefix(bytes: &[u8]) -> Result<(ColdSnapshotHeader, usize)> {
    ensure!(
        bytes.len() >= FILE_PREFIX_LEN && &bytes[..FILE_MAGIC.len()] == FILE_MAGIC,
        "invalid cold snapshot magic"
    );
    let header_len = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    ensure!(
        header_len > 0 && header_len <= MAX_HEADER_BYTES,
        "invalid cold snapshot header length"
    );
    let header_end = FILE_PREFIX_LEN + header_len;
    ensure!(bytes.len() >= header_end, "truncated cold snapshot header");
    let header: ColdSnapshotHeader = serde_json::from_slice(&bytes[FILE_PREFIX_LEN..header_end])?;
    Ok((header, header_end))
}

fn parse_blob(bytes: &[u8]) -> Result<(ColdSnapshotHeader, &[u8])> {
    let (header, header_end) = parse_header_prefix(bytes)?;
    Ok((header, &bytes[header_end..]))
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn current_owner_uid() -> Option<u32> {
    #[cfg(unix)]
    {
        Some(nix::unistd::geteuid().as_raw())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

fn owner_uid_matches(owner_uid: Option<u32>) -> bool {
    #[cfg(unix)]
    {
        owner_uid == Some(nix::unistd::geteuid().as_raw())
    }
    #[cfg(not(unix))]
    {
        owner_uid.is_none()
    }
}

fn running_as_root() -> bool {
    #[cfg(unix)]
    {
        nix::unistd::geteuid().is_root()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

pub(crate) fn format_utc_timestamp(unix_secs: u64) -> String {
    let secs_of_day = unix_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    // Howard Hinnant's civil-from-days algorithm.
    let z = (unix_secs / 86_400) as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02} {hour:02}:{minute:02} UTC")
}

struct LimitWriter<W> {
    inner: W,
    written: u64,
    limit: u64,
}

impl<W> LimitWriter<W> {
    fn new(inner: W, limit: u64) -> Self {
        Self {
            inner,
            written: 0,
            limit,
        }
    }

    fn into_inner(self) -> W {
        self.inner
    }
}

impl<W: Write> Write for LimitWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let next = self
            .written
            .checked_add(buf.len() as u64)
            .ok_or_else(|| io::Error::other("snapshot size overflow"))?;
        if next > self.limit {
            return Err(io::Error::other("cold snapshot exceeds size limit"));
        }
        let n = self.inner.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_core::Viewport;

    fn test_state_dir() -> (tempfile::TempDir, PathBuf) {
        #[cfg(unix)]
        let root = tempfile::tempdir_in(std::env::home_dir().unwrap()).unwrap();
        #[cfg(not(unix))]
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        (root, state)
    }

    #[test]
    fn formats_utc_timestamps_accurately() {
        assert_eq!(format_utc_timestamp(0), "1970-01-01 00:00 UTC");
        // 2026-12-18 07:10:00 UTC
        assert_eq!(format_utc_timestamp(1_797_577_800), "2026-12-18 07:10 UTC");
    }

    #[test]
    fn default_policy_is_opt_in_disabled_and_force_off_blocks_enabling() {
        let (_root, state) = test_state_dir();
        StateDirectory::create_all(&state).unwrap();
        let manager =
            ColdSnapshotManager::load(&state, "host-1".into(), ColdSnapshotBootOverride::Inherit)
                .unwrap();
        assert!(!manager.is_enabled());

        let screen = TerminalScreen::new(Viewport::new(40, 6).unwrap()).unwrap();
        let exported = compress_cold_snapshot(&screen, false, 1024 * 1024).unwrap();
        let pane_id = Uuid::new_v4();
        manager.save_exported(pane_id, &exported).unwrap();
        assert!(!state.join("snapshots").exists());

        let locked =
            ColdSnapshotManager::load(&state, "host-1".into(), ColdSnapshotBootOverride::ForceOff)
                .unwrap();
        assert!(!locked.is_enabled());
        assert!(locked.effective_policy().1);
        assert!(
            locked
                .set_policy(ColdSnapshotPolicy {
                    enabled: true,
                    ..Default::default()
                })
                .is_err()
        );
    }

    #[test]
    fn round_trips_compress_save_load_and_purges_on_disable_or_corruption() {
        let (_root, state) = test_state_dir();
        let manager =
            ColdSnapshotManager::load(&state, "host-1".into(), ColdSnapshotBootOverride::Inherit)
                .unwrap();
        manager
            .set_policy(ColdSnapshotPolicy {
                enabled: true,
                ..Default::default()
            })
            .unwrap();
        assert!(manager.is_enabled());

        let pane_id = Uuid::new_v4();
        let mut screen = TerminalScreen::new(Viewport::new(80, 8).unwrap()).unwrap();
        screen.process(b"saved-output-line\r\n").unwrap();
        let exported =
            compress_cold_snapshot(&screen, false, DEFAULT_MAX_COMPRESSED_TEXT_BYTES).unwrap();
        manager.save_exported(pane_id, &exported).unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_path = state.join("snapshots").join(file_name(pane_id));
            let mode = std::fs::metadata(file_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let seed = manager.load_for_restore(pane_id).expect("saved seed");
        let raw =
            decompress_cold_snapshot(&seed.gzip_payload, seed.max_uncompressed_bytes).unwrap();
        let restored = TerminalScreen::from_cold_snapshot(
            io::Cursor::new(raw),
            Viewport::new(80, 8).unwrap(),
            seed.kitty_policy,
            Some(&seed.banner_label),
        )
        .unwrap();
        let text = restored.snapshot().unwrap().contents();
        assert!(text.contains("saved-output-line"));
        assert!(text.contains("Restored scrollback"));

        // Tampering with payload invalidates checksum and removes the bad file (fail-open).
        let snap_dir = StateDirectory::open(&state.join("snapshots")).unwrap();
        let mut tampered = snap_dir
            .read_private_file(&file_name(pane_id), max_file_bytes(false))
            .unwrap()
            .unwrap();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xff;
        snap_dir
            .replace_private_file(&file_name(pane_id), &tampered)
            .unwrap();
        assert!(manager.load_for_restore(pane_id).is_none());
        assert!(!state.join("snapshots").join(file_name(pane_id)).exists());

        // Re-save and verify policy_state / clear_pane / disabling purges files cleanly.
        manager.save_exported(pane_id, &exported).unwrap();
        let policy_state = manager.policy_state();
        assert_eq!(policy_state.stored_panes, 1);
        assert!(policy_state.stored_bytes > 0);
        assert!(policy_state.oldest_saved_unix_secs.is_some());
        assert_eq!(
            manager.saved_timestamps().get(&pane_id).copied(),
            policy_state.oldest_saved_unix_secs
        );

        let cleared_other = manager.clear_pane(Uuid::new_v4()).unwrap();
        assert_eq!(cleared_other.removed_count, 0);
        assert_eq!(cleared_other.freed_bytes, 0);
        let cleared_pane = manager.clear_pane(pane_id).unwrap();
        assert_eq!(cleared_pane.removed_count, 1);
        assert_eq!(cleared_pane.freed_bytes, policy_state.stored_bytes);
        assert_eq!(manager.policy_state().stored_panes, 0);

        manager.save_exported(pane_id, &exported).unwrap();
        assert!(state.join("snapshots").join(file_name(pane_id)).exists());
        manager
            .set_policy(ColdSnapshotPolicy {
                enabled: false,
                ..Default::default()
            })
            .unwrap();
        assert!(!state.join("snapshots").join(file_name(pane_id)).exists());
        assert_eq!(manager.policy_state().stored_panes, 0);

        // ForceOn initializes enabled=true at load time but can be turned off at runtime.
        let force_on =
            ColdSnapshotManager::load(&state, "host-1".into(), ColdSnapshotBootOverride::ForceOn)
                .unwrap();
        assert!(force_on.is_enabled());
        force_on
            .set_policy(ColdSnapshotPolicy {
                enabled: false,
                ..Default::default()
            })
            .unwrap();
        assert!(!force_on.is_enabled());
    }

    #[test]
    fn gc_removes_expired_orphaned_and_oldest_over_quota_files() {
        let (_root, state) = test_state_dir();
        let manager =
            ColdSnapshotManager::load(&state, "host-1".into(), ColdSnapshotBootOverride::ForceOn)
                .unwrap();

        let dir = StateDirectory::create_all(&state.join("snapshots")).unwrap();
        let keep_valid = Uuid::new_v4();
        let old_valid = Uuid::new_v4();
        let expired_valid = Uuid::new_v4();
        let orphan = Uuid::new_v4();
        let wrong_host = Uuid::new_v4();

        let big_payload = vec![0x41u8; 3 * 1024 * 1024];
        let small_payload = vec![0x42u8; 64];
        let now = 1_797_577_800u64;

        let write_entry = |pane_id: Uuid, host: &str, saved: u64, expires: u64, payload: &[u8]| {
            let hdr = ColdSnapshotHeader {
                schema_version: FILE_SCHEMA_VERSION,
                host_id: host.to_owned(),
                pane_id,
                saved_unix_secs: saved,
                expires_unix_secs: expires,
                cols: 80,
                rows: 24,
                uncompressed_bytes: 128,
                includes_kitty_images: false,
                owner_uid: current_owner_uid(),
                ghostty_compat_version: corvid_vt::GHOSTTY_COMPAT_VERSION.to_owned(),
                sha256: sha256_hex(payload),
            };
            let hdr_bytes = serde_json::to_vec(&hdr).unwrap();
            let mut blob = Vec::new();
            blob.extend_from_slice(FILE_MAGIC);
            blob.extend_from_slice(&(hdr_bytes.len() as u32).to_le_bytes());
            blob.extend_from_slice(&hdr_bytes);
            blob.extend_from_slice(payload);
            dir.replace_private_file(&file_name(pane_id), &blob)
                .unwrap();
        };

        write_entry(old_valid, "host-1", now - 200, now + 1000, &big_payload);
        write_entry(keep_valid, "host-1", now - 10, now + 1000, &big_payload);
        write_entry(expired_valid, "host-1", now - 500, now - 1, &small_payload);
        write_entry(orphan, "host-1", now - 10, now + 1000, &small_payload);
        write_entry(
            wrong_host,
            "other-host",
            now - 10,
            now + 1000,
            &small_payload,
        );

        let valid_panes: HashSet<Uuid> = [keep_valid, old_valid, expired_valid, wrong_host]
            .into_iter()
            .collect();
        manager.prune_at(Some(&valid_panes), None, MIN_TOTAL_BYTES, now);

        let snap_path = state.join("snapshots");
        assert!(snap_path.join(file_name(keep_valid)).exists());
        assert!(!snap_path.join(file_name(old_valid)).exists());
        assert!(!snap_path.join(file_name(expired_valid)).exists());
        assert!(!snap_path.join(file_name(orphan)).exists());
        assert!(!snap_path.join(file_name(wrong_host)).exists());
    }

    #[cfg(unix)]
    mod unix_e2e_tests {
        use std::os::unix::ffi::OsStringExt;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;

        use corvid_core::layout::{Axis, CloseTarget, Layout, Location};

        use super::*;
        use crate::runtime::executor::time::{sleep, timeout};
        use crate::sync::metadata;
        use crate::terminal::{Keymap, Launch, TuiViewport};
        use crate::workspaces::{AttachTarget, Workspaces};

        fn shell_target(work_dir: &Path, existing: Option<Location>, script: &str) -> AttachTarget {
            AttachTarget {
                terminal_id: None,
                workspace: existing.map(|loc| loc.workspace),
                tab: existing.map(|loc| loc.tab),
                pane: existing.map(|loc| loc.pane),
                new_workspace: None,
                workspace_directory: None,
                fallback_directory: Some(work_dir.to_path_buf()),
                new_tab: None,
                keymap: Keymap::default(),
                viewport: TuiViewport {
                    outer: Viewport::new(80, 24).unwrap(),
                    status_bar: false,
                    cell_width_px: 0,
                    cell_height_px: 0,
                },
                launch: Some(Launch {
                    argv: vec![
                        std::ffi::OsString::from("/bin/sh"),
                        std::ffi::OsString::from("-c"),
                        std::ffi::OsString::from_vec(script.as_bytes().to_vec()),
                    ],
                    cwd: Some(work_dir.to_path_buf()),
                    use_shell_env: false,
                    ..Default::default()
                }),
                take_over: false,
                expected_terminal: None,
                resume_token: None,
                issue_resume_token: false,
                offer_recovery: false,
                terminal_colors: None,
                palette_shortcut_hint: None,
                plugin_panes_enabled: false,
            }
        }

        async fn wait_for_history_line(
            active: &crate::workspaces::Active,
            needle: &str,
        ) -> Vec<String> {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let (terminal, route) = active.terminal_handle().expect("terminal active");
                let history = terminal
                    .history(route, false)
                    .await
                    .expect("read terminal history");
                if history.lines.iter().any(|line| line.contains(needle)) {
                    return history.lines;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for '{needle}' in terminal history: {:?}",
                    history.lines
                );
                sleep(Duration::from_millis(20)).await;
            }
        }

        #[compio::test]
        async fn cold_restart_restores_scrollback_and_divider() {
            let (root, state) = test_state_dir();
            let work_dir = root.path().join("work");
            std::fs::create_dir_all(&work_dir).unwrap();

            let loc = {
                let directory = StateDirectory::create_all(&state).unwrap();
                let lock = directory.lock_storage().unwrap();
                let (mut view, metadata, store_task) = metadata::start(directory, lock).unwrap();
                let manager = Arc::new(
                    ColdSnapshotManager::load(
                        &state,
                        "host-1".into(),
                        ColdSnapshotBootOverride::ForceOn,
                    )
                    .unwrap(),
                );
                let workspaces = Workspaces::new_with_cold_snapshots(
                    metadata.clone(),
                    Some(Arc::clone(&manager)),
                );

                let active = workspaces
                    .attach(
                        Uuid::new_v4(),
                        shell_target(
                            &work_dir,
                            None,
                            "printf 'BEFORE_REBOOT_MARKER\\n'; sleep 10",
                        ),
                        None,
                    )
                    .await
                    .expect("attach Boot 1");
                let loc = active.location;
                wait_for_history_line(&active, "BEFORE_REBOOT_MARKER").await;

                workspaces
                    .flush_cold_snapshots(Duration::from_secs(10))
                    .await;
                assert!(
                    timeout(Duration::from_secs(5), view.wait_saved())
                        .await
                        .unwrap()
                );

                drop(active);
                workspaces.shutdown().await.unwrap();
                drop(workspaces);
                drop(metadata);
                drop(view);
                timeout(Duration::from_secs(5), store_task.finish())
                    .await
                    .unwrap()
                    .unwrap();
                loc
            };

            let snap_file = state.join("snapshots").join(file_name(loc.pane));
            assert!(snap_file.exists(), "expected cold snapshot file on disk");
            let mode = std::fs::metadata(&snap_file).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);

            // Boot 2: reload layout & snapshots and start a fresh PTY in the same saved pane.
            let directory = StateDirectory::create_all(&state).unwrap();
            let lock = directory.lock_storage().unwrap();
            let (_view, metadata, store_task) = metadata::start(directory, lock).unwrap();
            let manager = Arc::new(
                ColdSnapshotManager::load(
                    &state,
                    "host-1".into(),
                    ColdSnapshotBootOverride::ForceOn,
                )
                .unwrap(),
            );
            let valid_panes: HashSet<Uuid> = metadata
                .layout()
                .locations()
                .map(|location| location.pane)
                .collect();
            manager.gc_on_startup(&valid_panes);
            assert!(snap_file.exists(), "GC must keep valid pane snapshot");

            let workspaces = Workspaces::new_with_cold_snapshots(metadata, Some(manager));
            let active = workspaces
                .attach(
                    Uuid::new_v4(),
                    shell_target(
                        &work_dir,
                        Some(loc),
                        "printf 'AFTER_REBOOT_MARKER\\n'; sleep 10",
                    ),
                    None,
                )
                .await
                .expect("attach Boot 2");
            let lines = wait_for_history_line(&active, "AFTER_REBOOT_MARKER").await;
            let joined = lines.join("\n");
            assert!(joined.contains("BEFORE_REBOOT_MARKER"), "history: {joined}");
            assert!(joined.contains("Restored scrollback"), "history: {joined}");
            assert!(joined.contains("AFTER_REBOOT_MARKER"), "history: {joined}");
            assert!(
                joined.find("BEFORE_REBOOT_MARKER").unwrap()
                    < joined.find("Restored scrollback").unwrap()
            );
            assert!(
                joined.find("Restored scrollback").unwrap()
                    < joined.find("AFTER_REBOOT_MARKER").unwrap()
            );

            drop(active);
            workspaces.shutdown().await.unwrap();
            drop(workspaces);
            timeout(Duration::from_secs(5), store_task.finish())
                .await
                .unwrap()
                .unwrap();
        }

        #[compio::test]
        async fn closing_pane_removes_saved_cold_snapshot() {
            let (root, state) = test_state_dir();
            let work_dir = root.path().join("work");
            std::fs::create_dir_all(&work_dir).unwrap();

            let directory = StateDirectory::create_all(&state).unwrap();
            let lock = directory.lock_storage().unwrap();
            let (_view, metadata, store_task) = metadata::start(directory, lock).unwrap();
            let mut layout = Layout::empty_terminal();
            let pane_a = layout.primary().unwrap();
            let pane_b = layout.split_pane(pane_a, Axis::Vertical).unwrap();
            metadata.update(Arc::new(layout));

            let manager = Arc::new(
                ColdSnapshotManager::load(
                    &state,
                    "host-1".into(),
                    ColdSnapshotBootOverride::ForceOn,
                )
                .unwrap(),
            );
            let workspaces = Workspaces::new_with_cold_snapshots(metadata, Some(manager));

            let active = workspaces
                .attach(
                    Uuid::new_v4(),
                    shell_target(
                        &work_dir,
                        Some(pane_b),
                        "printf 'CLOSE_TEST_LINE\\n'; sleep 10",
                    ),
                    None,
                )
                .await
                .expect("attach pane");
            wait_for_history_line(&active, "CLOSE_TEST_LINE").await;

            workspaces
                .flush_cold_snapshots(Duration::from_secs(10))
                .await;
            let snap_file = state.join("snapshots").join(file_name(pane_b.pane));
            assert!(
                snap_file.exists(),
                "snapshot must exist before closing pane"
            );

            workspaces
                .close(&active, CloseTarget::Pane(pane_b))
                .await
                .expect("close pane");

            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while snap_file.exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for closed pane snapshot removal"
                );
                sleep(Duration::from_millis(20)).await;
            }

            drop(active);
            workspaces.shutdown().await.unwrap();
            drop(workspaces);
            timeout(Duration::from_secs(5), store_task.finish())
                .await
                .unwrap()
                .unwrap();
        }

        #[compio::test]
        async fn default_inherit_policy_writes_no_cold_snapshots() {
            let (root, state) = test_state_dir();
            let work_dir = root.path().join("work");
            std::fs::create_dir_all(&work_dir).unwrap();

            let directory = StateDirectory::create_all(&state).unwrap();
            let lock = directory.lock_storage().unwrap();
            let (_view, metadata, store_task) = metadata::start(directory, lock).unwrap();
            let manager = Arc::new(
                ColdSnapshotManager::load(
                    &state,
                    "host-1".into(),
                    ColdSnapshotBootOverride::Inherit,
                )
                .unwrap(),
            );
            let workspaces = Workspaces::new_with_cold_snapshots(metadata, Some(manager));

            let active = workspaces
                .attach(
                    Uuid::new_v4(),
                    shell_target(&work_dir, None, "printf 'OPT_IN_OFF_LINE\\n'; sleep 10"),
                    None,
                )
                .await
                .expect("attach pane");
            wait_for_history_line(&active, "OPT_IN_OFF_LINE").await;

            workspaces
                .flush_cold_snapshots(Duration::from_secs(10))
                .await;
            drop(active);
            workspaces.shutdown().await.unwrap();
            drop(workspaces);
            timeout(Duration::from_secs(5), store_task.finish())
                .await
                .unwrap()
                .unwrap();

            assert!(!state.join("snapshots").exists());
        }

        #[compio::test]
        async fn restore_uses_workspace_viewport_or_cold_snapshot_viewport() {
            let (root, state) = test_state_dir();
            let work_dir = root.path().join("work");
            std::fs::create_dir_all(&work_dir).unwrap();
            let sleep_script = root.path().join("sleep.sh");
            std::fs::write(&sleep_script, "#!/bin/sh\nexec sleep 30\n").unwrap();
            std::fs::set_permissions(&sleep_script, std::fs::Permissions::from_mode(0o700))
                .unwrap();

            let saved_size = Viewport::new(90, 55).unwrap();
            let workspace_size = Viewport::new(84, 64).unwrap();
            let pane_snap;
            let pane_ws;
            let loc = {
                let directory = StateDirectory::create_all(&state).unwrap();
                let lock = directory.lock_storage().unwrap();
                let (_view, metadata, store_task) = metadata::start(directory, lock).unwrap();
                let mut layout = Layout::empty_terminal();
                pane_snap = layout.primary().unwrap();
                pane_ws = layout
                    .add_tab(pane_snap.workspace, "ws-tab".into())
                    .unwrap();
                metadata.update(Arc::new(layout));
                let saved_resume = crate::sync::metadata::SavedProgramResume {
                    argv: vec![sleep_script.to_str().unwrap().to_owned()],
                    cwd: Some(work_dir.to_str().unwrap().to_owned()),
                    cwd_required: true,
                    owner_uid: Some(nix::unistd::geteuid().as_raw()),
                    reported_unix_secs: 1_795_543_200,
                };
                metadata.observe_program_resume(pane_snap, Some(saved_resume.clone()));
                metadata.observe_program_resume(pane_ws, Some(saved_resume));

                let manager = Arc::new(
                    ColdSnapshotManager::load(
                        &state,
                        "host-1".into(),
                        ColdSnapshotBootOverride::ForceOn,
                    )
                    .unwrap(),
                );
                let workspaces =
                    Workspaces::new_with_cold_snapshots(metadata, Some(Arc::clone(&manager)));

                let mut target = shell_target(&work_dir, Some(pane_snap), "sleep 30");
                target.viewport.outer = saved_size;
                let active = workspaces
                    .attach(Uuid::new_v4(), target, None)
                    .await
                    .expect("attach pane_snap");
                workspaces
                    .flush_cold_snapshots(Duration::from_secs(10))
                    .await;
                drop(active);
                workspaces.shutdown().await.unwrap();
                drop(workspaces);
                timeout(Duration::from_secs(5), store_task.finish())
                    .await
                    .unwrap()
                    .unwrap();
                (pane_snap, pane_ws)
            };

            let directory = StateDirectory::open(&state).unwrap();
            let lock = directory.lock_storage().unwrap();
            let (_view, metadata, store_task) = metadata::start(directory, lock).unwrap();
            let manager = Arc::new(
                ColdSnapshotManager::load(
                    &state,
                    "host-1".into(),
                    ColdSnapshotBootOverride::ForceOn,
                )
                .unwrap(),
            );
            let workspaces = Workspaces::new_with_cold_snapshots(metadata, Some(manager));

            // Case 1: without a client, restore uses the cold snapshot's saved viewport (90x55).
            workspaces
                .restore_workspace(
                    &corvid_protocol::wire::RestoreWorkspace {
                        workspace_id: loc.0.workspace.to_string(),
                        pane_id: Some(loc.0.pane.to_string()),
                        mode: corvid_protocol::wire::SessionRestoreMode::Resume as i32,
                    },
                    "restore-cold-size",
                )
                .await
                .expect("restore pane_snap");
            wait_for_viewport(&workspaces, loc.0.pane, saved_size).await;
            wait_for_restored(&workspaces, loc.0.workspace, loc.0.pane).await;

            // Case 2: with an attached client viewport (84x64), restore uses workspace viewport.
            let mut target = shell_target(&work_dir, Some(loc.0), "sleep 30");
            target.launch = None;
            target.viewport.outer = workspace_size;
            let active = workspaces
                .attach(Uuid::new_v4(), target, None)
                .await
                .expect("attach at workspace_size");
            workspaces
                .restore_workspace(
                    &corvid_protocol::wire::RestoreWorkspace {
                        workspace_id: loc.1.workspace.to_string(),
                        pane_id: Some(loc.1.pane.to_string()),
                        mode: corvid_protocol::wire::SessionRestoreMode::Resume as i32,
                    },
                    "restore-ws-size",
                )
                .await
                .expect("restore pane_ws");
            wait_for_viewport(&workspaces, loc.1.pane, workspace_size).await;
            wait_for_restored(&workspaces, loc.1.workspace, loc.1.pane).await;

            drop(active);
            workspaces.shutdown().await.unwrap();
            drop(workspaces);
            timeout(Duration::from_secs(5), store_task.finish())
                .await
                .unwrap()
                .unwrap();
        }

        async fn wait_for_restored(workspaces: &Workspaces, workspace_id: Uuid, pane_id: Uuid) {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                let res = workspaces
                    .restore_workspace(
                        &corvid_protocol::wire::RestoreWorkspace {
                            workspace_id: workspace_id.to_string(),
                            pane_id: Some(pane_id.to_string()),
                            mode: corvid_protocol::wire::SessionRestoreMode::Inspect as i32,
                        },
                        "inspect-restored",
                    )
                    .await
                    .expect("inspect restore status");
                if res.panes.first().map(|p| p.status())
                    == Some(corvid_protocol::wire::PaneRestoreStatus::Resumed)
                {
                    return;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for pane {pane_id} restore completion"
                );
                sleep(Duration::from_millis(20)).await;
            }
        }

        async fn wait_for_viewport(workspaces: &Workspaces, pane_id: Uuid, expected: Viewport) {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                if workspaces.preview_viewport(pane_id).await == Some(expected) {
                    return;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for pane {pane_id} viewport {expected:?}"
                );
                sleep(Duration::from_millis(20)).await;
            }
        }
    }
}
