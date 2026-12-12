use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use corvid_async::time::{sleep, timeout};
use corvid_protocol::COMMAND_TIMEOUT;
use windows_sys::Win32::Foundation::{HWND, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    QueryFullProcessImageNameW, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetWindowThreadProcessId, PostThreadMessageW, WM_QUIT,
};

struct Process {
    handle: OwnedHandle,
    pid: u32,
}

impl Process {
    fn open(pid: u32) -> Result<Self> {
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                pid,
            )
        };
        ensure!(
            !handle.is_null(),
            "cannot open Desktop process: {}",
            std::io::Error::last_os_error()
        );
        Ok(Self {
            handle: unsafe { OwnedHandle::from_raw_handle(handle) },
            pid,
        })
    }

    fn image_path(&self) -> Result<PathBuf> {
        let mut path = vec![0; 32768];
        let mut length = path.len() as u32;
        checked(unsafe {
            QueryFullProcessImageNameW(
                self.handle.as_raw_handle(),
                0,
                path.as_mut_ptr(),
                &mut length,
            )
        })?;
        Ok(PathBuf::from(OsString::from_wide(&path[..length as usize])))
    }

    fn exited(&self) -> Result<bool> {
        match unsafe { WaitForSingleObject(self.handle.as_raw_handle(), 0) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(std::io::Error::last_os_error().into()),
        }
    }

    async fn window(&self) -> Result<HWND> {
        timeout(COMMAND_TIMEOUT, async {
            let class: Vec<u16> = "Zed::Window\0".encode_utf16().collect();
            loop {
                ensure!(!self.exited()?, "Desktop exited before replacement");
                let mut previous = null_mut();
                loop {
                    let window = unsafe {
                        FindWindowExW(null_mut(), previous, class.as_ptr(), std::ptr::null())
                    };
                    if window.is_null() {
                        break;
                    }
                    let mut pid = 0;
                    unsafe {
                        GetWindowThreadProcessId(window, &mut pid);
                    }
                    if pid == self.pid {
                        return Ok(window);
                    }
                    previous = window;
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .context("cannot find the running Desktop window")?
    }

    async fn quit(&self) -> Result<()> {
        let window = self.window().await?;
        let mut pid = 0;
        let thread = unsafe { GetWindowThreadProcessId(window, &mut pid) };
        ensure!(
            pid == self.pid && thread != 0 && !self.exited()?,
            "Desktop window changed during replacement"
        );
        checked(unsafe { PostThreadMessageW(thread, WM_QUIT, 0, 0) })?;
        timeout(COMMAND_TIMEOUT, async {
            while !self.exited()? {
                sleep(Duration::from_millis(50)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("old Desktop did not exit for the update")?
    }
}

fn checked(result: i32) -> Result<()> {
    if result == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

/// Retire an older Windows Desktop executable that predates update_protocol IPC.
pub(crate) async fn close_legacy_desktop(pid: u32, image: &Path) -> Result<()> {
    let process = Process::open(pid)?;
    ensure!(
        image
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("corvid-desktop.exe"))
            && std::fs::canonicalize(process.image_path()?)? == std::fs::canonicalize(image)?,
        "the running Desktop image changed"
    );
    process.quit().await
}
