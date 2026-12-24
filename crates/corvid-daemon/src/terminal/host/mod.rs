use std::path::{Path, PathBuf};
use std::time::Duration;

use uuid::Uuid;

mod client;
mod native;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod scm_rights;
mod server;
mod wire;

pub(super) use client::Client;
pub(crate) use client::HostConfig;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use server::run_adopt_helper;
pub use server::run_helper;
pub(super) use wire::{Operation, ProgramResumeEventWire};

pub const COMMAND: &str = "terminal-host";
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub const ADOPT_COMMAND: &str = "terminal-host-adopt";
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub const LIVE_MIGRATE_CAPABILITY: &str = "live_migrate.v1";
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub const EVENT_NOTIFY_CAPABILITY: &str = "event_notify.v1";
const TICK: Duration = Duration::from_millis(8);
const IDLE_BACKOFF_MAX: Duration = Duration::from_millis(125);
const VERSION: u32 = 1;
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAX_SNAPSHOT_BYTES: u64 = 64 * 1024 * 1024;
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MIGRATE_SOCKET: &str = "migrate.sock";
#[cfg(any(target_os = "linux", target_os = "macos"))]
const NOTIFY_SOCKET: &str = "notify.sock";
pub(super) const COLD_EXPORT_FILE: &str = "cold-export.tmp";
pub(super) const COLD_SEED_ENV: &str = "CORVID_COLD_SNAPSHOT_SEED";
pub(super) const COLD_SEED_BANNER_ENV: &str = "CORVID_COLD_SNAPSHOT_BANNER";
pub(super) const COLD_SEED_MAX_BYTES_ENV: &str = "CORVID_COLD_SNAPSHOT_MAX_BYTES";
pub(super) const COLD_SEED_KITTY_ENV: &str = "CORVID_COLD_SNAPSHOT_KITTY";

pub(super) fn cold_seed_file_name(id: Uuid) -> String {
    format!("cold-seed-{}.gz", id.simple())
}

pub(super) fn remove_cold_seed_env(command: &mut portable_pty::CommandBuilder) {
    for key in [
        COLD_SEED_ENV,
        COLD_SEED_BANNER_ENV,
        COLD_SEED_MAX_BYTES_ENV,
        COLD_SEED_KITTY_ENV,
    ] {
        command.env_remove(key);
    }
}

fn directory(root: &Path, id: Uuid) -> PathBuf {
    root.join(format!("p-{:012x}", id.as_u128() >> 80))
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use corvid_protocol::COMMAND_TIMEOUT;

    use super::scm_rights;

    #[test]
    fn scm_rights_round_trips_payload_and_file_descriptors() {
        use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
        use std::os::fd::AsRawFd as _;
        use std::os::unix::net::UnixStream;

        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("payload.bin");
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&file_path)
            .unwrap();
        file.write_all(b"snapshot-bytes").unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();

        let (tx, rx) = UnixStream::pair().unwrap();
        scm_rights::set_stream_timeout(&tx, COMMAND_TIMEOUT).unwrap();
        scm_rights::set_stream_timeout(&rx, COMMAND_TIMEOUT).unwrap();

        let raw_fds = [file.as_raw_fd()];
        scm_rights::send_message_with_fds(&tx, b"HELLO", &raw_fds).unwrap();
        drop(file);
        drop(tx);

        let (payload, mut fds) = scm_rights::recv_message_with_fds(&rx).unwrap();
        assert_eq!(payload, b"HELLO");
        assert_eq!(fds.len(), 1);
        let mut received_file = std::fs::File::from(fds.remove(0));
        let mut contents = Vec::new();
        received_file.read_to_end(&mut contents).unwrap();
        assert_eq!(contents, b"snapshot-bytes");
    }
}
