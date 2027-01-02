//! Cross-platform RAM double-buffered BGRA8 shared memory for offscreen `ui.pane`
//! surfaces (zero SSD writes, `SIGBUS`-safe host reads).
//!
//! Dimensions are capped at `MAX_PLUGIN_PANE_SURFACE_DIM` (4096x4096) with two
//! slots (`0` and `1`) paced to one in-flight frame.
//! - **Linux**: `shm_open` + `ftruncate` + immediate `shm_unlink` after attach;
//!   host reads via `pread` so a misbehaving plugin cannot trigger `SIGBUS` in
//!   Corvid Desktop.
//! - **macOS**: fixed-size `shm_open` + `ftruncate` + `mmap` (unlinked after
//!   attach), keeping names within `PSHMNAMLEN` (31 bytes).
//! - **Windows**: `CreateFileMappingW(INVALID_HANDLE_VALUE, ...)` with an
//!   owner-only DACL and `MapViewOfFile`.

use std::ptr::NonNull;

use anyhow::{Context, Result, bail, ensure};
use corvid_protocol::wire::PanePixelRect;
use corvid_protocol::{
    MAX_PLUGIN_PANE_DIRTY_RECTS, MAX_PLUGIN_PANE_SURFACE_DIM, valid_pane_pixel_rect,
    valid_pane_shm_name, valid_surface_dimensions,
};
use uuid::Uuid;

/// Pixel stride multiplier for premultiplied BGRA8 offscreen surfaces.
pub const SURFACE_BYTES_PER_PIXEL: u32 = 4;

/// Byte offsets and sizes for a validated double-buffered BGRA8 surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SurfaceLayout {
    pub width_px: u32,
    pub height_px: u32,
    pub stride_bytes: u32,
    pub slot0_offset: u64,
    pub slot1_offset: u64,
    pub slot_bytes: usize,
    pub total_bytes: usize,
}

impl SurfaceLayout {
    pub fn new(width_px: u32, height_px: u32) -> Result<Self> {
        ensure!(
            valid_surface_dimensions(width_px, height_px),
            "surface dimensions {width_px}x{height_px} must be within 1..={MAX_PLUGIN_PANE_SURFACE_DIM}"
        );
        let stride_bytes = width_px
            .checked_mul(SURFACE_BYTES_PER_PIXEL)
            .context("surface stride overflow")?;
        let stride_usize = usize::try_from(stride_bytes).context("stride size overflow")?;
        let height_usize = usize::try_from(height_px).context("height size overflow")?;
        let slot_bytes = stride_usize
            .checked_mul(height_usize)
            .context("surface slot size overflow")?;
        let total_bytes = slot_bytes
            .checked_mul(2)
            .context("surface double-buffer size overflow")?;
        let slot1_offset = u64::try_from(slot_bytes).context("slot offset overflow")?;
        Ok(Self {
            width_px,
            height_px,
            stride_bytes,
            slot0_offset: 0,
            slot1_offset,
            slot_bytes,
            total_bytes,
        })
    }

    pub fn slot_offset(&self, slot: u32) -> Result<u64> {
        match slot {
            0 => Ok(self.slot0_offset),
            1 => Ok(self.slot1_offset),
            _ => bail!("invalid double-buffer slot {slot}"),
        }
    }
}

pub struct HostSurfaceShm {
    layout: SurfaceLayout,
    name: String,
    #[cfg(unix)]
    unlinked: bool,
    #[cfg(target_os = "linux")]
    fd: std::os::fd::OwnedFd,
    #[cfg(target_os = "macos")]
    ptr: NonNull<u8>,
    #[cfg(windows)]
    mapping: WindowsMapping,
}

#[cfg(target_os = "macos")]
unsafe impl Send for HostSurfaceShm {}
#[cfg(target_os = "macos")]
unsafe impl Sync for HostSurfaceShm {}

