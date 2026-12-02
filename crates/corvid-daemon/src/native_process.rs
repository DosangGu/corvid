use std::collections::BTreeMap;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::{FILETIME, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::GetProcessTimes;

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
    entries.contains_key(&shell.pid) && !entries.values().any(|parent| *parent == shell.pid)
}

fn snapshot() -> Option<BTreeMap<u32, u32>> {
    let raw = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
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
