use std::collections::BTreeMap;
use std::ffi::{OsString, c_void};
use std::mem::size_of;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::path::PathBuf;
use std::ptr;

use serde::{Deserialize, Serialize};
#[cfg(target_pointer_width = "64")]
use windows_sys::Wdk::System::Threading::ProcessWow64Information;
use windows_sys::Wdk::System::Threading::{
    NtQueryInformationProcess, ProcessBasicInformation, ProcessCommandLineInformation,
};
use windows_sys::Win32::Foundation::{
    ERROR_BAD_LENGTH, ERROR_INVALID_PARAMETER, FILETIME, GetLastError, HLOCAL,
    INVALID_HANDLE_VALUE, LocalFree, STATUS_BUFFER_OVERFLOW, STATUS_BUFFER_TOO_SMALL,
    STATUS_INFO_LENGTH_MISMATCH, STILL_ACTIVE, UNICODE_STRING,
};
use windows_sys::Win32::Security::{
    EqualSid, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
#[cfg(target_pointer_width = "64")]
use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, GetProcessTimes, OpenProcess, OpenProcessToken,
    PROCESS_BASIC_INFORMATION, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
#[cfg(target_pointer_width = "64")]
use windows_sys::Win32::System::Threading::{PEB, PROCESS_VM_READ};
use windows_sys::Win32::UI::Shell::CommandLineToArgvW;
use windows_sys::core::PWSTR;

use super::{BirthIdentity, OwnerLookupError, ProgramOwnerInfo, sanitize_bounded};

const MAX_PROCESSES: usize = 8192;
const MAX_ARGV_COUNT: usize = 16;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) struct ProcessKey {
    pub pid: u32,
    pub created: u64,
}

impl ProcessKey {
    pub fn read(pid: u32, handle: RawHandle) -> Option<Self> {
        let mut created = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        if unsafe { GetProcessTimes(handle, &mut created, &mut exit, &mut kernel, &mut user) } == 0
        {
            return None;
        }
        let created = u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime);
        (pid != 0 && created != 0).then_some(Self { pid, created })
    }
}

// ConPTY has no Unix foreground process group. For an unmarked shell, keep
// wheel input live while a child is present. Explicit history stays available.
pub(crate) fn shell_has_no_child(shell: ProcessKey) -> bool {
    let Some(entries) = snapshot() else {
        return false;
    };
    entries.contains_key(&shell.pid)
        && !entries.iter().any(|(&pid, &parent)| {
            parent == shell.pid && pid != shell.pid && is_live_child_process(pid, shell.created)
        })
}

fn is_live_child_of_shell(shell_created: u64, child_created: u64, child_exit: u64) -> bool {
    child_created != 0 && child_created >= shell_created && child_exit == 0
}

fn is_live_child_process(pid: u32, shell_created: u64) -> bool {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return false;
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut created = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    if unsafe {
        GetProcessTimes(
            handle.as_raw_handle(),
            &mut created,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    } == 0
    {
        return false;
    }
    let child_created = u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime);
    let child_exit = u64::from(exit.dwHighDateTime) << 32 | u64::from(exit.dwLowDateTime);
    is_live_child_of_shell(shell_created, child_created, child_exit)
}

