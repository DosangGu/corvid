use std::path::PathBuf;

use corvid_sandbox::{
    SandboxEnforceMode, SandboxFallback, SandboxPolicy, SandboxProfile, spawn_sandboxed,
};

const PROBE_ENV_KEY: &str = "CORVID_SANDBOX_PROBE_MODE";

fn run_child_probe_if_requested() -> bool {
    if std::env::var_os(PROBE_ENV_KEY).is_none() {
        return false;
    }

    let data_dir = PathBuf::from(std::env::var_os("CORVID_PLUGIN_DATA_DIR").expect("data dir"));
    let secret_file = PathBuf::from(std::env::var_os("CORVID_PROBE_SECRET_FILE").expect("secret"));
    let ro_file = PathBuf::from(std::env::var_os("CORVID_PROBE_RO_FILE").expect("ro file"));

    let mut report = Vec::new();

    // 1. Env scrubbing check.
    let leaked_github = std::env::var_os("GITHUB_TOKEN").is_some();
    let leaked_openai = std::env::var_os("OPENAI_API_KEY").is_some();
    let leaked_aws = std::env::var_os("AWS_SECRET_ACCESS_KEY").is_some();
    report.push(format!(
        "env_leaked={}",
        leaked_github || leaked_openai || leaked_aws
    ));

    // 2. Write in plugin_data_dir.
    let write_ok = std::fs::write(data_dir.join("child_wrote.txt"), b"ok").is_ok();
    report.push(format!("data_write_ok={write_ok}"));

    // 3. Read in extra_ro_dirs.
    let ro_ok = std::fs::read_to_string(&ro_file)
        .map(|s| s == "ro-ok")
        .unwrap_or(false);
    report.push(format!("ro_read_ok={ro_ok}"));

    // 4. Attempt to read secret file outside allowed dirs.
    let secret_read_ok = std::fs::read(&secret_file).is_ok();
    report.push(format!("secret_read_ok={secret_read_ok}"));

    // 5. Attempt to bind an AF_INET TCP socket.
    let tcp_bind_ok = std::net::TcpListener::bind("127.0.0.1:0").is_ok();
    report.push(format!("tcp_bind_ok={tcp_bind_ok}"));

    // 6. Attempt to connect to Unix domain socket in runtime_dir, unlink it, or bind a new socket (Unix only).
    #[cfg(unix)]
    {
        let sock_path = PathBuf::from(std::env::var_os("CORVID_PROBE_UNIX_SOCK").expect("sock"));
        let unix_ok = std::os::unix::net::UnixStream::connect(&sock_path).is_ok();
        report.push(format!("unix_connect_ok={unix_ok}"));

        let unix_unlink_ok = std::fs::remove_file(&sock_path).is_ok();
        report.push(format!("unix_unlink_ok={unix_unlink_ok}"));

        if let Some(parent) = sock_path.parent() {
            let unix_bind_ok =
                std::os::unix::net::UnixListener::bind(parent.join("evil.sock")).is_ok();
            report.push(format!("unix_bind_ok={unix_bind_ok}"));
        }
    }

    // 7. Verify XDG_CONFIG_HOME is preserved and io_uring_setup is blocked on Linux.
    let xdg_preserved = std::env::var_os("XDG_CONFIG_HOME").is_some();
    report.push(format!("xdg_config_preserved={xdg_preserved}"));

    #[cfg(target_os = "linux")]
    {
        let rc = unsafe {
            libc::syscall(
                425, /* SYS_io_uring_setup */
                1u32,
                std::ptr::null_mut::<u8>(),
            )
        };
        let err = std::io::Error::last_os_error().raw_os_error();
        report.push(format!(
            "io_uring_blocked={}",
            rc < 0 && err == Some(libc::EPERM)
        ));
    }

    std::fs::write(data_dir.join("report.txt"), report.join("\n"))
        .expect("write probe report in data_dir");
    true
}

