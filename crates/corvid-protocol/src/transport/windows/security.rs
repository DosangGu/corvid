use std::ffi::c_void;
use std::io;
use std::mem::offset_of;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::null_mut;

use anyhow::{Context, Result, ensure};
use windows_sys::Win32::Foundation::{ERROR_SUCCESS, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SE_FILE_OBJECT, SE_OBJECT_TYPE, SE_REGISTRY_KEY,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, GetAce,
    GetSecurityDescriptorControl, GetTokenInformation, IsValidSid, OWNER_SECURITY_INFORMATION,
    PSID, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_STATISTICS, TOKEN_USER,
    TokenStatistics, TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
use windows_sys::Win32::System::Registry::KEY_ALL_ACCESS;
use windows_sys::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::core::BOOL;

const SID_LIMIT: usize = 256;

pub fn current_user() -> Result<String> {
    // SAFETY: GetCurrentProcess returns a valid pseudo-handle to this process.
    process_user(unsafe { GetCurrentProcess() })
}

pub fn process_user(process: HANDLE) -> Result<String> {
    let token = process_token(process)?;
    let mut size = 0;
    // SAFETY: A zero-sized call queries the required storage size without writing a buffer.
    unsafe { GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut size) };
    ensure!(
        (size_of::<TOKEN_USER>()..=4096).contains(&(size as usize)),
        "invalid Windows user token size"
    );
    let mut buffer = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    // SAFETY: The aligned buffer has at least `size` bytes.
    checked(unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size,
            &mut size,
        )
    })?;
    // SAFETY: TokenUser populates a TOKEN_USER and SID within the live aligned buffer.
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    sid_text(user.User.Sid)
}

pub fn current_logon() -> Result<u64> {
    // SAFETY: GetCurrentProcess returns a valid pseudo-handle to this process.
    process_logon(unsafe { GetCurrentProcess() })
}

pub fn process_logon(process: HANDLE) -> Result<u64> {
    let token = process_token(process)?;
    let mut statistics = TOKEN_STATISTICS::default();
    let mut size = 0;
    // SAFETY: TokenStatistics writes the fixed-size structure and its actual length.
    checked(unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenStatistics,
            std::ptr::from_mut(&mut statistics).cast(),
            size_of::<TOKEN_STATISTICS>() as u32,
            &mut size,
        )
    })?;
    ensure!(
        size as usize == size_of::<TOKEN_STATISTICS>(),
        "invalid Windows token statistics size"
    );
    let id = statistics.AuthenticationId;
    Ok(u64::from(id.HighPart as u32) << 32 | u64::from(id.LowPart))
}

fn process_token(process: HANDLE) -> Result<OwnedHandle> {
    let mut token: HANDLE = null_mut();
    // SAFETY: OpenProcessToken writes a new handle to the supplied pointer.
    checked(unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) })
        .context("opening Windows user token")?;
    // SAFETY: The successful call transfers ownership of the handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(token) })
}

pub struct PrivateDescriptor(LocalAllocation);

impl PrivateDescriptor {
    pub fn new(user: &str, directory: bool) -> Result<Self> {
        let inheritance = if directory { "OICI" } else { "" };
        Self::from_sddl(&format!("O:{user}D:P(A;{inheritance};FA;;;{user})"))
    }

    pub fn registry(user: &str) -> Result<Self> {
        Self::from_sddl(&format!("O:{user}D:P(A;;KA;;;{user})"))
    }

    fn from_sddl(sddl: &str) -> Result<Self> {
        let text: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
        let mut descriptor = null_mut();
        // SAFETY: The input is NUL-terminated and Windows allocates the result with LocalAlloc.
        checked(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                1,
                &mut descriptor,
                null_mut(),
            )
        })
        .context("creating private Windows security descriptor")?;
        Ok(Self(LocalAllocation(descriptor)))
    }

    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: 0,
        }
    }
}

pub fn verify_private(handle: HANDLE, user: &str, require_protected: bool) -> Result<()> {
    verify_acl(
        handle,
        user,
        SE_FILE_OBJECT,
        FILE_ALL_ACCESS,
        require_protected,
    )
}

pub fn verify_private_registry(handle: HANDLE, user: &str) -> Result<()> {
    verify_acl(handle, user, SE_REGISTRY_KEY, KEY_ALL_ACCESS, true)
}

fn verify_acl(
    handle: HANDLE,
    user: &str,
    object: SE_OBJECT_TYPE,
    mask: u32,
    require_protected: bool,
) -> Result<()> {
    let mut owner = null_mut();
    let mut acl: *mut ACL = null_mut();
    let mut descriptor = null_mut();
    // SAFETY: Windows writes the owner and ACL pointers into the allocated descriptor.
    let result = unsafe {
        GetSecurityInfo(
            handle,
            object,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut acl,
            null_mut(),
            &mut descriptor,
        )
    };
    if result != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(result as i32))
            .context("checking Windows object ACL");
    }
    let descriptor = LocalAllocation(descriptor);
    ensure!(
        sid_text(owner)? == user,
        "Windows object belongs to a different user"
    );
    ensure!(!acl.is_null(), "Windows object has no private ACL");
    // SAFETY: The ACL is non-null and owned by `descriptor` until this function returns.
    ensure!(
        unsafe { (*acl).AceCount } == 1,
        "Windows object ACL grants additional access"
    );
    verify_user_ace(acl, user, mask)?;
    if require_protected {
        let mut control = 0;
        let mut revision = 0;
        // SAFETY: The descriptor remains allocated and both result pointers are writable.
        checked(unsafe {
            GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision)
        })?;
        ensure!(
            control & SE_DACL_PROTECTED != 0,
            "Windows state ACL must block parent inheritance"
        );
    }
    Ok(())
}

