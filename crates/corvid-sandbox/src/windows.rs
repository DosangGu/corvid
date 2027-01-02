//! Windows plugin sandbox backend binding spawned processes atomically to a
//! `KILL_ON_JOB_CLOSE` Job Object with an optional Restricted Token.

use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitStatus};
use std::ptr;

use anyhow::{Context, Result, bail};
use windows_sys::Win32::Foundation::{
    CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::{
    CreateRestrictedToken, DISABLE_MAX_PRIVILEGE, TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY,
    TOKEN_DUPLICATE, TOKEN_QUERY,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
    CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    GetExitCodeProcess, GetProcessTimes, INFINITE, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, OpenProcessToken, PROC_THREAD_ATTRIBUTE_JOB_LIST,
    PROCESS_INFORMATION, ResumeThread, STARTUPINFOEXW, STARTUPINFOW, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject,
};

use crate::{
    ENV_HOST_PID, ENV_HOST_START_TIME, SandboxEnforceMode, SandboxFallback, SandboxPolicy,
    SandboxStatus, SandboxedChild, build_scrubbed_env, configure_base_command,
};

pub(crate) struct RawProcessHandle {
    handle: HANDLE,
    pid: u32,
}

unsafe impl Send for RawProcessHandle {}
unsafe impl Sync for RawProcessHandle {}

impl Drop for RawProcessHandle {
    fn drop(&mut self) {
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

pub(crate) enum WinChild {
    Std(Child),
    Raw(RawProcessHandle),
}

impl WinChild {
    pub fn id(&self) -> u32 {
        match self {
            Self::Std(c) => c.id(),
            Self::Raw(r) => r.pid,
        }
    }

    pub fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        match self {
            Self::Std(c) => c.try_wait(),
            Self::Raw(r) => {
                let wait_res = unsafe { WaitForSingleObject(r.handle, 0) };
                if wait_res == WAIT_TIMEOUT {
                    return Ok(None);
                }
                if wait_res != WAIT_OBJECT_0 {
                    return Err(std::io::Error::last_os_error());
                }
                let mut code: u32 = 0;
                if unsafe { GetExitCodeProcess(r.handle, &mut code) } == 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(Some(ExitStatus::from_raw(code)))
            }
        }
    }

    pub fn kill(&mut self) -> std::io::Result<()> {
        match self {
            Self::Std(c) => c.kill(),
            Self::Raw(r) => {
                if unsafe { TerminateProcess(r.handle, 1) } == 0 {
                    let err = std::io::Error::last_os_error();
                    if matches!(self.try_wait(), Ok(Some(_))) {
                        return Ok(());
                    }
                    return Err(err);
                }
                Ok(())
            }
        }
    }

    pub fn wait(&mut self) -> std::io::Result<ExitStatus> {
        match self {
            Self::Std(c) => c.wait(),
            Self::Raw(r) => {
                let wait_res = unsafe { WaitForSingleObject(r.handle, INFINITE) };
                if wait_res != WAIT_OBJECT_0 {
                    return Err(std::io::Error::last_os_error());
                }
                let mut code: u32 = 0;
                if unsafe { GetExitCodeProcess(r.handle, &mut code) } == 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(ExitStatus::from_raw(code))
            }
        }
    }
}

pub(crate) struct JobHandle(HANDLE);

unsafe impl Send for JobHandle {}
unsafe impl Sync for JobHandle {}

impl JobHandle {
    pub(crate) fn terminate(&self) -> std::io::Result<()> {
        let ok = unsafe { TerminateJobObject(self.0, 1) };
        if ok == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

impl Drop for JobHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

fn create_kill_on_close_job() -> Result<JobHandle> {
    let job = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
    if job.is_null() {
        return Err(std::io::Error::last_os_error()).context("CreateJobObjectW failed");
    }
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let ok = unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        let err = std::io::Error::last_os_error();
        unsafe { CloseHandle(job) };
        return Err(err).context("SetInformationJobObject failed");
    }
    Ok(JobHandle(job))
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn quote_win_arg(arg: &OsStr) -> String {
    let s = arg.to_string_lossy();
    if !s.is_empty() && !s.contains([' ', '\t', '"']) {
        return s.into_owned();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for ch in s.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.push_str(&"\\".repeat(backslashes));
                out.push(ch);
                backslashes = 0;
            }
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

fn build_win_command_line(policy: &SandboxPolicy) -> Vec<u16> {
    let mut parts = vec![quote_win_arg(policy.executable_path.as_os_str())];
    for arg in &policy.args {
        parts.push(quote_win_arg(OsStr::new(arg)));
    }
    to_wide_null(OsStr::new(&parts.join(" ")))
}

fn current_process_start_time() -> Option<u64> {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let ok = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    };
    if ok == 0 {
        return None;
    }
    Some((u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime))
}

fn host_liveness_env() -> Vec<(OsString, OsString)> {
    let mut entries = vec![(
        OsString::from(ENV_HOST_PID),
        OsString::from(std::process::id().to_string()),
    )];
    if let Some(start_time) = current_process_start_time() {
        entries.push((
            OsString::from(ENV_HOST_START_TIME),
            OsString::from(start_time.to_string()),
        ));
    }
    entries
}

fn build_win_env_block(policy: &SandboxPolicy) -> Vec<u16> {
    let mut deduped: std::collections::BTreeMap<String, (OsString, OsString)> =
        std::collections::BTreeMap::new();
    for (k, v) in build_scrubbed_env(policy) {
        deduped.insert(k.to_string_lossy().to_uppercase(), (k, v));
    }
    for (k, v) in host_liveness_env() {
        deduped.insert(k.to_string_lossy().to_uppercase(), (k, v));
    }
    let mut block = Vec::new();
    for (k, v) in deduped.into_values() {
        block.extend(k.encode_wide());
        block.push('=' as u16);
        block.extend(v.encode_wide());
        block.push(0);
    }
    block.push(0);
    block
}

struct JobAttributeList {
    ptr: LPPROC_THREAD_ATTRIBUTE_LIST,
    _buf: Vec<usize>,
    _jobs: Box<[HANDLE; 1]>,
}

impl JobAttributeList {
    fn new(job: HANDLE) -> Result<Self> {
        let mut size: usize = 0;
        unsafe {
            InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut size);
        }
        if size == 0 {
            return Err(std::io::Error::last_os_error())
                .context("sizing proc thread attribute list");
        }

        let buf_len = size.div_ceil(std::mem::size_of::<usize>());
        let mut buf = vec![0usize; buf_len];
        let ptr = buf.as_mut_ptr().cast::<core::ffi::c_void>();
        let init_ok = unsafe { InitializeProcThreadAttributeList(ptr, 1, 0, &mut size) };
        if init_ok == 0 {
            return Err(std::io::Error::last_os_error())
                .context("InitializeProcThreadAttributeList failed");
        }

        let list = Self {
            ptr,
            _buf: buf,
            _jobs: Box::new([job]),
        };
        let update_ok = unsafe {
            UpdateProcThreadAttribute(
                list.ptr,
                0,
                PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
                list._jobs.as_ptr().cast(),
                std::mem::size_of::<[HANDLE; 1]>(),
                ptr::null_mut(),
                ptr::null(),
            )
        };
        if update_ok == 0 {
            return Err(std::io::Error::last_os_error())
                .context("UpdateProcThreadAttribute(PROC_THREAD_ATTRIBUTE_JOB_LIST) failed");
        }
        Ok(list)
    }

    fn as_ptr(&self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.ptr
    }
}

impl Drop for JobAttributeList {
    fn drop(&mut self) {
        unsafe {
            DeleteProcThreadAttributeList(self.ptr);
        }
    }
}

struct WinSpawnArgs<'a> {
    token: Option<HANDLE>,
    app_w: &'a [u16],
    cmdline_w: &'a mut [u16],
    env_block: &'a [u16],
    cwd_ptr: *const u16,
}

unsafe fn create_win_process(
    args: &mut WinSpawnArgs<'_>,
    flags: u32,
    startup_info: *const STARTUPINFOW,
    pi: &mut PROCESS_INFORMATION,
) -> std::io::Result<()> {
    let ok = match args.token {
        Some(tok) => unsafe {
            CreateProcessAsUserW(
                tok,
                args.app_w.as_ptr(),
                args.cmdline_w.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                flags,
                args.env_block.as_ptr().cast(),
                args.cwd_ptr,
                startup_info,
                pi,
            )
        },
        None => unsafe {
            CreateProcessW(
                args.app_w.as_ptr(),
                args.cmdline_w.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                flags,
                args.env_block.as_ptr().cast(),
                args.cwd_ptr,
                startup_info,
                pi,
            )
        },
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn spawn_win_process(
    token: Option<HANDLE>,
    policy: &SandboxPolicy,
    job: &JobHandle,
) -> Result<WinChild> {
    let app_w = to_wide_null(policy.executable_path.as_os_str());
    let mut cmdline_w = build_win_command_line(policy);
    let env_block = build_win_env_block(policy);
    let cwd_w = policy
        .current_dir
        .as_ref()
        .filter(|d| !d.as_os_str().is_empty())
        .map(|d| to_wide_null(d.as_os_str()));
    let cwd_ptr = cwd_w.as_ref().map_or(ptr::null(), |v| v.as_ptr());
    let mut args = WinSpawnArgs {
        token,
        app_w: &app_w,
        cmdline_w: &mut cmdline_w,
        env_block: &env_block,
        cwd_ptr,
    };

    // Bind the child to the Job Object atomically at creation time so a sudden host exit
    // cannot orphan a suspended or unassigned plugin holding executable image locks.
    let api_name = if token.is_some() {
        "CreateProcessAsUserW"
    } else {
        "CreateProcessW"
    };
    if let Ok(attr_list) = JobAttributeList::new(job.0) {
        let mut si = STARTUPINFOEXW::default();
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        si.lpAttributeList = attr_list.as_ptr();
        let mut pi = PROCESS_INFORMATION::default();
        let flags = CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT;
        let created =
            unsafe { create_win_process(&mut args, flags, &raw const si.StartupInfo, &mut pi) };
        if created.is_ok() {
            unsafe {
                CloseHandle(pi.hThread);
            }
            return Ok(WinChild::Raw(RawProcessHandle {
                handle: pi.hProcess,
                pid: pi.dwProcessId,
            }));
        }
    }

    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let flags = CREATE_NO_WINDOW | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT;
    unsafe { create_win_process(&mut args, flags, &si, &mut pi) }
        .with_context(|| format!("{api_name} failed"))?;

    let assigned = unsafe { AssignProcessToJobObject(job.0, pi.hProcess) };
    if assigned == 0 {
        let err = std::io::Error::last_os_error();
        unsafe {
            TerminateProcess(pi.hProcess, 1);
            CloseHandle(pi.hThread);
            CloseHandle(pi.hProcess);
        }
        return Err(err).context("AssignProcessToJobObject failed");
    }

    unsafe {
        ResumeThread(pi.hThread);
        CloseHandle(pi.hThread);
    }

    Ok(WinChild::Raw(RawProcessHandle {
        handle: pi.hProcess,
        pid: pi.dwProcessId,
    }))
}

fn try_spawn_restricted(policy: &SandboxPolicy, job: &JobHandle) -> Result<WinChild> {
    let mut cur_token: HANDLE = ptr::null_mut();
    let ok = unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_QUERY | TOKEN_ADJUST_DEFAULT,
            &mut cur_token,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error()).context("OpenProcessToken failed");
    }

    let mut restricted_token: HANDLE = ptr::null_mut();
    let ok = unsafe {
        CreateRestrictedToken(
            cur_token,
            DISABLE_MAX_PRIVILEGE,
            0,
            ptr::null(),
            0,
            ptr::null(),
            0,
            ptr::null(),
            &mut restricted_token,
        )
    };
    unsafe { CloseHandle(cur_token) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error()).context("CreateRestrictedToken failed");
    }

    let result = spawn_win_process(Some(restricted_token), policy, job);
    unsafe { CloseHandle(restricted_token) };
    result
}

pub fn spawn(policy: &SandboxPolicy) -> Result<SandboxedChild> {
    if policy.fallback == SandboxFallback::FailClosed {
        bail!(
            "Windows AppContainer/Low-Integrity sandbox is not yet available for untrusted plugin '{}'",
            policy.plugin_id
        );
    }
    let job = create_kill_on_close_job()?;

    match try_spawn_restricted(policy, &job) {
        Ok(child) => Ok(SandboxedChild {
            child,
            status: SandboxStatus {
                mode: SandboxEnforceMode::Degraded,
                backend: "restricted-token+job".to_owned(),
                detail: Some("Windows RestrictedToken (DISABLE_MAX_PRIVILEGE) + Job".to_owned()),
            },
            _job_handle: Some(job),
        }),
        Err(err) => {
            if let Ok(child) = spawn_win_process(None, policy, &job) {
                return Ok(SandboxedChild {
                    child,
                    status: SandboxStatus {
                        mode: SandboxEnforceMode::Degraded,
                        backend: "windows-job-only".to_owned(),
                        detail: Some(format!(
                            "Job object active; restricted token unavailable ({err})"
                        )),
                    },
                    _job_handle: Some(job),
                });
            }
            let mut cmd = Command::new(&policy.executable_path);
            cmd.args(&policy.args);
            cmd.creation_flags(CREATE_NO_WINDOW);
            configure_base_command(&mut cmd, policy);
            for (k, v) in host_liveness_env() {
                cmd.env(k, v);
            }
            let child = cmd
                .spawn()
                .with_context(|| format!("spawning plugin '{}'", policy.plugin_id))?;
            let assigned = unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle() as _) };
            let (mode, backend, detail) = if assigned != 0 {
                (
                    SandboxEnforceMode::Degraded,
                    "windows-job-only".to_owned(),
                    format!("Job object active; restricted token unavailable ({err})"),
                )
            } else {
                (
                    SandboxEnforceMode::Unsupported,
                    "env-scrub-only".to_owned(),
                    format!("Env scrub active; restricted token and job unavailable ({err})"),
                )
            };
            Ok(SandboxedChild {
                child: WinChild::Std(child),
                status: SandboxStatus {
                    mode,
                    backend,
                    detail: Some(detail),
                },
                _job_handle: (assigned != 0).then_some(job),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::SandboxProfile;

    #[test]
    fn win_env_block_is_sorted_case_insensitively_and_double_null_terminated() {
        let policy = SandboxPolicy {
            plugin_id: "corvid.win-test".into(),
            profile: SandboxProfile::Strict,
            fallback: SandboxFallback::EnforceOrDegrade,
            executable_path: PathBuf::from("plugin.exe"),
            args: Vec::new(),
            current_dir: None,
            install_dir: PathBuf::from("."),
            runtime_dir: PathBuf::from("."),
            plugin_data_dir: PathBuf::from("."),
            extra_ro_dirs: Vec::new(),
            env: vec![
                ("CORVID_Z".into(), "1".into()),
                ("corvid_a".into(), "2".into()),
            ],
        };
        let block = build_win_env_block(&policy);
        assert!(block.ends_with(&[0, 0]));
        let decoded = String::from_utf16_lossy(&block);
        let a_pos = decoded.find("corvid_a=2").unwrap();
        let z_pos = decoded.find("CORVID_Z=1").unwrap();
        assert!(a_pos < z_pos);
        let expected_pid = format!("{ENV_HOST_PID}={}", std::process::id());
        assert!(
            decoded.contains(&expected_pid),
            "missing {expected_pid} in Windows env block"
        );
        let start_prefix = format!("{ENV_HOST_START_TIME}=");
        let start_value = decoded
            .split('\0')
            .find_map(|entry| entry.strip_prefix(&start_prefix))
            .expect("missing CORVID_HOST_START_TIME in Windows env block");
        assert!(
            start_value.parse::<u64>().is_ok_and(|ts| ts > 0),
            "invalid CORVID_HOST_START_TIME value: {start_value:?}"
        );

        let offscreen_policy = SandboxPolicy {
            profile: SandboxProfile::OffscreenPane,
            ..policy
        };
        let offscreen_env = crate::build_scrubbed_env(&offscreen_policy);
        assert!(offscreen_env.iter().any(|(k, _)| k == "CORVID_Z"));
    }

    #[test]
    fn quote_win_arg_and_build_win_command_line_handle_spaces_quotes_and_backslashes() {
        assert_eq!(quote_win_arg(OsStr::new("plain")), "plain");
        assert_eq!(quote_win_arg(OsStr::new("")), "\"\"");
        assert_eq!(quote_win_arg(OsStr::new("two words")), "\"two words\"");
        assert_eq!(quote_win_arg(OsStr::new("tab\there")), "\"tab\there\"");
        assert_eq!(quote_win_arg(OsStr::new(r#"a"b"#)), r#""a\"b""#);
        assert_eq!(quote_win_arg(OsStr::new(r#"a\"b"#)), r#""a\\\"b""#);
        assert_eq!(
            quote_win_arg(OsStr::new(r"C:\trailing dir\")),
            r#""C:\trailing dir\\""#
        );
        assert_eq!(
            quote_win_arg(OsStr::new(r"C:\no-spaces\")),
            r"C:\no-spaces\"
        );

        let policy = SandboxPolicy {
            plugin_id: "corvid.win-quote".into(),
            profile: SandboxProfile::Strict,
            fallback: SandboxFallback::EnforceOrDegrade,
            executable_path: PathBuf::from(r"C:\Program Files\Corvid\plugin.exe"),
            args: vec![
                "plain".into(),
                "two words".into(),
                r#"a"b"#.into(),
                r"C:\trailing dir\".into(),
            ],
            current_dir: None,
            install_dir: PathBuf::from("."),
            runtime_dir: PathBuf::from("."),
            plugin_data_dir: PathBuf::from("."),
            extra_ro_dirs: Vec::new(),
            env: Vec::new(),
        };
        let cmdline = build_win_command_line(&policy);
        assert_eq!(cmdline.last().copied(), Some(0));
        let decoded = String::from_utf16_lossy(&cmdline[..cmdline.len() - 1]);
        assert_eq!(
            decoded,
            r#""C:\Program Files\Corvid\plugin.exe" plain "two words" "a\"b" "C:\trailing dir\\""#
        );
    }

    #[test]
    fn win_child_raw_tracks_try_wait_exit_code_and_kill() {
        let comspec = std::env::var_os("COMSPEC")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\cmd.exe"));
        let exit_policy = SandboxPolicy {
            plugin_id: "corvid.win-raw-exit".into(),
            profile: SandboxProfile::Strict,
            fallback: SandboxFallback::EnforceOrDegrade,
            executable_path: comspec,
            args: vec!["/C".into(), "exit".into(), "42".into()],
            current_dir: None,
            install_dir: PathBuf::from("."),
            runtime_dir: PathBuf::from("."),
            plugin_data_dir: PathBuf::from("."),
            extra_ro_dirs: Vec::new(),
            env: Vec::new(),
        };
        let job_exit = create_kill_on_close_job().expect("job for exit test");
        let mut child = try_spawn_restricted(&exit_policy, &job_exit)
            .expect("try_spawn_restricted cmd /C exit 42");
        assert!(matches!(child, WinChild::Raw(_)));
        assert_ne!(child.id(), 0);
        let status = child.wait().expect("wait exit 42");
        assert_eq!(status.code(), Some(42));
        assert_eq!(
            child
                .try_wait()
                .expect("try_wait after exit")
                .map(|s| s.code()),
            Some(Some(42))
        );
        child.kill().expect("kill on already-exited WinChild::Raw");

        let sys_root = std::env::var_os("SYSTEMROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let ping_exe = sys_root.join("System32").join("ping.exe");
        let sleep_policy = SandboxPolicy {
            plugin_id: "corvid.win-raw-kill".into(),
            profile: SandboxProfile::Strict,
            fallback: SandboxFallback::EnforceOrDegrade,
            executable_path: ping_exe,
            args: vec!["-n".into(), "30".into(), "127.0.0.1".into()],
            current_dir: None,
            install_dir: PathBuf::from("."),
            runtime_dir: PathBuf::from("."),
            plugin_data_dir: PathBuf::from("."),
            extra_ro_dirs: Vec::new(),
            env: Vec::new(),
        };
        let job_kill = create_kill_on_close_job().expect("job for kill test");
        let mut running =
            try_spawn_restricted(&sleep_policy, &job_kill).expect("try_spawn_restricted ping");
        assert!(matches!(running, WinChild::Raw(_)));
        assert!(
            running
                .try_wait()
                .expect("try_wait while running")
                .is_none()
        );
        running.kill().expect("kill running WinChild::Raw");
        let killed_status = running.wait().expect("wait after kill");
        assert!(!killed_status.success());
        assert_eq!(killed_status.code(), Some(1));
    }

    #[test]
    fn spawn_win_process_binds_job_atomically_and_terminates_on_job_drop() {
        let sys_root = std::env::var_os("SYSTEMROOT")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let ping_exe = sys_root.join("System32").join("ping.exe");
        let policy = SandboxPolicy {
            plugin_id: "corvid.win-atomic-job".into(),
            profile: SandboxProfile::Strict,
            fallback: SandboxFallback::EnforceOrDegrade,
            executable_path: ping_exe,
            args: vec!["-n".into(), "30".into(), "127.0.0.1".into()],
            current_dir: None,
            install_dir: PathBuf::from("."),
            runtime_dir: PathBuf::from("."),
            plugin_data_dir: PathBuf::from("."),
            extra_ro_dirs: Vec::new(),
            env: Vec::new(),
        };
        let job = create_kill_on_close_job().expect("job for atomic spawn test");
        let mut child = spawn_win_process(None, &policy, &job).expect("spawn_win_process(None)");
        assert!(matches!(child, WinChild::Raw(_)));
        assert!(child.try_wait().expect("try_wait while running").is_none());
        let dropped_at = std::time::Instant::now();
        drop(job);
        let _status = child.wait().expect("wait after job drop");
        // Windows terminates processes via JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE with exit code 0,
        // so verify prompt termination instead of relying on a non-zero exit code.
        let elapsed = dropped_at.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "child was not terminated promptly on job drop (elapsed={elapsed:?})"
        );
    }
}