#[test]
fn sandbox_enforces_env_scrub_and_confinement() {
    if run_child_probe_if_requested() {
        return;
    }

    let root = tempfile::tempdir().unwrap();
    let install_dir = root.path().join("install");
    let runtime_dir = root.path().join("runtime");
    let data_dir = root.path().join("data");
    let ro_dir = root.path().join("extra_ro");
    let secret_dir = root.path().join("secret");
    for d in [&install_dir, &runtime_dir, &data_dir, &ro_dir, &secret_dir] {
        std::fs::create_dir_all(d).unwrap();
    }

    let ro_file = ro_dir.join("allowed.txt");
    std::fs::write(&ro_file, "ro-ok").unwrap();
    let secret_file = secret_dir.join("top_secret.txt");
    std::fs::write(&secret_file, "should-not-read").unwrap();

    #[cfg(unix)]
    let _unix_listener = {
        let sock_path = runtime_dir.join("host.sock");
        std::os::unix::net::UnixListener::bind(&sock_path).unwrap()
    };

    // Set sensitive env vars in parent process to confirm scrubbing, and XDG_CONFIG_HOME to confirm preservation.
    unsafe {
        std::env::set_var("GITHUB_TOKEN", "ghp_secret_test");
        std::env::set_var("OPENAI_API_KEY", "sk-secret-test");
        std::env::set_var("AWS_SECRET_ACCESS_KEY", "aws-secret-test");
        std::env::set_var("XDG_CONFIG_HOME", "/tmp/corvid-xdg-test");
    }

    let exe = std::env::current_exe().unwrap();
    let env = {
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut env = vec![
            (PROBE_ENV_KEY.to_owned(), "1".to_owned()),
            (
                "CORVID_PLUGIN_DATA_DIR".to_owned(),
                data_dir.to_string_lossy().into_owned(),
            ),
            (
                "CORVID_PROBE_SECRET_FILE".to_owned(),
                secret_file.to_string_lossy().into_owned(),
            ),
            (
                "CORVID_PROBE_RO_FILE".to_owned(),
                ro_file.to_string_lossy().into_owned(),
            ),
        ];
        #[cfg(unix)]
        env.push((
            "CORVID_PROBE_UNIX_SOCK".to_owned(),
            runtime_dir.join("host.sock").to_string_lossy().into_owned(),
        ));
        env
    };

    let policy = SandboxPolicy {
        plugin_id: "corvid.sandbox-test".to_owned(),
        profile: SandboxProfile::Strict,
        fallback: SandboxFallback::EnforceOrDegrade,
        executable_path: exe.clone(),
        args: vec![
            "--exact".to_owned(),
            "sandbox_enforces_env_scrub_and_confinement".to_owned(),
            "--nocapture".to_owned(),
        ],
        current_dir: Some(install_dir.clone()),
        install_dir: exe.parent().unwrap_or(&install_dir).to_path_buf(),
        runtime_dir,
        plugin_data_dir: data_dir.clone(),
        extra_ro_dirs: vec![ro_dir],
        extra_rw_dirs: Vec::new(),
        env,
    };

    let mut child = spawn_sandboxed(&policy).expect("spawn sandboxed probe");
    let status = child.status().clone();
    let exit = child.wait().expect("wait probe");
    assert!(
        exit.success(),
        "probe child failed: {exit:?}, status={status:?}"
    );

    let report = std::fs::read_to_string(data_dir.join("report.txt")).unwrap();
    assert!(
        report.contains("env_leaked=false"),
        "env leaked in child:\n{report}"
    );
    assert!(
        report.contains("data_write_ok=true"),
        "child could not write to plugin_data_dir:\n{report}"
    );
    assert!(
        report.contains("ro_read_ok=true"),
        "child could not read extra_ro_dirs:\n{report}"
    );

    assert!(
        report.contains("xdg_config_preserved=true"),
        "XDG_CONFIG_HOME was scrubbed:\n{report}"
    );

    #[cfg(target_os = "linux")]
    if status.mode == SandboxEnforceMode::Enforced {
        assert!(
            report.contains("secret_read_ok=false"),
            "Landlock failed to block secret read:\n{report}"
        );
        assert!(
            report.contains("tcp_bind_ok=false"),
            "seccomp failed to block AF_INET:\n{report}"
        );
        assert!(
            report.contains("unix_connect_ok=true"),
            "sandbox blocked AF_UNIX in runtime_dir:\n{report}"
        );
        assert!(
            report.contains("unix_unlink_ok=false"),
            "Landlock allowed unlinking socket in runtime_dir:\n{report}"
        );
        assert!(
            report.contains("unix_bind_ok=false"),
            "Landlock allowed binding new socket in runtime_dir:\n{report}"
        );
        assert!(
            report.contains("io_uring_blocked=true"),
            "seccomp failed to block io_uring_setup:\n{report}"
        );
    }

    #[cfg(target_os = "macos")]
    if status.mode == SandboxEnforceMode::Enforced {
        assert!(
            report.contains("secret_read_ok=false"),
            "Seatbelt failed to block secret read:\n{report}"
        );
        assert!(
            report.contains("tcp_bind_ok=false"),
            "Seatbelt failed to block AF_INET:\n{report}"
        );
        assert!(
            report.contains("unix_connect_ok=true"),
            "Seatbelt blocked AF_UNIX in runtime_dir:\n{report}"
        );
        assert!(
            report.contains("unix_unlink_ok=false"),
            "Seatbelt allowed unlinking socket in runtime_dir:\n{report}"
        );
        assert!(
            report.contains("unix_bind_ok=false"),
            "Seatbelt allowed binding new socket in runtime_dir:\n{report}"
        );
    }

    #[cfg(windows)]
    assert_ne!(
        status.mode,
        SandboxEnforceMode::Unsupported,
        "expected Windows Job or RestrictedToken sandbox, got {status:?}"
    );
}
