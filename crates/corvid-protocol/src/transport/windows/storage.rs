use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Component, Path, PathBuf, Prefix};
use std::ptr::{null, null_mut};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use uuid::Uuid;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW,
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_TYPE_DISK, GetDriveTypeW, GetFileInformationByHandle, GetFileType,
    GetVolumeInformationW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    OPEN_ALWAYS, OPEN_EXISTING, READ_CONTROL,
};
use windows_sys::Win32::System::SystemServices::FILE_PERSISTENT_ACLS;
use windows_sys::Win32::System::WindowsProgramming::DRIVE_FIXED;

use super::security::{PrivateDescriptor, checked, current_user, verify_private};

const LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(25);
const STATE_OPEN_TIMEOUT: Duration = Duration::from_millis(500);

pub struct StateDirectory {
    path: PathBuf,
    user: String,
    ancestors: Vec<File>,
}

impl StateDirectory {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_path(path, false)
    }

    pub fn create_all(path: &Path) -> Result<Self> {
        Self::open_path(path, true)
    }

    fn open_path(path: &Path, create: bool) -> Result<Self> {
        let mut components = path.components().peekable();
        let Some(Component::Prefix(prefix)) = components.next() else {
            bail!("Windows companion state requires an absolute local drive path");
        };
        let drive = match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => drive,
            _ => bail!("Windows companion state requires an absolute local drive path"),
        };
        ensure!(
            matches!(components.next(), Some(Component::RootDir)) && components.peek().is_some(),
            "Windows companion state requires a directory below a local drive root"
        );
        require_local_acl_volume(drive)?;

        let user = current_user()?;
        let descriptor = PrivateDescriptor::new(&user, true)?;
        let mut path = PathBuf::from(format!(r"\\?\{}:\", char::from(drive)));
        let mut ancestors = Vec::new();
        while let Some(component) = components.next() {
            let Component::Normal(name) = component else {
                bail!("Windows state path contains traversal")
            };
            check_component(name)?;
            path.push(name);
            let last = components.peek().is_none();
            let access =
                FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | if last { READ_CONTROL } else { 0 };
            let directory = match open_directory(&path, access) {
                Err(error) if create && error.kind() == ErrorKind::NotFound => {
                    create_directory(&path, &descriptor)?;
                    open_directory(&path, access)?
                }
                result => result?,
            };
            check_type(&directory, true)?;
            if last {
                verify_private(directory.as_raw_handle(), &user, true)?;
            }
            // Retaining handles without delete sharing prevents ancestor substitution.
            ancestors.push(directory);
        }
        Ok(Self {
            path,
            user,
            ancestors,
        })
    }

    pub fn lock_storage(&self) -> Result<File> {
        self.lock("state.lock", None)
    }

    /// Wait for another writer to release the usual exclusive storage handle.
    /// Only a sharing violation while opening the lock file is retried.
    pub fn lock_storage_with_timeout(&self, timeout: Duration) -> Result<File> {
        self.lock("state.lock", Some(timeout))
    }

    pub fn lock_startup(&self) -> Result<File> {
        self.lock("startup.lock", None)
    }

    pub fn lock_instance(&self) -> Result<File> {
        self.lock("daemon.lock", None)
    }

    pub(super) fn lock_role(&self, name: &str, timeout: Option<Duration>) -> Result<File> {
        self.lock(name, timeout)
    }

    pub(super) fn file_id(&self) -> Result<String> {
        let directory = self.ancestors.last().context("missing state directory")?;
        let info = file_information(directory)?;
        Ok(format!(
            "{:08x}-{:08x}{:08x}",
            info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow,
        ))
    }

    fn lock(&self, name: &str, timeout: Option<Duration>) -> Result<File> {
        let path = self.file_path(name)?;
        let descriptor = PrivateDescriptor::new(&self.user, false)?;
        let attributes = descriptor.attributes();
        let started = Instant::now();
        let lock = loop {
            let error = match open_file(
                &path,
                GENERIC_READ | GENERIC_WRITE,
                0,
                OPEN_ALWAYS,
                Some(&attributes),
            ) {
                Ok(lock) => break lock,
                Err(error) => error,
            };
            let Some(timeout) =
                timeout.filter(|_| error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32))
            else {
                return Err(error).context("acquiring private Windows state lock");
            };
            let delay = timeout
                .saturating_sub(started.elapsed())
                .min(LOCK_RETRY_INTERVAL);
            if !delay.is_zero() {
                thread::sleep(delay);
            }
            if started.elapsed() >= timeout {
                return Err(error).with_context(|| {
                    format!("timed out after {timeout:?} waiting for private Windows state lock")
                });
            }
        };
        self.check_file(&lock)?;
        Ok(lock)
    }

    pub fn read_private_file(&self, name: &str, max_bytes: u64) -> Result<Option<Vec<u8>>> {
        let path = self.file_path(name)?;
        let Some(file) = self.open_existing(name, &path, GENERIC_READ)? else {
            return Ok(None);
        };
        ensure!(
            file.metadata()?.len() <= max_bytes,
            "{name} exceeds its size limit"
        );
        let mut bytes = Vec::new();
        file.take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= max_bytes,
            "{name} exceeds its size limit"
        );
        Ok(Some(bytes))
    }

    pub fn read_private_file_prefix(
        &self,
        name: &str,
        max_bytes: u64,
    ) -> Result<Option<(Vec<u8>, u64)>> {
        let path = self.file_path(name)?;
        let Some(file) = self.open_existing(name, &path, GENERIC_READ)? else {
            return Ok(None);
        };
        let total_len = file.metadata()?.len();
        let mut bytes = Vec::new();
        file.take(max_bytes).read_to_end(&mut bytes)?;
        Ok(Some((bytes, total_len)))
    }

    pub fn remove_private_file(&self, name: &str) -> Result<bool> {
        let path = self.file_path(name)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => {
                Err(error).with_context(|| format!("removing private Windows state file {name}"))
            }
        }
    }

    pub fn list_private_file_names(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in
            fs::read_dir(&self.path).with_context(|| format!("listing {}", self.path.display()))?
        {
            let entry = entry?;
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if !kind.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.starts_with(".corvid-") || self.file_path(&name).is_err() {
                continue;
            }
            names.push(name);
        }
        Ok(names)
    }

    pub fn replace_private_file(&self, name: &str, bytes: &[u8]) -> Result<()> {
        let destination = self.file_path(name)?;
        drop(self.open_existing(name, &destination, FILE_READ_ATTRIBUTES | READ_CONTROL)?);
        let temporary = self.path.join(format!(".corvid-{}.tmp", Uuid::new_v4()));
        let descriptor = PrivateDescriptor::new(&self.user, false)?;
        let mut file = open_file(
            &temporary,
            GENERIC_READ | GENERIC_WRITE,
            0,
            CREATE_NEW,
            Some(&descriptor.attributes()),
        )?;
        let result = (|| {
            self.check_file(&file)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            drop(file);
            let source = wide(&temporary);
            let destination = wide(&destination);
            // Both paths are NUL-terminated and stay in the locked private directory.
            replace_file_with_retry(&source, &destination, name)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }

    fn open_existing(&self, name: &str, path: &Path, access: u32) -> Result<Option<File>> {
        let started = Instant::now();
        let file = loop {
            match open_file(path, access, FILE_SHARE_READ, OPEN_EXISTING, None) {
                Ok(file) => break file,
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
                Err(error) => {
                    let remaining = STATE_OPEN_TIMEOUT.saturating_sub(started.elapsed());
                    // Atomic replacement can briefly hold a conflicting handle.
                    if !is_transient_file_lock(&error) || remaining.is_zero() {
                        return Err(error)
                            .with_context(|| format!("opening private Windows state file {name}"));
                    }
                    thread::sleep(remaining.min(LOCK_RETRY_INTERVAL));
                }
            }
        };
        self.check_file(&file)?;
        Ok(Some(file))
    }

    fn check_file(&self, file: &File) -> Result<()> {
        check_type(file, false)?;
        verify_private(file.as_raw_handle(), &self.user, true)
    }

    fn file_path(&self, name: &str) -> Result<PathBuf> {
        let mut components = Path::new(name).components();
        let Some(Component::Normal(component)) = components.next() else {
            bail!("invalid private file name")
        };
        ensure!(
            components.next().is_none() && component == name,
            "invalid private file name"
        );
        check_component(component)?;
        Ok(self.path.join(component))
    }
}

fn is_transient_file_lock(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(code) if code == ERROR_SHARING_VIOLATION as i32 || code == ERROR_ACCESS_DENIED as i32
    )
}