impl HostSurfaceShm {
    pub fn create(width_px: u32, height_px: u32) -> Result<Self> {
        let layout = SurfaceLayout::new(width_px, height_px)?;
        #[cfg(target_os = "linux")]
        {
            create_linux_shm(layout)
        }
        #[cfg(target_os = "macos")]
        {
            create_macos_shm(layout)
        }
        #[cfg(windows)]
        {
            create_windows_shm(layout)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            let _ = layout;
            bail!("offscreen pane shared memory is unsupported on this platform");
        }
    }

    pub fn layout(&self) -> SurfaceLayout {
        self.layout
    }

    pub fn shm_name(&self) -> &str {
        &self.name
    }

    /// Unlinks the shared-memory name once the plugin has mapped it so no
    /// sibling process can open the name later. Safe to call multiple times.
    pub fn unlink_name(&mut self) {
        #[cfg(unix)]
        if !self.unlinked {
            self.unlinked = true;
            unlink_unix_shm_name(&self.name);
        }
    }

    pub fn read_slot(&self, slot: u32, dst: &mut [u8]) -> Result<()> {
        ensure!(
            dst.len() == self.layout.slot_bytes,
            "destination buffer size {} does not match slot size {}",
            dst.len(),
            self.layout.slot_bytes
        );
        let offset = self.layout.slot_offset(slot)?;
        self.read_bytes_at(offset, dst)
    }

    pub fn read_dirty_rects(
        &self,
        slot: u32,
        rects: &[PanePixelRect],
        dst: &mut [u8],
    ) -> Result<()> {
        ensure!(
            dst.len() == self.layout.slot_bytes,
            "destination buffer size {} does not match slot size {}",
            dst.len(),
            self.layout.slot_bytes
        );
        if rects.is_empty() {
            return self.read_slot(slot, dst);
        }
        ensure!(
            rects.len() <= MAX_PLUGIN_PANE_DIRTY_RECTS,
            "dirty rect count {} exceeds limit {MAX_PLUGIN_PANE_DIRTY_RECTS}",
            rects.len()
        );
        let base_offset = self.layout.slot_offset(slot)?;
        let stride = usize::try_from(self.layout.stride_bytes).context("stride overflow")?;
        for rect in rects {
            ensure!(
                valid_pane_pixel_rect(rect, self.layout.width_px, self.layout.height_px),
                "dirty rect {:?} out of bounds for {}x{}",
                rect,
                self.layout.width_px,
                self.layout.height_px
            );
            let x_bytes = usize::try_from(rect.x)? * usize::try_from(SURFACE_BYTES_PER_PIXEL)?;
            let row_bytes =
                usize::try_from(rect.width)? * usize::try_from(SURFACE_BYTES_PER_PIXEL)?;
            if x_bytes == 0 && row_bytes == stride {
                let start_row = usize::try_from(rect.y)?;
                let dst_start = start_row * stride;
                let block_bytes = usize::try_from(rect.height)? * stride;
                self.read_bytes_at(
                    base_offset + u64::try_from(dst_start)?,
                    &mut dst[dst_start..dst_start + block_bytes],
                )?;
                continue;
            }
            for row_offset in 0..rect.height {
                let y = usize::try_from(rect.y + row_offset)?;
                let dst_start = y * stride + x_bytes;
                self.read_bytes_at(
                    base_offset + u64::try_from(dst_start)?,
                    &mut dst[dst_start..dst_start + row_bytes],
                )?;
            }
        }
        Ok(())
    }