fn snapshot() -> Option<BTreeMap<u32, u32>> {
    let mut raw = INVALID_HANDLE_VALUE;
    for _ in 0..3 {
        raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if raw != INVALID_HANDLE_VALUE || unsafe { GetLastError() } != ERROR_BAD_LENGTH {
            break;
        }
    }
    if raw == INVALID_HANDLE_VALUE {
        return None;
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut ok = unsafe { Process32FirstW(handle.as_raw_handle(), &mut entry) } != 0;
    let mut entries = BTreeMap::new();
    while ok && entries.len() < MAX_PROCESSES {
        entries.insert(entry.th32ProcessID, entry.th32ParentProcessID);
        ok = unsafe { Process32NextW(handle.as_raw_handle(), &mut entry) } != 0;
    }
    Some(entries)
}

fn open_live_process(pid: u32) -> Result<(OwnedHandle, u64), OwnerLookupError> {
    if pid == 0 {
        return Err(OwnerLookupError::Gone);
    }
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() {
        let err = unsafe { GetLastError() };
        return Err(if err == ERROR_INVALID_PARAMETER {
            OwnerLookupError::Gone
        } else {
            OwnerLookupError::Unavailable
        });
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    let mut exit_code = 0u32;
    if unsafe { GetExitCodeProcess(handle.as_raw_handle(), &mut exit_code) } == 0
        || exit_code != STILL_ACTIVE as u32
    {
        return Err(OwnerLookupError::Gone);
    }
    let mut created = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    if unsafe {
        GetProcessTimes(
            handle.as_raw_handle(),
            &mut created,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    } == 0
    {
        return Err(OwnerLookupError::Unavailable);
    }
    let created = u64::from(created.dwHighDateTime) << 32 | u64::from(created.dwLowDateTime);
    let exit_time = u64::from(exit.dwHighDateTime) << 32 | u64::from(exit.dwLowDateTime);
    if exit_time != 0 || created == 0 {
        return Err(OwnerLookupError::Gone);
    }
    Ok((handle, created))
}

fn read_token_user(handle: RawHandle) -> Option<Vec<usize>> {
    let mut raw_token = ptr::null_mut();
    if unsafe { OpenProcessToken(handle, TOKEN_QUERY, &mut raw_token) } == 0 || raw_token.is_null()
    {
        return None;
    }
    let token = unsafe { OwnedHandle::from_raw_handle(raw_token) };
    let mut needed = 0u32;
    unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            ptr::null_mut(),
            0,
            &mut needed,
        );
    }
    if needed == 0 || needed > 4096 {
        return None;
    }
    let mut buf = vec![0usize; (needed as usize).div_ceil(size_of::<usize>())];
    let byte_cap = (buf.len() * size_of::<usize>()) as u32;
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buf.as_mut_ptr().cast::<c_void>(),
            byte_cap,
            &mut needed,
        )
    } == 0
    {
        return None;
    }
    Some(buf)
}

fn same_user_as_current(handle: RawHandle) -> bool {
    let Some(target_buf) = read_token_user(handle) else {
        return false;
    };
    let Some(current_buf) = read_token_user(unsafe { GetCurrentProcess() }) else {
        return false;
    };
    let target_user = unsafe { &*target_buf.as_ptr().cast::<TOKEN_USER>() };
    let current_user = unsafe { &*current_buf.as_ptr().cast::<TOKEN_USER>() };
    !target_user.User.Sid.is_null()
        && !current_user.User.Sid.is_null()
        && unsafe { EqualSid(target_user.User.Sid, current_user.User.Sid) } != 0
}

fn query_basic_info(handle: RawHandle) -> Option<PROCESS_BASIC_INFORMATION> {
    let mut pbi = PROCESS_BASIC_INFORMATION::default();
    let status = unsafe {
        NtQueryInformationProcess(
            handle,
            ProcessBasicInformation,
            (&raw mut pbi).cast::<c_void>(),
            size_of::<PROCESS_BASIC_INFORMATION>() as u32,
            ptr::null_mut(),
        )
    };
    (status >= 0).then_some(pbi)
}

fn query_executable_path(handle: RawHandle) -> Option<PathBuf> {
    let mut buf = vec![0u16; 4096];
    let mut len = buf.len() as u32;
    if unsafe { QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) }
        == 0
        || len == 0
    {
        return None;
    }
    Some(PathBuf::from(OsString::from_wide(&buf[..len as usize])))
}

struct LocalAllocGuard(*mut PWSTR);

impl Drop for LocalAllocGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                LocalFree(self.0.cast::<c_void>() as HLOCAL);
            }
        }
    }
}

