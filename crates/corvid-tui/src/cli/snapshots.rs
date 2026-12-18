use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use corvid_client::ControlEndpoint;
use corvid_protocol::wire::{SnapshotPolicyConfig, SnapshotPolicyState, SnapshotsCleared};
use serde::Serialize;
use uuid::Uuid;

use crate::{daemon::bootstrap, runtime_path};

#[derive(Args)]
pub(crate) struct Options {
    /// Output machine-readable JSON instead of human-readable text.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Option<SnapshotCommand>,
}

#[derive(Subcommand)]
enum SnapshotCommand {
    /// Show the current cold snapshot policy, lock state, and disk usage.
    Status,
    /// Opt in to persisting cold terminal scrollback snapshots across reboots.
    Enable {
        /// Persist Kitty graphics image placements and payloads across reboots.
        #[arg(long, conflicts_with = "no_kitty_images")]
        kitty_images: bool,
        /// Strip Kitty graphics images when persisting snapshots.
        #[arg(long)]
        no_kitty_images: bool,
        /// Retention period in hours before saved snapshots expire (1..=720).
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=720))]
        ttl_hours: Option<u32>,
        /// Total disk storage cap in MiB across all saved panes (4..=512).
        #[arg(long, value_parser = clap::value_parser!(u64).range(4..=512))]
        max_total_mb: Option<u64>,
        /// Background checkpoint interval in seconds (15..=3600).
        #[arg(long, value_parser = clap::value_parser!(u64).range(15..=3600))]
        checkpoint_interval_secs: Option<u64>,
    },
    /// Disable cold snapshot persistence and purge all saved snapshots from disk.
    Disable,
    /// Delete saved cold snapshot files from disk without changing the policy.
    Clear {
        /// Clear only the saved snapshot for this pane UUID.
        #[arg(long, value_name = "PANE_ID")]
        pane: Option<Uuid>,
    },
}

#[derive(Debug, Serialize)]
struct PolicyJson {
    enabled: bool,
    include_kitty_images: bool,
    ttl_hours: u32,
    max_total_bytes: u64,
    checkpoint_interval_secs: u64,
    locked_off: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    locked_reason: Option<String>,
    stored_panes: u32,
    stored_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    oldest_saved_unix_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    newest_saved_unix_secs: Option<u64>,
}

impl PolicyJson {
    fn from_wire(state: &SnapshotPolicyState) -> Self {
        let policy = state.policy.unwrap_or_default();
        Self {
            enabled: policy.enabled,
            include_kitty_images: policy.include_kitty_images,
            ttl_hours: policy.ttl_hours,
            max_total_bytes: policy.max_total_bytes,
            checkpoint_interval_secs: policy.checkpoint_interval_secs,
            locked_off: state.locked_off,
            locked_reason: state.locked_reason.clone(),
            stored_panes: state.stored_panes,
            stored_bytes: state.stored_bytes,
            oldest_saved_unix_secs: state.oldest_saved_unix_secs,
            newest_saved_unix_secs: state.newest_saved_unix_secs,
        }
    }
}

#[derive(Debug, Serialize)]
struct ClearedJson {
    removed_count: u32,
    freed_bytes: u64,
}

pub(crate) fn run(options: Options, runtime_dir: Option<PathBuf>) -> Result<u32> {
    crate::execute(move || run_async(options, runtime_dir))
}

async fn run_async(options: Options, runtime_dir: Option<PathBuf>) -> Result<u32> {
    let runtime = runtime_path(runtime_dir)?;
    let endpoint = ControlEndpoint::Local(runtime.clone());
    let json = options.json;

    match options.command.unwrap_or(SnapshotCommand::Status) {
        SnapshotCommand::Status => {
            let state = match endpoint.snapshot_policy().await {
                Ok(state) => state,
                Err(error) if corvid_client::daemon_missing(&error) => {
                    return Err(error.context(
                        "The Corvid daemon is not running. Run corvid or corvid ensure-daemon first",
                    ));
                }
                Err(error) => return Err(error),
            };
            print_policy(&state, json)?;
        }
        SnapshotCommand::Enable {
            kitty_images,
            no_kitty_images,
            ttl_hours,
            max_total_mb,
            checkpoint_interval_secs,
        } => {
            ensure_daemon_running(&runtime).await?;
            let current = endpoint.snapshot_policy().await?;
            let mut policy = current.policy.unwrap_or_else(default_wire_policy);
            policy.enabled = true;
            if kitty_images {
                policy.include_kitty_images = true;
            } else if no_kitty_images {
                policy.include_kitty_images = false;
            }
            if let Some(hours) = ttl_hours {
                policy.ttl_hours = hours;
            }
            if let Some(mb) = max_total_mb {
                policy.max_total_bytes = mb.saturating_mul(1024 * 1024);
            }
            if let Some(secs) = checkpoint_interval_secs {
                policy.checkpoint_interval_secs = secs;
            }
            let updated = endpoint.set_snapshot_policy(policy).await?;
            print_policy(&updated, json)?;
        }
        SnapshotCommand::Disable => {
            ensure_daemon_running(&runtime).await?;
            let current = endpoint.snapshot_policy().await?;
            let mut policy = current.policy.unwrap_or_else(default_wire_policy);
            policy.enabled = false;
            let updated = endpoint.set_snapshot_policy(policy).await?;
            print_policy(&updated, json)?;
        }
        SnapshotCommand::Clear { pane } => {
            ensure_daemon_running(&runtime).await?;
            let cleared = endpoint.clear_snapshots(pane).await?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&ClearedJson {
                        removed_count: cleared.removed_count,
                        freed_bytes: cleared.freed_bytes,
                    })?
                );
            } else {
                println!("{}", format_cleared(&cleared, pane));
            }
        }
    }
    Ok(0)
}