fn replace_file_with_retry(source: &[u16], destination: &[u16], name: &str) -> Result<()> {
    let started = Instant::now();
    loop {
        let result = checked(unsafe {
            MoveFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        });
        match result {
            Ok(()) => return Ok(()),
            Err(error) => {
                let remaining = STATE_OPEN_TIMEOUT.saturating_sub(started.elapsed());
                if !is_transient_file_lock(&error) || remaining.is_zero() {
                    return Err(error).with_context(|| format!("publishing {name}"));
                }
                thread::sleep(remaining.min(LOCK_RETRY_INTERVAL));
            }
        }
    }
}

pub fn require_local_acl_volume(drive: u8) -> Result<()> {
    let root: Vec<_> = format!(r"{}:\", char::from(drive))
        .encode_utf16()
        .chain(Some(0))
        .collect();
    // SAFETY: The root is a NUL-terminated drive path.
    ensure!(
        unsafe { GetDriveTypeW(root.as_ptr()) } == DRIVE_FIXED,
        "Windows state requires a local fixed drive"
    );
    let mut flags = 0;
    // SAFETY: The API writes the volume flags and all optional buffers are null.
    checked(unsafe {
        GetVolumeInformationW(
            root.as_ptr(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            &mut flags,
            null_mut(),
            0,
        )
    })?;
    ensure!(
        flags & FILE_PERSISTENT_ACLS != 0,
        "Windows state requires persistent file ACLs"
    );
    Ok(())
}

pub fn check_component(name: &OsStr) -> Result<()> {
    let mut last = None;
    for unit in name.encode_wide() {
        ensure!(
            unit >= 32 && ![b':' as u16, b'/' as u16, b'\\' as u16].contains(&unit),
            "invalid Windows state path component"
        );
        last = Some(unit);
    }
    ensure!(
        !matches!(last, Some(32 | 46) | None),
        "invalid trailing character in Windows state path"
    );
    Ok(())
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

fn create_directory(path: &Path, descriptor: &PrivateDescriptor) -> Result<()> {
    let path = wide(path);
    let attributes = descriptor.attributes();
    // SAFETY: The path and security attributes are valid for the duration of the call.
    match checked(unsafe { CreateDirectoryW(path.as_ptr(), &attributes) }) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error).context("creating private Windows state directory"),
    }
}

fn open_directory(path: &Path, access: u32) -> io::Result<File> {
    open_file(
        path,
        access,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        OPEN_EXISTING,
        None,
    )
}

fn open_file(
    path: &Path,
    access: u32,
    sharing: u32,
    disposition: u32,
    attributes: Option<&SECURITY_ATTRIBUTES>,
) -> io::Result<File> {
    let path = wide(path);
    // SAFETY: The path is NUL-terminated and the optional descriptor outlives CreateFileW.
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            access,
            sharing,
            attributes.map_or(null(), std::ptr::from_ref),
            disposition,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateFileW returned a new owned handle.
    Ok(unsafe { File::from_raw_handle(handle) })
}

fn check_type(file: &File, directory: bool) -> Result<()> {
    let handle = file.as_raw_handle();
    // SAFETY: The handle is live and belongs to this File.
    ensure!(
        unsafe { GetFileType(handle) } == FILE_TYPE_DISK,
        "Windows state path is not a disk file"
    );
    let info = file_information(file)?;
    ensure!(
        info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT == 0,
        "Windows state path contains a reparse point"
    );
    ensure!(
        (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0) == directory,
        "Windows state path has the wrong file type"
    );
    ensure!(
        directory || info.nNumberOfLinks == 1,
        "Windows state file has hard links"
    );
    Ok(())
}

fn file_information(file: &File) -> Result<BY_HANDLE_FILE_INFORMATION> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: Windows fills the writable information structure for the live handle.
    checked(unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) })?;
    Ok(info)
}