    fn read_bytes_at(&self, offset: u64, dst: &mut [u8]) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            pread_exact(&self.fd, offset, dst)
        }
        #[cfg(target_os = "macos")]
        {
            let start = usize::try_from(offset).context("shm offset overflow")?;
            let end = start.checked_add(dst.len()).context("shm range overflow")?;
            ensure!(
                end <= self.layout.total_bytes,
                "shm read range out of bounds"
            );
            // SAFETY: `self.ptr` maps `self.layout.total_bytes` read-only until Drop,
            // and macOS `ftruncate` keeps POSIX shm objects at their fixed size.
            let src =
                unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.layout.total_bytes) };
            dst.copy_from_slice(&src[start..end]);
            Ok(())
        }
        #[cfg(windows)]
        {
            let start = usize::try_from(offset).context("shm offset overflow")?;
            let end = start.checked_add(dst.len()).context("shm range overflow")?;
            ensure!(
                end <= self.layout.total_bytes,
                "shm read range out of bounds"
            );
            // SAFETY: `self.mapping` keeps the file mapping view valid until Drop.
            let src = unsafe {
                std::slice::from_raw_parts(self.mapping.ptr.as_ptr(), self.layout.total_bytes)
            };
            dst.copy_from_slice(&src[start..end]);
            Ok(())
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            let _ = (offset, dst);
            bail!("offscreen pane shared memory is unsupported on this platform");
        }
    }
}

impl Drop for HostSurfaceShm {
    fn drop(&mut self) {
        self.unlink_name();
        #[cfg(target_os = "macos")]
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast(), self.layout.total_bytes);
        }
    }
}

pub struct PluginSurfaceShm {
    layout: SurfaceLayout,
    ptr: NonNull<u8>,
    #[cfg(windows)]
    _handle: WindowsHandle,
}

unsafe impl Send for PluginSurfaceShm {}

impl PluginSurfaceShm {
    pub fn attach(shm_name: &str, layout: SurfaceLayout) -> Result<Self> {
        ensure!(
            valid_pane_shm_name(shm_name),
            "invalid offscreen pane shared memory name"
        );
        #[cfg(unix)]
        {
            attach_unix_shm(shm_name, layout)
        }
        #[cfg(windows)]
        {
            attach_windows_shm(shm_name, layout)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = layout;
            bail!("offscreen pane shared memory is unsupported on this platform");
        }
    }

    pub fn layout(&self) -> SurfaceLayout {
        self.layout
    }

    pub fn slot_mut(&mut self, slot: u32) -> Result<&mut [u8]> {
        let offset = usize::try_from(self.layout.slot_offset(slot)?)?;
        let end = offset
            .checked_add(self.layout.slot_bytes)
            .context("slot end overflow")?;
        ensure!(
            end <= self.layout.total_bytes,
            "slot range exceeds total shm length"
        );
        // SAFETY: `self.ptr` maps `self.layout.total_bytes` read/write for the lifetime of `self`.
        let full =
            unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.layout.total_bytes) };
        Ok(&mut full[offset..end])
    }
}

impl Drop for PluginSurfaceShm {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast(), self.layout.total_bytes);
        }
        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::System::Memory::UnmapViewOfFile(
                windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.ptr.as_ptr().cast(),
                },
            );
        }
    }
}

#[cfg(unix)]
fn next_unix_shm_name() -> String {
    let hex = Uuid::new_v4().as_simple().to_string();
    // macOS PSHMNAMLEN caps POSIX shm names at 31 bytes including leading '/'.
    format!("/cvp-{}", &hex[..24])
}

#[cfg(unix)]
fn unlink_unix_shm_name(name: &str) {
    if let Ok(c_name) = std::ffi::CString::new(name) {
        // SAFETY: `c_name` is a NUL-terminated POSIX shm name.
        unsafe {
            libc::shm_unlink(c_name.as_ptr());
        }
    }
}