fn query_argv(handle: RawHandle) -> Vec<String> {
    let mut buf = vec![0usize; 4096 / size_of::<usize>()];
    let mut needed = 0u32;
    let mut status = unsafe {
        NtQueryInformationProcess(
            handle,
            ProcessCommandLineInformation,
            buf.as_mut_ptr().cast::<c_void>(),
            (buf.len() * size_of::<usize>()) as u32,
            &mut needed,
        )
    };
    if matches!(
        status,
        STATUS_INFO_LENGTH_MISMATCH | STATUS_BUFFER_TOO_SMALL | STATUS_BUFFER_OVERFLOW
    ) && needed > 0
        && needed <= 65_536
    {
        buf.resize((needed as usize).div_ceil(size_of::<usize>()), 0);
        status = unsafe {
            NtQueryInformationProcess(
                handle,
                ProcessCommandLineInformation,
                buf.as_mut_ptr().cast::<c_void>(),
                (buf.len() * size_of::<usize>()) as u32,
                &mut needed,
            )
        };
    }
    if status < 0 || buf.len() * size_of::<usize>() < size_of::<UNICODE_STRING>() {
        return Vec::new();
    }
    let us = unsafe { *buf.as_ptr().cast::<UNICODE_STRING>() };
    if us.Length == 0 || !us.Length.is_multiple_of(2) || us.Buffer.is_null() {
        return Vec::new();
    }
    let buf_start = buf.as_ptr() as usize;
    let buf_end = buf_start + buf.len() * size_of::<usize>();
    let str_start = us.Buffer as usize;
    let Some(str_end) = str_start.checked_add(us.Length as usize) else {
        return Vec::new();
    };
    if str_start < buf_start || str_end > buf_end {
        return Vec::new();
    }
    let raw_bytes =
        unsafe { std::slice::from_raw_parts(us.Buffer.cast::<u8>(), us.Length as usize) };
    let mut wide: Vec<u16> = raw_bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| u16::from_le_bytes(*chunk))
        .collect();
    wide.push(0);

    let mut argc = 0i32;
    let argv_ptr = LocalAllocGuard(unsafe { CommandLineToArgvW(wide.as_ptr(), &mut argc) });
    if argv_ptr.0.is_null() || argc <= 0 {
        return Vec::new();
    }
    let count = (argc as usize).min(MAX_ARGV_COUNT);
    let ptrs = unsafe { std::slice::from_raw_parts(argv_ptr.0, count) };
    let mut args = Vec::with_capacity(count);
    for &arg_ptr in ptrs {
        if arg_ptr.is_null() {
            continue;
        }
        let mut len = 0usize;
        while len < 4096 && unsafe { *arg_ptr.add(len) } != 0 {
            len += 1;
        }
        let slice = unsafe { std::slice::from_raw_parts(arg_ptr, len) };
        let decoded = sanitize_bounded(&String::from_utf16_lossy(slice), 256);
        if !decoded.is_empty() {
            args.push(decoded);
        }
    }
    args
}

#[cfg(target_pointer_width = "64")]
fn read_process_cwd(pid: u32, expected_created: u64) -> Option<PathBuf> {
    // Offset of `CurrentDirectory.DosPath` (`UNICODE_STRING`) in 64-bit `RTL_USER_PROCESS_PARAMETERS`.
    const CURDIR_DOS_PATH_OFFSET: usize = 0x38;

    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid) };
    if raw.is_null() {
        return None;
    }
    let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
    if ProcessKey::read(pid, handle.as_raw_handle())?.created != expected_created {
        return None;
    }
    let mut wow64_peb = 0usize;
    let wow_status = unsafe {
        NtQueryInformationProcess(
            handle.as_raw_handle(),
            ProcessWow64Information,
            (&raw mut wow64_peb).cast::<c_void>(),
            size_of::<usize>() as u32,
            ptr::null_mut(),
        )
    };
    if wow_status < 0 || wow64_peb != 0 {
        return None;
    }
    let pbi = query_basic_info(handle.as_raw_handle())?;
    if pbi.PebBaseAddress.is_null() {
        return None;
    }
    let mut peb = PEB::default();
    let mut read = 0usize;
    if unsafe {
        ReadProcessMemory(
            handle.as_raw_handle(),
            pbi.PebBaseAddress.cast::<c_void>(),
            (&raw mut peb).cast::<c_void>(),
            size_of::<PEB>(),
            &mut read,
        )
    } == 0
        || read != size_of::<PEB>()
        || peb.ProcessParameters.is_null()
    {
        return None;
    }
    let dos_path_addr = (peb.ProcessParameters as usize).checked_add(CURDIR_DOS_PATH_OFFSET)?;
    let mut dos_path = UNICODE_STRING::default();
    if unsafe {
        ReadProcessMemory(
            handle.as_raw_handle(),
            dos_path_addr as *const c_void,
            (&raw mut dos_path).cast::<c_void>(),
            size_of::<UNICODE_STRING>(),
            &mut read,
        )
    } == 0
        || read != size_of::<UNICODE_STRING>()
    {
        return None;
    }
    if dos_path.Length == 0
        || !dos_path.Length.is_multiple_of(2)
        || (dos_path.Length as usize) > 4096
        || dos_path.Buffer.is_null()
    {
        return None;
    }
    let mut raw_bytes = vec![0u8; dos_path.Length as usize];
    if unsafe {
        ReadProcessMemory(
            handle.as_raw_handle(),
            dos_path.Buffer.cast::<c_void>(),
            raw_bytes.as_mut_ptr().cast::<c_void>(),
            raw_bytes.len(),
            &mut read,
        )
    } == 0
        || read != raw_bytes.len()
    {
        return None;
    }
    let wide: Vec<u16> = raw_bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| u16::from_le_bytes(*chunk))
        .collect();
    let mut dir_str = OsString::from_wide(&wide).to_string_lossy().into_owned();
    if dir_str.len() > 3 && dir_str.ends_with('\\') {
        dir_str.pop();
    }
    let path = PathBuf::from(dir_str);
    (path.is_absolute() && path.is_dir()).then_some(path)
}

