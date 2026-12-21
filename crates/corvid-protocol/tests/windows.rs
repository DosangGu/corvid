#![cfg(windows)]

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use compio::io::{AsyncReadExt, AsyncWriteExt};
use corvid_protocol::windows::security::{
    PrivateDescriptor, current_logon, current_user, process_logon, process_user,
    verify_private_registry,
};
use corvid_protocol::windows::{
    CompioPipeListener, DaemonPipe, StateDirectory, check_component, child_stdio_pipe,
    require_local_acl_volume, system_directory,
};
use windows_sys::Win32::Foundation::{ERROR_SUCCESS, HANDLE};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_ALL_ACCESS, REG_OPTION_NON_VOLATILE, RegCloseKey, RegCreateKeyExW,
    RegDeleteTreeW,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

static NONCE: AtomicU64 = AtomicU64::new(1);

fn unique_id() -> u64 {
    NONCE.fetch_add(1, Ordering::Relaxed)
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

struct RegKeyGuard(HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }
}

struct RegTreeCleanup(String);

impl Drop for RegTreeCleanup {
    fn drop(&mut self) {
        let wide = to_wide_null(&self.0);
        unsafe {
            RegDeleteTreeW(HKEY_CURRENT_USER, wide.as_ptr());
        }
    }
}

#[test]
fn security_current_user_logon_and_system_directory() {
    let user = current_user().expect("current_user");
    let logon = current_logon().expect("current_logon");
    let proc_user = unsafe { process_user(GetCurrentProcess()) }.expect("process_user");
    let proc_logon = unsafe { process_logon(GetCurrentProcess()) }.expect("process_logon");

    assert_eq!(user.as_bytes(), proc_user.as_bytes());
    assert_eq!(logon, proc_logon);

    let sys_dir = system_directory().expect("system_directory");
    assert!(sys_dir.is_absolute());
    assert!(sys_dir.is_dir());
}

#[test]
fn state_directory_rejects_invalid_paths_and_components() {
    assert!(check_component(OsStr::new("valid-name_1.json")).is_ok());

    for bad in ["", ".", "..", "a/b", "a\\b", "a:b"] {
        assert!(
            check_component(OsStr::new(bad)).is_err(),
            "expected component {bad:?} to be rejected"
        );
    }

    assert!(StateDirectory::open(Path::new("relative\\corvid")).is_err());
    assert!(StateDirectory::open(Path::new("C:\\corvid\\..\\other")).is_err());

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_string_lossy();
    let drive_letter = root.as_bytes()[0];
    if drive_letter.is_ascii_alphabetic() && root.as_bytes().get(1) == Some(&b':') {
        assert!(require_local_acl_volume(drive_letter).is_ok());
    }
    assert!(require_local_acl_volume(b'0').is_err());
}

#[test]
fn state_directory_create_read_replace_and_size_limit() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state_dir = temp.path().join("state");
    let state = StateDirectory::create_all(&state_dir).expect("create_all");

    state
        .replace_private_file("token.json", b"hello-world")
        .expect("replace_private_file");
    let data = state
        .read_private_file("token.json", 64)
        .expect("read_private_file");
    assert_eq!(data.as_deref(), Some(b"hello-world".as_slice()));

    state
        .replace_private_file("token.json", b"updated")
        .expect("overwrite replace_private_file");
    let updated = state
        .read_private_file("token.json", 64)
        .expect("read updated");
    assert_eq!(updated.as_deref(), Some(b"updated".as_slice()));

    assert!(state.read_private_file("token.json", 3).is_err());
}

#[test]
fn state_directory_rejects_directory_junction_reparse_point() {
    let temp = tempfile::tempdir().expect("tempdir");
    let real_target = temp.path().join("real_target");
    std::fs::create_dir_all(&real_target).expect("create target");

    let junction = temp.path().join("junction_link");
    let status = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&junction)
        .arg(&real_target)
        .output()
        .expect("run mklink /J");
    assert!(
        status.status.success(),
        "mklink /J failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );

    assert!(StateDirectory::open(&junction).is_err());
    assert!(StateDirectory::create_all(&junction).is_err());
}

#[test]
fn state_directory_rejects_hard_linked_private_file() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state_dir = temp.path().join("state");
    let state = StateDirectory::create_all(&state_dir).expect("create_all");
    state
        .replace_private_file("secret.txt", b"top-secret")
        .expect("write secret");

    let link_path = state_dir.join("secret_hardlink.txt");
    std::fs::hard_link(state_dir.join("secret.txt"), &link_path).expect("hard_link");

    assert!(state.read_private_file("secret.txt", 64).is_err());
}