#[cfg(unix)]
fn open_unix_host_fd(layout: SurfaceLayout) -> Result<(String, std::os::fd::OwnedFd)> {
    use std::os::fd::{FromRawFd, OwnedFd};

    let size = libc::off_t::try_from(layout.total_bytes).context("shm size exceeds off_t")?;
    for _ in 0..8 {
        let name = next_unix_shm_name();
        let c_name = std::ffi::CString::new(name.as_str()).context("invalid shm name")?;
        #[cfg(target_os = "linux")]
        let flags = libc::O_CREAT | libc::O_EXCL | libc::O_RDWR | libc::O_CLOEXEC;
        #[cfg(not(target_os = "linux"))]
        let flags = libc::O_CREAT | libc::O_EXCL | libc::O_RDWR;

        // SAFETY: `c_name` is a valid C string and mode 0o600 restricts access to the owning user.
        #[cfg(target_os = "linux")]
        let raw_fd = unsafe { libc::shm_open(c_name.as_ptr(), flags, 0o600 as libc::mode_t) };
        #[cfg(not(target_os = "linux"))]
        let raw_fd = unsafe { libc::shm_open(c_name.as_ptr(), flags, 0o600 as libc::c_uint) };
        if raw_fd < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::AlreadyExists {
                continue;
            }
            return Err(err).with_context(|| format!("shm_open('{name}') failed"));
        }

        // SAFETY: `raw_fd` is newly opened and owned by us.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        #[cfg(not(target_os = "linux"))]
        {
            use std::os::fd::AsRawFd;
            // SAFETY: setting FD_CLOEXEC on a valid descriptor we own.
            unsafe {
                libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
            }
        }

        {
            use std::os::fd::AsRawFd;
            // SAFETY: `fd` is open with O_RDWR and `size` is positive.
            if unsafe { libc::ftruncate(fd.as_raw_fd(), size) } != 0 {
                let err = std::io::Error::last_os_error();
                unlink_unix_shm_name(&name);
                return Err(err).context("ftruncate on host surface shm failed");
            }
        }
        return Ok((name, fd));
    }
    bail!("failed to allocate unique offscreen pane shm object");
}

#[cfg(target_os = "linux")]
fn create_linux_shm(layout: SurfaceLayout) -> Result<HostSurfaceShm> {
    let (name, fd) = open_unix_host_fd(layout)?;
    Ok(HostSurfaceShm {
        layout,
        name,
        unlinked: false,
        fd,
    })
}

#[cfg(target_os = "linux")]
fn pread_exact(fd: &std::os::fd::OwnedFd, mut offset: u64, mut dst: &mut [u8]) -> Result<()> {
    use std::os::fd::AsRawFd;

    while !dst.is_empty() {
        let off = libc::off_t::try_from(offset).context("pread offset overflow")?;
        // SAFETY: `fd` is a valid open descriptor and `dst` is valid for `dst.len()` writes.
        let n = unsafe { libc::pread(fd.as_raw_fd(), dst.as_mut_ptr().cast(), dst.len(), off) };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err).context("pread from offscreen pane shm failed");
        }
        if n == 0 {
            bail!("offscreen pane shm truncated before expected byte range");
        }
        let read = usize::try_from(n)?;
        offset = offset
            .checked_add(u64::try_from(read)?)
            .context("offset overflow")?;
        dst = &mut dst[read..];
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn create_macos_shm(layout: SurfaceLayout) -> Result<HostSurfaceShm> {
    use std::os::fd::AsRawFd;

    let (name, fd) = open_unix_host_fd(layout)?;
    // SAFETY: `fd` covers `layout.total_bytes` from `ftruncate`; map read-only in host.
    let mapped = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            layout.total_bytes,
            libc::PROT_READ,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        )
    };
    if mapped == libc::MAP_FAILED {
        let err = std::io::Error::last_os_error();
        unlink_unix_shm_name(&name);
        return Err(err).context("mmap on macOS host surface shm failed");
    }
    let Some(ptr) = NonNull::new(mapped.cast::<u8>()) else {
        unlink_unix_shm_name(&name);
        bail!("mmap returned null pointer");
    };
    Ok(HostSurfaceShm {
        layout,
        name,
        unlinked: false,
        ptr,
    })
}

