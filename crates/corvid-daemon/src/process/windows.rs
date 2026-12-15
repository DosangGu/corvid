use std::collections::BTreeMap;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::{
    ERROR_BAD_LENGTH, FILETIME, GetLastError, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

const MAX_PROCESSES: usize = 8192;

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
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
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
}
