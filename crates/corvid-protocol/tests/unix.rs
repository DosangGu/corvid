#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use compio::net::UnixListener;
use corvid_protocol::unix::{RuntimeDir, SocketRole};
use tempfile::TempDir;

fn test_parent() -> TempDir {
    // Keep paths short and avoid a world-writable ancestor.
    tempfile::tempdir_in(std::env::home_dir().unwrap()).unwrap()
}

fn path(parent: &TempDir) -> PathBuf {
    parent.path().join("runtime")
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(target_os = "linux")]
#[compio::test]
async fn terminal_host_sockets_support_long_private_runtime_paths() {
    let parent = test_parent();
    let path = parent.path().join("x".repeat(120));
    let runtime = RuntimeDir::create(&path).unwrap();
    let instance = runtime.lock_instance().unwrap();
    let server = instance.bind(SocketRole::TerminalHost).await.unwrap();
    let client = runtime.connect(SocketRole::TerminalHost).await.unwrap();
    let peer = server.accept().await.unwrap().unwrap();
    drop(peer);
    drop(client);
    drop(server);
    assert!(!path.join("pty.sock").exists());
}

#[test]
fn rejects_symlink_and_writable_runtime_ancestors() {
    let parent = test_parent();
    let actual = path(&parent);
    RuntimeDir::create(&actual).unwrap();
    let link = parent.path().join("link");
    symlink(&actual, &link).unwrap();

    assert!(RuntimeDir::open(&link).is_err());
    assert!(RuntimeDir::open(&actual.join("../runtime")).is_err());
    set_mode(parent.path(), 0o770);
    let parent_err = RuntimeDir::open(&actual).err().unwrap().to_string();
    assert!(parent_err.contains(&parent.path().display().to_string()));
    assert!(parent_err.contains("0770"));
    set_mode(parent.path(), 0o700);
    set_mode(&actual, 0o755);
    let dir_err = RuntimeDir::open(&actual).err().unwrap().to_string();
    assert!(dir_err.contains(&actual.display().to_string()));
    assert!(dir_err.contains("0755"));
}