#[test]
fn state_directory_rejects_inherited_and_extra_ace_acls() {
    let temp = tempfile::tempdir().expect("tempdir");
    let extra_dir = temp.path().join("extra_ace");
    let _state = StateDirectory::create_all(&extra_dir).expect("create_all");

    let grant = Command::new("icacls")
        .arg(&extra_dir)
        .args(["/grant", "*S-1-5-32-545:R"])
        .output()
        .expect("run icacls /grant");
    assert!(
        grant.status.success(),
        "icacls /grant failed: {}",
        String::from_utf8_lossy(&grant.stderr)
    );
    assert!(StateDirectory::open(&extra_dir).is_err());

    let inherited_dir = temp.path().join("inherited_ace");
    std::fs::create_dir_all(&inherited_dir).expect("create inherited_dir");
    let inherit = Command::new("icacls")
        .arg(&inherited_dir)
        .arg("/inheritance:e")
        .output()
        .expect("run icacls /inheritance:e");
    assert!(
        inherit.status.success(),
        "icacls /inheritance:e failed: {}",
        String::from_utf8_lossy(&inherit.stderr)
    );
    assert!(StateDirectory::open(&inherited_dir).is_err());
}

#[test]
fn verify_private_registry_accepts_private_key_and_rejects_default_key() {
    let user = current_user().expect("current_user");
    let base_path = format!(
        "Software\\CorvidTestPrivateRegistry_{}_{}",
        std::process::id(),
        unique_id()
    );
    let _cleanup = RegTreeCleanup(base_path.clone());

    let private_subkey = format!("{base_path}\\private");
    let default_subkey = format!("{base_path}\\default");

    let desc = PrivateDescriptor::registry(&user).expect("PrivateDescriptor::registry");
    let attrs = desc.attributes();
    let private_wide = to_wide_null(&private_subkey);
    let mut private_key: HKEY = std::ptr::null_mut();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            private_wide.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_ALL_ACCESS,
            &attrs,
            &mut private_key,
            std::ptr::null_mut(),
        )
    };
    assert_eq!(status, ERROR_SUCCESS, "RegCreateKeyExW private failed");
    let _private_guard = RegKeyGuard(private_key);
    verify_private_registry(private_key as HANDLE, &user)
        .expect("private registry key must verify");

    let default_wide = to_wide_null(&default_subkey);
    let mut default_key: HKEY = std::ptr::null_mut();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            default_wide.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_ALL_ACCESS,
            std::ptr::null(),
            &mut default_key,
            std::ptr::null_mut(),
        )
    };
    assert_eq!(status, ERROR_SUCCESS, "RegCreateKeyExW default failed");
    let _default_guard = RegKeyGuard(default_key);
    assert!(
        verify_private_registry(default_key as HANDLE, &user).is_err(),
        "default inherited registry key must be rejected"
    );
}

#[test]
fn state_directory_lock_contention_timeout_and_retry() {
    let temp = tempfile::tempdir().expect("tempdir");
    let state_dir = temp.path().join("state");
    let state = StateDirectory::create_all(&state_dir).expect("create_all");

    let guard = state.lock_storage().expect("initial lock_storage");
    assert!(
        state
            .lock_storage_with_timeout(Duration::from_millis(50))
            .is_err(),
        "lock_storage_with_timeout should fail while held"
    );

    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        drop(guard);
    });

    let reacquired = state
        .lock_storage_with_timeout(Duration::from_secs(2))
        .expect("lock_storage_with_timeout should succeed after release");
    drop(reacquired);
    releaser.join().expect("join releaser");

    let startup = state.lock_startup().expect("lock_startup");
    drop(startup);
    let instance = state.lock_instance().expect("lock_instance");
    drop(instance);
}