#[cfg(unix)]
fn attach_unix_shm(shm_name: &str, layout: SurfaceLayout) -> Result<PluginSurfaceShm> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let c_name = std::ffi::CString::new(shm_name).context("invalid shm name")?;
    #[cfg(target_os = "linux")]
    let flags = libc::O_RDWR | libc::O_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = libc::O_RDWR;

    // SAFETY: opening existing shared memory created by the host without O_CREAT.
    #[cfg(target_os = "linux")]
    let raw_fd = unsafe { libc::shm_open(c_name.as_ptr(), flags, 0 as libc::mode_t) };
    #[cfg(not(target_os = "linux"))]
    let raw_fd = unsafe { libc::shm_open(c_name.as_ptr(), flags, 0 as libc::c_uint) };
    if raw_fd < 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("shm_open('{shm_name}') failed"));
    }
    // SAFETY: `raw_fd` is newly opened and owned by us.
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    #[cfg(not(target_os = "linux"))]
    // SAFETY: marking fd close-on-exec.
    unsafe {
        libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
    }

    // SAFETY: `stat` zero-initialized before calling `fstat`.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut stat) } != 0 {
        return Err(std::io::Error::last_os_error()).context("fstat on surface shm failed");
    }
    let min_size = libc::off_t::try_from(layout.total_bytes).context("shm size overflow")?;
    ensure!(
        stat.st_size >= min_size,
        "surface shm size {} smaller than expected {}",
        stat.st_size,
        min_size
    );

    // SAFETY: `fd` has at least `layout.total_bytes` backing bytes.
    let mapped = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            layout.total_bytes,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        )
    };
    if mapped == libc::MAP_FAILED {
        return Err(std::io::Error::last_os_error()).context("mmap on plugin surface shm failed");
    }
    let ptr = NonNull::new(mapped.cast::<u8>()).context("mmap returned null pointer")?;
    Ok(PluginSurfaceShm { layout, ptr })
}

#[cfg(windows)]
struct WindowsHandle(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
unsafe impl Send for WindowsHandle {}
#[cfg(windows)]
unsafe impl Sync for WindowsHandle {}

#[cfg(windows)]
impl Drop for WindowsHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

#[cfg(windows)]
struct WindowsMapping {
    _handle: WindowsHandle,
    ptr: NonNull<u8>,
    _len: usize,
}

#[cfg(windows)]
unsafe impl Send for WindowsMapping {}
#[cfg(windows)]
unsafe impl Sync for WindowsMapping {}

#[cfg(windows)]
impl Drop for WindowsMapping {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::System::Memory::UnmapViewOfFile(
                windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.ptr.as_ptr().cast(),
                },
            );
        }
    }
}

#[cfg(windows)]
fn encode_wide(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(windows)]
struct LocalMem(*mut std::ffi::c_void);

#[cfg(windows)]
impl Drop for LocalMem {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                windows_sys::Win32::Foundation::LocalFree(self.0);
            }
        }
    }
}

#[cfg(windows)]
fn current_user_sid_string() -> Result<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INSUFFICIENT_BUFFER, GetLastError};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(std::io::Error::last_os_error()).context("OpenProcessToken failed");
    }
    struct TokenGuard(windows_sys::Win32::Foundation::HANDLE);
    impl Drop for TokenGuard {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
    let token_guard = TokenGuard(token);

    let mut len = 0u32;
    let ok =
        unsafe { GetTokenInformation(token_guard.0, TokenUser, std::ptr::null_mut(), 0, &mut len) };
    if ok == 0 && unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER {
        return Err(std::io::Error::last_os_error()).context("GetTokenInformation size failed");
    }
    let mut buf = vec![0u8; len as usize];
    if unsafe {
        GetTokenInformation(
            token_guard.0,
            TokenUser,
            buf.as_mut_ptr().cast(),
            len,
            &mut len,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error()).context("GetTokenInformation failed");
    }
    // SAFETY: buffer was populated with TOKEN_USER by GetTokenInformation.
    let user = unsafe { &*buf.as_ptr().cast::<TOKEN_USER>() };
    let mut sid_wide: *mut u16 = std::ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(user.User.Sid, &mut sid_wide) } == 0 {
        return Err(std::io::Error::last_os_error()).context("ConvertSidToStringSidW failed");
    }
    let _sid_guard = LocalMem(sid_wide.cast());
    let mut wchar_len = 0usize;
    // SAFETY: ConvertSidToStringSidW returns a NUL-terminated UTF-16 string.
    while unsafe { *sid_wide.add(wchar_len) } != 0 {
        wchar_len += 1;
    }
    let slice = unsafe { std::slice::from_raw_parts(sid_wide, wchar_len) };
    Ok(String::from_utf16_lossy(slice))
}