#[cfg(not(target_pointer_width = "64"))]
fn read_process_cwd(_pid: u32, _expected_created: u64) -> Option<PathBuf> {
    None
}

fn executable_name(handle: RawHandle) -> Option<String> {
    let path = query_executable_path(handle)?;
    let base = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let executable = sanitize_bounded(base, 128);
    (!executable.is_empty()).then_some(executable)
}

fn extract_process_info(
    pid: u32,
    handle: RawHandle,
    created: u64,
) -> Option<corvid_protocol::wire::TerminalProcessInfo> {
    let executable = executable_name(handle)?;
    let argv = query_argv(handle);
    let cwd = read_process_cwd(pid, created)
        .and_then(|dir| dir.to_str().map(|s| sanitize_bounded(s, 1024)))
        .filter(|dir| !dir.is_empty());
    Some(corvid_protocol::wire::TerminalProcessInfo {
        pid,
        executable,
        argv,
        cwd,
    })
}

fn is_windows_shell_exe(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "cmd.exe"
            | "powershell.exe"
            | "pwsh.exe"
            | "sh.exe"
            | "bash.exe"
            | "zsh.exe"
            | "fish.exe"
            | "nu.exe"
    )
}

fn is_console_helper_exe(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "conhost.exe" | "openconsole.exe"
    )
}

fn sample_foreground_process(
    root_pid: u32,
    root_handle: OwnedHandle,
    root_created: u64,
) -> Option<corvid_protocol::wire::TerminalProcessInfo> {
    let mut cur_pid = root_pid;
    let mut cur_handle = root_handle;
    let mut cur_created = root_created;
    let mut cur_exe = executable_name(cur_handle.as_raw_handle())?;
    let mut tree = None;

    for _ in 0..8 {
        if !is_windows_shell_exe(&cur_exe) {
            break;
        }
        let entries = tree.get_or_insert_with(snapshot);
        let Some(entries) = entries.as_ref() else {
            break;
        };
        let mut best: Option<(u64, u32, OwnedHandle, String)> = None;
        for (&child_pid, &parent_pid) in entries {
            if parent_pid != cur_pid || child_pid == cur_pid {
                continue;
            }
            let Ok((child_handle, child_created)) = open_live_process(child_pid) else {
                continue;
            };
            if child_created < cur_created || !same_user_as_current(child_handle.as_raw_handle()) {
                continue;
            }
            let Some(child_exe) = executable_name(child_handle.as_raw_handle()) else {
                continue;
            };
            if is_console_helper_exe(&child_exe) {
                continue;
            }
            let replace = best.as_ref().is_none_or(|(best_created, best_pid, _, _)| {
                (child_created, child_pid) > (*best_created, *best_pid)
            });
            if replace {
                best = Some((child_created, child_pid, child_handle, child_exe));
            }
        }
        let Some((next_created, next_pid, next_handle, next_exe)) = best else {
            break;
        };
        cur_pid = next_pid;
        cur_handle = next_handle;
        cur_created = next_created;
        cur_exe = next_exe;
    }

    extract_process_info(cur_pid, cur_handle.as_raw_handle(), cur_created)
}