#[test]
fn named_pipe_daemon_scoped_busy_retry_pre_accept_disconnect_and_child_stdio() {
    let temp = tempfile::tempdir().expect("tempdir");
    let dir_path = temp.path().join("state");
    let state = StateDirectory::create_all(&dir_path).expect("create_all");

    let runtime = compio::runtime::Runtime::new().expect("compio runtime");
    runtime.block_on(async move {
        let (child_read_fd, parent_write_stdio) = child_stdio_pipe(true)
            .await
            .expect("child_stdio_pipe(true)");
        drop(child_read_fd);
        drop(parent_write_stdio);

        let (parent_read_fd, child_write_stdio) = child_stdio_pipe(false)
            .await
            .expect("child_stdio_pipe(false)");
        drop(parent_read_fd);
        drop(child_write_stdio);

        let mut listener = DaemonPipe::Client.bind_compio(&state).expect("bind_compio");

        // Pre-accept disconnect: connect and immediately drop before accept completes.
        let dir_clone = dir_path.clone();
        let pre_client = compio::runtime::spawn(async move {
            let stream = DaemonPipe::Client
                .connect_compio(&dir_clone)
                .await
                .expect("pre-accept connect");
            drop(stream);
        });

        // Second client connects shortly after; exercises ERROR_PIPE_BUSY retry while server
        // handles the first connection and re-arms the listener.
        let dir_clone2 = dir_path.clone();
        let real_client = compio::runtime::spawn(async move {
            compio::time::sleep(Duration::from_millis(20)).await;
            let mut stream = DaemonPipe::Client
                .connect_compio(&dir_clone2)
                .await
                .expect("connect_compio");
            let compio::BufResult(res, _) = stream.write_all(b"ping").await;
            res.expect("client write");
            let compio::BufResult(res, reply) = stream.read_exact(vec![0u8; 4]).await;
            res.expect("client read");
            assert_eq!(&reply, b"pong");
        });

        pre_client.await.expect("pre_client join");

        // Accept until we receive the real client's "ping" (the pre-accept client may fail
        // on read or be accepted with 0 bytes).
        loop {
            match listener.accept().await {
                Ok(mut conn) => {
                    let compio::BufResult(res, msg) = conn.read_exact(vec![0u8; 4]).await;
                    if res.is_ok() {
                        assert_eq!(&msg, b"ping");
                        let compio::BufResult(wres, _) = conn.write_all(b"pong").await;
                        wres.expect("server write");
                        break;
                    }
                }
                Err(_) => continue,
            }
        }

        real_client.await.expect("real_client join");

        // Also verify CompioPipeListener::bind_scoped and open_scoped directly.
        let scoped_instance = format!("corvid-test-scoped-{}-{}", std::process::id(), unique_id());
        let mut scoped_listener =
            CompioPipeListener::bind_scoped("corvid-test", &scoped_instance).expect("bind_scoped");
        let accept_fut = async move {
            let res = scoped_listener.accept().await;
            drop(scoped_listener);
            res
        };
        let connect_fut = corvid_protocol::windows::open_scoped("corvid-test", &scoped_instance);
        let (server_res, client_res) = futures_util_or_join(accept_fut, connect_fut).await;
        let _server = server_res.expect("scoped accept");
        let _client = client_res.expect("scoped connect");
    });
}

async fn futures_util_or_join<A: 'static, B>(
    a: impl std::future::Future<Output = A> + 'static,
    b: impl std::future::Future<Output = B>,
) -> (A, B) {
    let ta = compio::runtime::spawn(a);
    let out_b = b.await;
    let out_a = ta.await.expect("join task a");
    (out_a, out_b)
}

#[test]
fn rebinds_daemon_pipe_while_stale_client_handle_remains_open() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dir_path = dir.path().join("runtime");
    let state = StateDirectory::create_all(&dir_path).expect("create_all");

    let runtime = compio::runtime::Runtime::new().expect("compio runtime");
    runtime.block_on(async move {
        let mut first_listener = DaemonPipe::Control.bind_compio(&state).expect("first bind");
        let (server_res, client_res) = futures_util_or_join(
            async move {
                let conn = first_listener.accept().await;
                (conn, first_listener)
            },
            DaemonPipe::Control.connect_compio(&dir_path),
        )
        .await;
        let (first_server, first_listener) = server_res;
        let first_server = first_server.expect("first accept");
        let _stale_client = client_res.expect("first connect");

        // Drop the server side while keeping the stale client handle open;
        // rebinding must succeed with a fresh pipe generation.
        drop(first_server);
        drop(first_listener);

        let mut second_listener = DaemonPipe::Control
            .bind_compio(&state)
            .expect("second bind");
        let (server_res, client_res) = futures_util_or_join(
            async move {
                let mut conn = second_listener.accept().await.expect("second accept");
                let compio::BufResult(res, msg) = conn.read_exact(vec![0u8; 4]).await;
                res.expect("second server read");
                assert_eq!(&msg, b"ping");
                let compio::BufResult(wres, _) = conn.write_all(b"pong").await;
                wres.expect("second server write");
                (conn, second_listener)
            },
            async move {
                let mut client = DaemonPipe::Control
                    .connect_compio(&dir_path)
                    .await
                    .expect("second connect");
                let compio::BufResult(wres, _) = client.write_all(b"ping").await;
                wres.expect("second client write");
                let compio::BufResult(res, reply) = client.read_exact(vec![0u8; 4]).await;
                res.expect("second client read");
                assert_eq!(&reply, b"pong");
                client
            },
        )
        .await;
        drop(server_res);
        drop(client_res);
    });
}