fn verify_user_ace(acl: *const ACL, user: &str, mask: u32) -> Result<()> {
    // SAFETY: `verify_acl` validated `acl` is non-null, owned by the live
    // `LocalAllocation` security descriptor, and has `AceCount == 1`.
    let acl_size = usize::from(unsafe { (*acl).AclSize });
    ensure!(acl_size >= size_of::<ACL>(), "invalid Windows ACL size");

    let mut ace: *mut c_void = null_mut();
    // SAFETY: The caller verified there is one ACE in the live ACL.
    checked(unsafe { GetAce(acl, 0, &mut ace) })?;
    ensure!(!ace.is_null(), "Windows object ACL entry is missing");

    // Verify the ACE pointer returned by `GetAce` lies within the live ACL
    // buffer before reading its header and access fields.
    let acl_start = acl.addr();
    let ace_start = ace.addr();
    let ace_offset = ace_start
        .checked_sub(acl_start)
        .filter(|&offset| offset >= size_of::<ACL>())
        .context("Windows ACE pointer falls outside ACL bounds")?;
    let remaining = acl_size
        .checked_sub(ace_offset)
        .context("Windows ACE offset exceeds ACL size")?;
    ensure!(
        remaining >= size_of::<ACE_HEADER>(),
        "Windows ACE header exceeds ACL bounds"
    );

    // SAFETY: `ace_offset..ace_offset + size_of::<ACE_HEADER>()` is within the
    // live `LocalAllocation`-owned ACL buffer. `read_unaligned` avoids creating
    // a reference if the OS buffer is not aligned for the target struct.
    let header = unsafe { ace.cast::<ACE_HEADER>().read_unaligned() };
    let ace_size = usize::from(header.AceSize);
    ensure!(
        ace_size <= remaining
            && u32::from(header.AceType) == ACCESS_ALLOWED_ACE_TYPE
            && ace_size >= size_of::<ACCESS_ALLOWED_ACE>() + 4,
        "invalid private Windows access rule"
    );

    // SAFETY: `ace_size >= size_of::<ACCESS_ALLOWED_ACE>() + 4` and
    // `ace_offset + ace_size <= acl_size` guarantee the entire
    // `ACCESS_ALLOWED_ACE` struct lies within the live ACL buffer.
    let access = unsafe { ace.cast::<ACCESS_ALLOWED_ACE>().read_unaligned() };
    // SAFETY: `offset_of!(ACCESS_ALLOWED_ACE, SidStart)` is within `ace_size`.
    let sid: PSID = unsafe {
        ace.cast::<u8>()
            .add(offset_of!(ACCESS_ALLOWED_ACE, SidStart))
    }
    .cast();
    // SAFETY: The size check above includes the SID header and its subauthority count.
    let count = unsafe { *sid.cast::<u8>().add(1) };
    ensure!(
        ace_size >= offset_of!(ACCESS_ALLOWED_ACE, SidStart) + 8 + 4 * usize::from(count),
        "invalid SID length in Windows access rule"
    );
    ensure!(
        access.Mask == mask && sid_text(sid)? == user,
        "Windows object ACL must grant access only to the current user"
    );
    Ok(())
}

fn sid_text(sid: PSID) -> Result<String> {
    // SAFETY: Non-null SIDs passed here originate in an OS token or security descriptor.
    ensure!(
        !sid.is_null() && unsafe { IsValidSid(sid) } != 0,
        "invalid Windows SID"
    );
    let mut text = null_mut();
    // SAFETY: Windows writes a pointer to a LocalAlloc-backed NUL-terminated string.
    checked(unsafe { ConvertSidToStringSidW(sid, &mut text) })?;
    let _allocation = LocalAllocation(text.cast());
    // SAFETY: The Windows API guarantees the returned string has a NUL terminator.
    let len = (0..SID_LIMIT)
        .find(|&index| unsafe { *text.add(index) == 0 })
        .context("Windows SID exceeds size bound")?;
    // SAFETY: `text` is a valid LocalAlloc-backed buffer of at least `len` UTF-16 units.
    let slice = unsafe { std::slice::from_raw_parts(text, len) };
    Ok(String::from_utf16(slice)?)
}

pub fn checked(result: BOOL) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

struct LocalAllocation(*mut c_void);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: All pointers wrapped here were allocated by documented LocalAlloc APIs.
            unsafe { LocalFree(self.0) };
        }
    }
}