#[compio::test]
async fn authenticates_both_peers_and_holds_exclusive_lock_until_socket_closes() {
    let parent = test_parent();
    let path = path(&parent);
    let runtime = RuntimeDir::create(&path).unwrap();
    let instance = runtime.lock_instance().unwrap();
    let server = instance.bind(SocketRole::Control).await.unwrap();
    assert!(runtime.lock_instance().is_err());

    let socket_path = path.join("control.sock");
    assert_eq!(
        fs::metadata(&socket_path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let client = RuntimeDir::open(&path).unwrap();
    let (client, peer) = corvid_async::join!(client.connect(SocketRole::Control), server.accept());
    assert!(client.is_ok());
    assert!(peer.unwrap().is_some());

    drop(server);
    assert!(!socket_path.exists());
    drop(instance);
    assert!(runtime.lock_instance().is_ok());
}

#[compio::test]
async fn preserves_live_socket_and_replaces_only_stale_owned_socket() {
    let parent = test_parent();
    let path = path(&parent);
    let runtime = RuntimeDir::create(&path).unwrap();
    let socket_path = path.join("control.sock");
    let live = UnixListener::bind(&socket_path).await.unwrap();
    set_mode(&socket_path, 0o600);

    let instance = runtime.lock_instance().unwrap();
    assert!(instance.bind(SocketRole::Control).await.is_err());
    assert!(socket_path.exists());
    assert!(live.accept().await.is_ok());
    drop(live);

    let replacement = instance.bind(SocketRole::Control).await.unwrap();
    assert!(runtime.connect(SocketRole::Control).await.is_ok());
    drop(replacement);

    fs::write(&socket_path, "retain this file").unwrap();
    assert!(instance.bind(SocketRole::Control).await.is_err());
    assert_eq!(fs::read_to_string(socket_path).unwrap(), "retain this file");
}

#[cfg(target_os = "macos")]
#[compio::test]
async fn rejects_overlong_socket_paths_and_authenticates_peer_pid() {
    let parent = test_parent();
    // The directory fits in sun_path on its own. The socket filename makes
    // the complete byte path too long, even though it has fewer characters.
    let suffix_bytes = 99_usize
        .saturating_sub(parent.path().as_os_str().len())
        .max(1);
    let name = "é".repeat(suffix_bytes / 2) + &"x".repeat(suffix_bytes % 2);
    let long = RuntimeDir::create(&parent.path().join(name)).unwrap();
    let instance = long.lock_instance().unwrap();
    let error = instance.bind(SocketRole::TerminalHost).await.err().unwrap();
    assert_eq!(error.to_string(), "invalid Unix socket path");
    let error = long.connect(SocketRole::TerminalHost).await.unwrap_err();
    assert_eq!(error.to_string(), "invalid Unix socket path");
    let runtime = RuntimeDir::create(&parent.path().join("short")).unwrap();
    let instance = runtime.lock_instance().unwrap();
    let server = instance.bind(SocketRole::TerminalHost).await.unwrap();
    let client = runtime.connect(SocketRole::TerminalHost).await.unwrap();
    let peer = server.accept().await.unwrap().unwrap();
    assert_eq!(
        corvid_protocol::unix::peer_pid(&peer).unwrap(),
        std::process::id()
    );
    assert_eq!(
        corvid_protocol::unix::peer_pid(&client).unwrap(),
        std::process::id()
    );
}

#[cfg(target_os = "macos")]
#[test]
fn rejects_macos_extended_acls_on_private_paths() {
    let parent = test_parent();
    let dir = path(&parent);
    let runtime = RuntimeDir::create(&dir).unwrap();
    runtime.replace_private_file("secret.json", b"{}").unwrap();
    assert_eq!(
        runtime.read_private_file("secret.json", 64).unwrap(),
        Some(b"{}".to_vec())
    );

    let secret = dir.join("secret.json");
    let status = std::process::Command::new("/bin/chmod")
        .args(["+a", "everyone allow read"])
        .arg(&secret)
        .status()
        .unwrap();
    assert!(status.success());
    assert!(runtime.read_private_file("secret.json", 64).is_err());

    let status = std::process::Command::new("/bin/chmod")
        .args(["+a", "everyone allow read"])
        .arg(&dir)
        .status()
        .unwrap();
    assert!(status.success());
    assert!(RuntimeDir::open(&dir).is_err());
}

#[test]
fn lists_peeks_prefix_and_removes_private_files_safely() {
    let parent = test_parent();
    let dir = path(&parent);
    let runtime = RuntimeDir::create_all(&dir).unwrap();

    runtime
        .replace_private_file("a.csnp", b"HEADER-BODY-123")
        .unwrap();
    runtime.replace_private_file("b.csnp", b"SECOND").unwrap();
    fs::write(dir.join(".corvid-temp"), b"ignore").unwrap();

    let mut listed = runtime.list_private_file_names().unwrap();
    listed.sort();
    assert_eq!(listed, vec!["a.csnp", "b.csnp"]);

    assert_eq!(
        runtime.read_private_file_prefix("a.csnp", 6).unwrap(),
        Some((b"HEADER".to_vec(), 15))
    );
    assert_eq!(
        runtime.read_private_file_prefix("missing", 6).unwrap(),
        None
    );

    assert!(runtime.remove_private_file("a.csnp").unwrap());
    assert!(!runtime.remove_private_file("a.csnp").unwrap());
    assert!(runtime.remove_private_file("../escape").is_err());
    assert!(runtime.read_private_file_prefix("sub/file", 6).is_err());

    let remaining = runtime.list_private_file_names().unwrap();
    assert_eq!(remaining, vec!["b.csnp"]);
}
