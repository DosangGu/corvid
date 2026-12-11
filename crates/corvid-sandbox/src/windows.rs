use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitStatus};
use std::ptr;

use anyhow::{Context, Result, bail};
use windows_sys::Win32::Foundation::{
    CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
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
    GetCurrentProcess, GetExitCodeProcess, INFINITE, OpenProcessToken, PROCESS_INFORMATION,
    ResumeThread, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};

use crate::{
    SandboxEnforceMode, SandboxFallback, SandboxPolicy, SandboxStatus, SandboxedChild,
    build_scrubbed_env, configure_base_command,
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

fn build_win_env_block(policy: &SandboxPolicy) -> Vec<u16> {
    let mut deduped: std::collections::BTreeMap<String, (std::ffi::OsString, std::ffi::OsString)> =
        std::collections::BTreeMap::new();
    for (k, v) in build_scrubbed_env(policy) {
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

    let app_w = to_wide_null(policy.executable_path.as_os_str());
    let mut cmdline_w = build_win_command_line(policy);
    let env_block = build_win_env_block(policy);
    let cwd_w = policy
        .current_dir
        .as_ref()
        .filter(|d| !d.as_os_str().is_empty())
        .map(|d| to_wide_null(d.as_os_str()));

    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    let ok = unsafe {
        CreateProcessAsUserW(
            restricted_token,
            app_w.as_ptr(),
            cmdline_w.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            CREATE_NO_WINDOW | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT,
            env_block.as_ptr() as *const _,
            cwd_w.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
            &si,
            &mut pi,
        )
    };
    unsafe { CloseHandle(restricted_token) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error()).context("CreateProcessAsUserW failed");
    }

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
            let mut cmd = Command::new(&policy.executable_path);
            cmd.args(&policy.args);
            cmd.creation_flags(CREATE_NO_WINDOW);
            configure_base_command(&mut cmd, policy);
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
            extra_rw_dirs: Vec::new(),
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
    }
}