async fn ensure_daemon_running(runtime: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        bootstrap::ensure_cli(runtime).await
    }
    #[cfg(windows)]
    {
        let state = corvid_client::daemon_control::state_path(None)?;
        bootstrap::ensure_with_install(|| {
            crate::platform::windows::ensure_daemon(runtime, &state, false, None)
        })
        .await
    }
}

fn default_wire_policy() -> SnapshotPolicyConfig {
    SnapshotPolicyConfig {
        enabled: false,
        include_kitty_images: false,
        ttl_hours: 168,
        max_total_bytes: 64 * 1024 * 1024,
        checkpoint_interval_secs: 60,
    }
}

fn print_policy(state: &SnapshotPolicyState, json: bool) -> Result<()> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&PolicyJson::from_wire(state))
                .context("formatting snapshot policy JSON")?
        );
    } else {
        println!("{}", format_policy_state(state));
    }
    Ok(())
}

fn format_policy_state(state: &SnapshotPolicyState) -> String {
    let policy = state.policy.unwrap_or_default();
    let status = if state.locked_off {
        "locked off"
    } else if policy.enabled {
        "enabled"
    } else {
        "disabled (opt-in)"
    };
    let mut lines = vec![format!("Cold snapshots: {status}")];
    if let Some(reason) = state.locked_reason.as_deref() {
        lines.push(format!("Lock reason: {reason}"));
    }
    let kitty = if policy.include_kitty_images {
        "included"
    } else {
        "stripped"
    };
    let max_mb = policy.max_total_bytes / (1024 * 1024);
    lines.push(format!("Kitty images: {kitty}"));
    lines.push(format!("Retention TTL: {} hours", policy.ttl_hours));
    lines.push(format!("Storage budget: {max_mb} MiB"));
    lines.push(format!(
        "Checkpoint interval: {}s",
        policy.checkpoint_interval_secs
    ));
    let pane_word = if state.stored_panes == 1 {
        "pane"
    } else {
        "panes"
    };
    lines.push(format!(
        "Stored snapshots: {} {pane_word} ({})",
        state.stored_panes,
        format_bytes(state.stored_bytes)
    ));
    lines.join("\n")
}

fn format_cleared(cleared: &SnapshotsCleared, pane: Option<Uuid>) -> String {
    let pane_word = if cleared.removed_count == 1 {
        "snapshot"
    } else {
        "snapshots"
    };
    match pane {
        Some(id) if cleared.removed_count == 0 => {
            format!("No saved snapshot found for pane {id}.")
        }
        Some(id) => format!(
            "Removed {} {pane_word} for pane {id} ({} freed).",
            cleared.removed_count,
            format_bytes(cleared.freed_bytes)
        ),
        None => format!(
            "Removed {} saved {pane_word} ({} freed).",
            cleared.removed_count,
            format_bytes(cleared.freed_bytes)
        ),
    }
}

fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        snapshots: Options,
    }

    #[test]
    fn parses_snapshot_cli_subcommands_and_bounds() {
        let default = Wrapper::try_parse_from(["snapshots"]).unwrap();
        assert!(default.snapshots.command.is_none());
        assert!(!default.snapshots.json);

        let status_json = Wrapper::try_parse_from(["snapshots", "status", "--json"]).unwrap();
        assert!(matches!(
            status_json.snapshots.command,
            Some(SnapshotCommand::Status)
        ));
        assert!(status_json.snapshots.json);

        let enable = Wrapper::try_parse_from([
            "snapshots",
            "enable",
            "--kitty-images",
            "--ttl-hours",
            "48",
            "--max-total-mb",
            "128",
            "--checkpoint-interval-secs",
            "30",
        ])
        .unwrap();
        assert!(matches!(
            enable.snapshots.command,
            Some(SnapshotCommand::Enable {
                kitty_images: true,
                no_kitty_images: false,
                ttl_hours: Some(48),
                max_total_mb: Some(128),
                checkpoint_interval_secs: Some(30),
            })
        ));

        assert!(Wrapper::try_parse_from(["snapshots", "enable", "--ttl-hours", "0"]).is_err());
        assert!(Wrapper::try_parse_from(["snapshots", "enable", "--max-total-mb", "999"]).is_err());

        let pane = Uuid::new_v4();
        let clear =
            Wrapper::try_parse_from(["snapshots", "clear", "--pane", &pane.to_string()]).unwrap();
        assert!(matches!(
            clear.snapshots.command,
            Some(SnapshotCommand::Clear { pane: Some(id) }) if id == pane
        ));
    }

    #[test]
    fn formats_policy_and_byte_units() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.0 KiB");
        assert_eq!(format_bytes(3 * 1024 * 1024), "3.0 MiB");

        let rendered = format_policy_state(&SnapshotPolicyState {
            policy: Some(default_wire_policy()),
            locked_off: true,
            locked_reason: Some("Disabled by daemon startup flag.".into()),
            stored_panes: 0,
            stored_bytes: 0,
            oldest_saved_unix_secs: None,
            newest_saved_unix_secs: None,
        });
        assert!(rendered.contains("locked off"));
        assert!(rendered.contains("Disabled by daemon startup flag."));
        assert!(rendered.contains("0 panes (0 B)"));
    }
}
