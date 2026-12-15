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

#[cfg(windows)]
mod windows_confinement_tests {
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use corvid_sandbox::{
        SandboxEnforceMode, SandboxFallback, SandboxPolicy, SandboxProfile, spawn_sandboxed,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_INSUFFICIENT_BUFFER, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, LookupPrivilegeNameW, TOKEN_PRIVILEGES, TOKEN_QUERY, TokenPrivileges,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_SYNCHRONIZE,
        WaitForSingleObject,
    };

    const WIN_TOKEN_PROBE_ENV: &str = "CORVID_SANDBOX_WIN_TOKEN_PROBE";
    const WIN_GRANDCHILD_PROBE_ENV: &str = "CORVID_SANDBOX_WIN_GRANDCHILD_PROBE";

    fn base_policy(
        plugin_id: &str,
        fallback: SandboxFallback,
        executable_path: PathBuf,
        args: Vec<String>,
        data_dir: &Path,
        env: Vec<(String, String)>,
    ) -> SandboxPolicy {
        let install_dir = executable_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        SandboxPolicy {
            plugin_id: plugin_id.to_owned(),
            profile: SandboxProfile::Strict,
            fallback,
            executable_path,
            args,
            current_dir: Some(install_dir.clone()),
            install_dir,
            runtime_dir: data_dir.to_path_buf(),
            plugin_data_dir: data_dir.to_path_buf(),
            extra_ro_dirs: Vec::new(),
            env,
        }
    }