#[cfg(windows)]
fn create_windows_shm(layout: SurfaceLayout) -> Result<HostSurfaceShm> {
    use windows_sys::Win32::Foundation::{
        ERROR_ALREADY_EXISTS, GetLastError, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_READ, MapViewOfFile, PAGE_READWRITE,
    };

    let sid = current_user_sid_string()?;
    let sddl = encode_wide(&format!("D:P(A;;GA;;;{sid})"));
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error())
            .context("ConvertStringSecurityDescriptorToSecurityDescriptorW failed");
    }
    let _sd_guard = LocalMem(descriptor.cast());
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };

    let name = format!(r"Local\corvid-pane-{}", Uuid::new_v4().as_simple());
    let wide_name = encode_wide(&name);
    let total_u64 = u64::try_from(layout.total_bytes)?;
    let size_high = (total_u64 >> 32) as u32;
    let size_low = total_u64 as u32;
    // SAFETY: `sa` points to a valid security descriptor owned until `_sd_guard` drops.
    let raw_handle = unsafe {
        CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            &sa,
            PAGE_READWRITE,
            size_high,
            size_low,
            wide_name.as_ptr(),
        )
    };
    if raw_handle.is_null() {
        return Err(std::io::Error::last_os_error()).context("CreateFileMappingW failed");
    }
    let handle = WindowsHandle(raw_handle);
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        bail!("offscreen pane shm name collision");
    }
    let mapped = unsafe { MapViewOfFile(handle.0, FILE_MAP_READ, 0, 0, layout.total_bytes) };
    let ptr = NonNull::new(mapped.Value.cast::<u8>())
        .context("MapViewOfFile failed on Windows host shm")?;
    Ok(HostSurfaceShm {
        layout,
        name,
        mapping: WindowsMapping {
            _handle: handle,
            ptr,
            _len: layout.total_bytes,
        },
    })
}