pub(super) fn read_initial_birth(
    pid: u32,
    expected_parent_pid: Option<u32>,
) -> Option<BirthIdentity> {
    let (handle, created) = open_live_process(pid).ok()?;
    if let Some(ppid) = expected_parent_pid {
        let pbi = query_basic_info(handle.as_raw_handle())?;
        if u32::try_from(pbi.InheritedFromUniqueProcessId).ok() != Some(ppid) {
            return None;
        }
    }
    Some(BirthIdentity::from_raw(created))
}

pub(super) fn sample_process(
    pid: u32,
    birth: &mut Option<BirthIdentity>,
    expected_parent_pid: Option<u32>,
) -> Option<(
    Option<PathBuf>,
    Option<corvid_protocol::wire::TerminalProcessInfo>,
)> {
    let (handle, created) = open_live_process(pid).ok()?;
    let observed_birth = BirthIdentity::from_raw(created);
    if let Some(expected_birth) = *birth {
        if expected_birth != observed_birth {
            return None;
        }
    } else {
        if let Some(ppid) = expected_parent_pid {
            let pbi = query_basic_info(handle.as_raw_handle())?;
            if u32::try_from(pbi.InheritedFromUniqueProcessId).ok() != Some(ppid) {
                return None;
            }
        }
        *birth = Some(observed_birth);
    }
    let cwd = read_process_cwd(pid, created);
    let fg = sample_foreground_process(pid, handle, created);
    Some((cwd, fg))
}

#[cfg(test)]
pub(crate) fn birth_token(pid: u32) -> Option<u64> {
    open_live_process(pid).ok().map(|(_, created)| created)
}

pub(crate) fn is_same_live_process(pid: u32, expected_birth: Option<u64>) -> bool {
    let Ok((_, created)) = open_live_process(pid) else {
        return false;
    };
    expected_birth.is_none_or(|birth| created == birth)
}

pub(crate) fn inspect_program_owner(pid: u32) -> Result<ProgramOwnerInfo, OwnerLookupError> {
    let (handle, created) = open_live_process(pid)?;
    let same_user = same_user_as_current(handle.as_raw_handle());
    let parent_pid = query_basic_info(handle.as_raw_handle())
        .and_then(|pbi| u32::try_from(pbi.InheritedFromUniqueProcessId).ok())
        .unwrap_or(0);
    let cwd = read_process_cwd(pid, created);
    Ok(ProgramOwnerInfo {
        uid: None,
        same_user,
        parent_pid,
        birth: BirthIdentity::from_raw(created),
        cwd,
    })
}

/// Returns true when `ancestor_pid` is a strict process-tree ancestor of `descendant_pid`.
pub(crate) fn is_ancestor(ancestor_pid: u32, descendant_pid: u32) -> bool {
    if ancestor_pid == 0 || descendant_pid == 0 || ancestor_pid == descendant_pid {
        return false;
    }
    let Ok((mut cur_handle, mut cur_created)) = open_live_process(descendant_pid) else {
        return false;
    };
    let mut current = descendant_pid;
    let mut visited = [0u32; 32];
    for i in 0..visited.len() {
        visited[i] = current;
        let Some(pbi) = query_basic_info(cur_handle.as_raw_handle()) else {
            return false;
        };
        let Ok(parent) = u32::try_from(pbi.InheritedFromUniqueProcessId) else {
            return false;
        };
        if parent == 0 || parent == current || visited[..=i].contains(&parent) {
            return false;
        }
        let Ok((parent_handle, parent_created)) = open_live_process(parent) else {
            return false;
        };
        if cur_created < parent_created {
            return false;
        }
        if parent == ancestor_pid {
            return true;
        }
        current = parent;
        cur_handle = parent_handle;
        cur_created = parent_created;
    }
    false
}