    fn run_win_token_probe_if_requested() -> bool {
        if std::env::var_os(WIN_TOKEN_PROBE_ENV).is_none() {
            return false;
        }
        let data_dir = PathBuf::from(std::env::var_os("CORVID_PLUGIN_DATA_DIR").expect("data dir"));
        let mut token: HANDLE = std::ptr::null_mut();
        let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        assert_ne!(ok, 0, "OpenProcessToken failed");

        let mut needed: u32 = 0;
        let ok = unsafe {
            GetTokenInformation(token, TokenPrivileges, std::ptr::null_mut(), 0, &mut needed)
        };
        assert_eq!(ok, 0);
        let err = std::io::Error::last_os_error().raw_os_error();
        assert_eq!(
            err,
            Some(ERROR_INSUFFICIENT_BUFFER as i32),
            "unexpected GetTokenInformation size error"
        );

        let mut buf = vec![0u8; needed as usize];
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenPrivileges,
                buf.as_mut_ptr() as *mut _,
                needed,
                &mut needed,
            )
        };
        assert_ne!(ok, 0, "GetTokenInformation(TokenPrivileges) failed");
        unsafe { CloseHandle(token) };

        let tp = unsafe { &*(buf.as_ptr() as *const TOKEN_PRIVILEGES) };
        let count = tp.PrivilegeCount as usize;
        let privs = unsafe { std::slice::from_raw_parts(tp.Privileges.as_ptr(), count) };
        let mut names = Vec::with_capacity(count);
        for entry in privs {
            let mut name_buf = [0u16; 256];
            let mut name_len = name_buf.len() as u32;
            let ok = unsafe {
                LookupPrivilegeNameW(
                    std::ptr::null(),
                    &entry.Luid,
                    name_buf.as_mut_ptr(),
                    &mut name_len,
                )
            };
            assert_ne!(ok, 0, "LookupPrivilegeNameW failed");
            names.push(String::from_utf16_lossy(&name_buf[..name_len as usize]));
        }

        let report = format!("privileges={}\n", names.join(","));
        std::fs::write(data_dir.join("token_report.txt"), report).expect("write token_report");
        true
    }

    fn run_win_grandchild_probe_if_requested() -> bool {
        if std::env::var_os(WIN_GRANDCHILD_PROBE_ENV).is_none() {
            return false;
        }
        let data_dir = PathBuf::from(std::env::var_os("CORVID_PLUGIN_DATA_DIR").expect("data dir"));
        let sys_root = std::env::var_os("SYSTEMROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let ping_exe = sys_root.join("System32").join("ping.exe");
        let mut grandchild = Command::new(ping_exe)
            .args(["-n", "60", "127.0.0.1"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn grandchild ping");
        std::fs::write(
            data_dir.join("grandchild_pid.txt"),
            grandchild.id().to_string(),
        )
        .expect("write grandchild_pid");
        std::thread::sleep(Duration::from_secs(60));
        let _ = grandchild.kill();
        let _ = grandchild.wait();
        true
    }

    fn open_process_sync(pid: u32) -> Option<HANDLE> {
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if handle.is_null() { None } else { Some(handle) }
    }

    fn is_pid_alive(pid: u32) -> bool {
        let Some(handle) = open_process_sync(pid) else {
            return false;
        };
        let res = unsafe { WaitForSingleObject(handle, 0) };
        unsafe { CloseHandle(handle) };
        res == WAIT_TIMEOUT
    }

    fn wait_pid_exit(pid: u32, timeout: Duration) -> bool {
        let Some(handle) = open_process_sync(pid) else {
            return true;
        };
        let res = unsafe { WaitForSingleObject(handle, timeout.as_millis() as u32) };
        unsafe { CloseHandle(handle) };
        res == WAIT_OBJECT_0
    }

    fn wait_for_pid_file(path: &Path, timeout: Duration) -> u32 {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(text) = std::fs::read_to_string(path)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                return pid;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for pid file {}",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn windows_fail_closed_refuses_spawn() {
        let dir = tempfile::tempdir().unwrap();
        let exe = std::env::current_exe().unwrap();
        let policy = base_policy(
            "corvid.win-fail-closed",
            SandboxFallback::FailClosed,
            exe,
            Vec::new(),
            dir.path(),
            Vec::new(),
        );
        let err = match spawn_sandboxed(&policy) {
            Ok(_) => panic!("FailClosed must refuse spawn on Windows"),
            Err(err) => err,
        };
        let msg = format!("{err:#}");
        assert!(
            msg.contains("AppContainer") || msg.contains("untrusted"),
            "unexpected FailClosed error: {msg}"
        );
    }

    #[test]
    fn windows_restricted_token_strips_privileges() {
        if run_win_token_probe_if_requested() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let exe = std::env::current_exe().unwrap();
        let policy = base_policy(
            "corvid.win-token-probe",
            SandboxFallback::EnforceOrDegrade,
            exe,
            vec![
                "--exact".to_owned(),
                "windows_confinement_tests::windows_restricted_token_strips_privileges".to_owned(),
                "--nocapture".to_owned(),
            ],
            dir.path(),
            vec![
                (WIN_TOKEN_PROBE_ENV.to_owned(), "1".to_owned()),
                (
                    "CORVID_PLUGIN_DATA_DIR".to_owned(),
                    dir.path().to_string_lossy().into_owned(),
                ),
            ],
        );
        let mut child = spawn_sandboxed(&policy).expect("spawn token probe");
        let status = child.status().clone();
        let exit = child.wait().expect("wait token probe");
        assert!(exit.success(), "token probe failed: {exit:?}, {status:?}");
        assert_eq!(status.backend, "restricted-token+job");
        assert_eq!(status.mode, SandboxEnforceMode::Degraded);

        let report = std::fs::read_to_string(dir.path().join("token_report.txt"))
            .expect("read token_report");
        let priv_line = report
            .lines()
            .find_map(|l| l.strip_prefix("privileges="))
            .expect("privileges line");
        let remaining: Vec<&str> = priv_line.split(',').filter(|s| !s.is_empty()).collect();
        assert!(
            remaining.len() <= 1,
            "expected at most SeChangeNotifyPrivilege in restricted token, got:\n{report}"
        );
        for priv_name in remaining {
            assert_eq!(
                priv_name, "SeChangeNotifyPrivilege",
                "unexpected remaining privilege in restricted token:\n{report}"
            );
        }
    }

    #[test]
    fn windows_job_object_terminates_grandchild_on_kill_and_drop() {
        if run_win_grandchild_probe_if_requested() {
            return;
        }
        let exe = std::env::current_exe().unwrap();
        let probe_args = vec![
            "--exact".to_owned(),
            "windows_confinement_tests::windows_job_object_terminates_grandchild_on_kill_and_drop"
                .to_owned(),
            "--nocapture".to_owned(),
        ];

        // Sub-case A: kill() terminates child and grandchild.
        let dir_kill = tempfile::tempdir().unwrap();
        let policy_kill = base_policy(
            "corvid.win-job-kill",
            SandboxFallback::EnforceOrDegrade,
            exe.clone(),
            probe_args.clone(),
            dir_kill.path(),
            vec![
                (WIN_GRANDCHILD_PROBE_ENV.to_owned(), "1".to_owned()),
                (
                    "CORVID_PLUGIN_DATA_DIR".to_owned(),
                    dir_kill.path().to_string_lossy().into_owned(),
                ),
            ],
        );
        let mut child_kill = spawn_sandboxed(&policy_kill).expect("spawn job kill probe");
        let grandchild_kill_pid = wait_for_pid_file(
            &dir_kill.path().join("grandchild_pid.txt"),
            Duration::from_secs(5),
        );
        assert!(
            is_pid_alive(grandchild_kill_pid),
            "grandchild pid {grandchild_kill_pid} should be alive before kill"
        );
        child_kill.kill().expect("kill sandboxed child");
        let _ = child_kill.wait();
        assert!(
            wait_pid_exit(grandchild_kill_pid, Duration::from_secs(3)),
            "grandchild pid {grandchild_kill_pid} survived kill()"
        );

        // Sub-case B: dropping SandboxedChild without kill() terminates child and grandchild
        // via JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.
        let dir_drop = tempfile::tempdir().unwrap();
        let policy_drop = base_policy(
            "corvid.win-job-drop",
            SandboxFallback::EnforceOrDegrade,
            exe,
            probe_args,
            dir_drop.path(),
            vec![
                (WIN_GRANDCHILD_PROBE_ENV.to_owned(), "1".to_owned()),
                (
                    "CORVID_PLUGIN_DATA_DIR".to_owned(),
                    dir_drop.path().to_string_lossy().into_owned(),
                ),
            ],
        );
        let child_drop = spawn_sandboxed(&policy_drop).expect("spawn job drop probe");
        let child_drop_pid = child_drop.id();
        let grandchild_drop_pid = wait_for_pid_file(
            &dir_drop.path().join("grandchild_pid.txt"),
            Duration::from_secs(5),
        );
        assert!(
            is_pid_alive(grandchild_drop_pid),
            "grandchild pid {grandchild_drop_pid} should be alive before drop"
        );
        drop(child_drop);
        assert!(
            wait_pid_exit(child_drop_pid, Duration::from_secs(3)),
            "child pid {child_drop_pid} survived SandboxedChild drop"
        );
        assert!(
            wait_pid_exit(grandchild_drop_pid, Duration::from_secs(3)),
            "grandchild pid {grandchild_drop_pid} survived SandboxedChild drop"
        );
    }
}