#[cfg(windows)]
fn attach_windows_shm(shm_name: &str, layout: SurfaceLayout) -> Result<PluginSurfaceShm> {
    use windows_sys::Win32::System::Memory::{
        FILE_MAP_ALL_ACCESS, MEMORY_BASIC_INFORMATION, MapViewOfFile, OpenFileMappingW,
        VirtualQuery,
    };

    ensure!(
        shm_name.starts_with(r"Local\corvid-pane-"),
        "invalid Windows shm name prefix"
    );
    let wide_name = encode_wide(shm_name);
    let raw_handle = unsafe { OpenFileMappingW(FILE_MAP_ALL_ACCESS, 0, wide_name.as_ptr()) };
    if raw_handle.is_null() {
        return Err(std::io::Error::last_os_error()).context("OpenFileMappingW failed");
    }
    let handle = WindowsHandle(raw_handle);
    let mapped = unsafe { MapViewOfFile(handle.0, FILE_MAP_ALL_ACCESS, 0, 0, layout.total_bytes) };
    let ptr = NonNull::new(mapped.Value.cast::<u8>())
        .context("MapViewOfFile failed on Windows plugin shm")?;
    // SAFETY: MEMORY_BASIC_INFORMATION is a plain Win32 POD struct filled by VirtualQuery.
    let mut mbi: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    let queried = unsafe {
        VirtualQuery(
            ptr.as_ptr().cast(),
            &mut mbi,
            std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if queried == 0 || mbi.RegionSize < layout.total_bytes {
        unsafe {
            windows_sys::Win32::System::Memory::UnmapViewOfFile(mapped);
        }
        bail!("Windows plugin surface shm region smaller than expected");
    }
    Ok(PluginSurfaceShm {
        layout,
        ptr,
        _handle: handle,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_and_plugin_shm_round_trip_slots_dirty_rects_and_unlink() {
        let mut host = HostSurfaceShm::create(8, 6).expect("create host shm");
        let layout = host.layout();
        assert_eq!(layout.stride_bytes, 32);
        assert_eq!(layout.slot_bytes, 192);
        assert_eq!(layout.total_bytes, 384);
        assert!(valid_pane_shm_name(host.shm_name()));

        let mut plugin = PluginSurfaceShm::attach(host.shm_name(), layout).expect("attach plugin");
        host.unlink_name();

        #[cfg(unix)]
        {
            assert!(
                PluginSurfaceShm::attach(host.shm_name(), layout).is_err(),
                "unlinked Unix shm name must not remain openable"
            );
        }

        // Write distinct patterns to slot 0 and slot 1.
        plugin.slot_mut(0).unwrap().fill(0x11);
        plugin.slot_mut(1).unwrap().fill(0x22);

        let mut host_buf = vec![0u8; layout.slot_bytes];
        host.read_slot(0, &mut host_buf).unwrap();
        assert!(host_buf.iter().all(|&b| b == 0x11));
        host.read_slot(1, &mut host_buf).unwrap();
        assert!(host_buf.iter().all(|&b| b == 0x22));

        // Update only a 2x2 rect at (2, 1) in slot 1 and verify dirty-rect copy preserves surrounding bytes.
        let s1 = plugin.slot_mut(1).unwrap();
        for y in 1..3usize {
            let start = y * 32 + 2 * 4;
            s1[start..start + 8].fill(0xAA);
        }
        host_buf.fill(0x55);
        host.read_dirty_rects(
            1,
            &[PanePixelRect {
                x: 2,
                y: 1,
                width: 2,
                height: 2,
            }],
            &mut host_buf,
        )
        .unwrap();
        for y in 0..6usize {
            for x in 0..8usize {
                let idx = y * 32 + x * 4;
                let expected = if (1..3).contains(&y) && (2..4).contains(&x) {
                    0xAA
                } else {
                    0x55
                };
                assert_eq!(&host_buf[idx..idx + 4], &[expected; 4]);
            }
        }
    }

    #[test]
    fn rejects_invalid_surface_dimensions_and_names() {
        assert!(HostSurfaceShm::create(0, 100).is_err());
        assert!(HostSurfaceShm::create(100, 4097).is_err());
        let layout = SurfaceLayout::new(4, 4).unwrap();
        assert!(PluginSurfaceShm::attach("/tmp/bad-name", layout).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_host_read_survives_peer_truncation_without_sigbus() {
        use std::os::fd::AsRawFd;

        let mut host = HostSurfaceShm::create(16, 16).unwrap();
        let layout = host.layout();
        let plugin = PluginSurfaceShm::attach(host.shm_name(), layout).unwrap();
        host.unlink_name();
        drop(plugin);

        // Simulate a malicious peer shrinking the backing object.
        assert_eq!(unsafe { libc::ftruncate(host.fd.as_raw_fd(), 0) }, 0);
        let mut dst = vec![0u8; layout.slot_bytes];
        assert!(
            host.read_slot(0, &mut dst).is_err(),
            "pread must return Err rather than raising SIGBUS"
        );
    }
}