#[cfg(test)]
mod tests {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, DETACHED_PROCESS, GetCurrentProcess,
    };

    use super::*;

    #[test]
    fn process_key_reads_current_process_and_rejects_invalid_pid_or_handle() {
        let key = ProcessKey::read(std::process::id(), unsafe { GetCurrentProcess() })
            .expect("current process key");
        assert_eq!(key.pid, std::process::id());
        assert_ne!(key.created, 0);

        assert!(ProcessKey::read(0, unsafe { GetCurrentProcess() }).is_none());
        assert!(ProcessKey::read(std::process::id(), std::ptr::null_mut()).is_none());
    }

    #[test]
    fn shell_has_no_child_reflects_live_child_presence() {
        let mut standalone = Command::new("ping.exe")
            .args(["-n", "30", "127.0.0.1"])
            .creation_flags(DETACHED_PROCESS)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn ping");
        let standalone_key =
            ProcessKey::read(standalone.id(), standalone.as_raw_handle()).expect("standalone key");
        assert!(shell_has_no_child(standalone_key));
        let _ = standalone.kill();
        let _ = standalone.wait();

        let mut shell = Command::new("cmd.exe")
            .args(["/D", "/C", "ping -n 30 127.0.0.1 >nul"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn cmd with child");
        let shell_key = ProcessKey::read(shell.id(), shell.as_raw_handle()).expect("shell key");
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_child = false;
        while Instant::now() < deadline {
            if !shell_has_no_child(shell_key) {
                saw_child = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &shell.id().to_string()])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = shell.wait();
        assert!(
            saw_child,
            "expected shell_has_no_child to become false while ping is running"
        );
    }

    #[test]
    fn live_child_check_ignores_reused_pid_orphans_and_exited_handles() {
        let shell_created = 1_000_000;
        assert!(!is_live_child_of_shell(shell_created, shell_created - 1, 0));
        assert!(!is_live_child_of_shell(
            shell_created,
            shell_created + 10,
            1
        ));
        assert!(!is_live_child_of_shell(shell_created, 0, 0));
        assert!(is_live_child_of_shell(shell_created, shell_created, 0));
        assert!(is_live_child_of_shell(shell_created, shell_created + 10, 0));
    }

    #[test]
    fn inspect_program_owner_reads_current_process_and_rejects_missing_pid() {
        let owner = inspect_program_owner(std::process::id()).expect("current process owner");
        assert!(owner.same_user);
        assert_ne!(owner.birth.wire_value(), 0);
        #[cfg(target_pointer_width = "64")]
        assert!(owner.cwd.is_some());

        assert_eq!(inspect_program_owner(0), Err(OwnerLookupError::Gone));
        assert_eq!(
            inspect_program_owner(u32::MAX - 1),
            Err(OwnerLookupError::Gone)
        );
    }

    #[test]
    fn is_same_live_process_checks_birth_token_and_exit() {
        let pid = std::process::id();
        let birth = birth_token(pid).expect("current birth token");
        assert!(is_same_live_process(pid, None));
        assert!(is_same_live_process(pid, Some(birth)));
        assert!(!is_same_live_process(pid, Some(birth.wrapping_add(1))));
        assert!(!is_same_live_process(u32::MAX - 1, None));
    }

    #[test]
    fn extract_process_info_reads_current_executable_argv_and_cwd() {
        let pid = std::process::id();
        let (handle, created) = open_live_process(pid).expect("open current process");
        let info = extract_process_info(pid, handle.as_raw_handle(), created)
            .expect("current process info");
        assert_eq!(info.pid, pid);
        assert!(!info.executable.is_empty());
        assert!(!info.argv.is_empty());
        #[cfg(target_pointer_width = "64")]
        assert!(info.cwd.is_some());
    }

    #[test]
    fn sample_process_walks_shell_wrapper_to_child_executable_and_argv() {
        let mut shell = Command::new("cmd.exe")
            .args(["/D", "/C", "ping -n 30 127.0.0.1 >nul"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn cmd with child");

        let mut birth = read_initial_birth(shell.id(), Some(std::process::id()));
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut found = None;
        while Instant::now() < deadline {
            if let Some((_, Some(info))) = sample_process(shell.id(), &mut birth, None)
                && info.executable.eq_ignore_ascii_case("ping.exe")
            {
                found = Some(info);
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }

        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &shell.id().to_string()])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let _ = shell.wait();

        let info = found.expect("expected sample_process to descend cmd.exe into ping.exe");
        assert!(info.argv.iter().any(|arg| arg == "127.0.0.1"));
    }
}
