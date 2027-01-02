//! Linux plugin sandbox backend using Landlock filesystem rules, seccomp-bpf
//! (`AF_UNIX`-only socket filtering with x32 ABI rejection), and
//! `PR_SET_NO_NEW_PRIVS`.

use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::{
    SandboxEnforceMode, SandboxFallback, SandboxPolicy, SandboxProfile, SandboxStatus,
    SandboxedChild, configure_base_command,
};

const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;

const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;

const LANDLOCK_ACCESS_FS_EXECUTE: u64 = 1 << 0;
const LANDLOCK_ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
const LANDLOCK_ACCESS_FS_READ_FILE: u64 = 1 << 2;
const LANDLOCK_ACCESS_FS_READ_DIR: u64 = 1 << 3;
const LANDLOCK_ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
const LANDLOCK_ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
const LANDLOCK_ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
const LANDLOCK_ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
const LANDLOCK_ACCESS_FS_MAKE_REG: u64 = 1 << 8;
const LANDLOCK_ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
const LANDLOCK_ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
const LANDLOCK_ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
const LANDLOCK_ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
const LANDLOCK_ACCESS_FS_TRUNCATE: u64 = 1 << 14;

const LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;
const LANDLOCK_SCOPE_SIGNAL: u64 = 1 << 1;

#[repr(C)]
struct LandlockRulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

#[repr(C, packed)]
struct LandlockPathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

const BPF_LD_W_ABS: u16 = 0x20;
const BPF_JMP_JEQ_K: u16 = 0x15;
#[cfg(target_arch = "x86_64")]
const BPF_JMP_JSET_K: u16 = 0x45;
const BPF_RET_K: u16 = 0x06;

const SECCOMP_RET_KILL_THREAD: u32 = 0x0000_0000;
const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
const SECCOMP_RET_ALLOW: u32 = 0x7FFF_0000;

fn bpf_stmt(code: u16, k: u32) -> SockFilter {
    SockFilter {
        code,
        jt: 0,
        jf: 0,
        k,
    }
}

fn bpf_jump(code: u16, k: u32, jt: u8, jf: u8) -> SockFilter {
    SockFilter { code, jt, jf, k }
}

fn probe_landlock_abi() -> Option<u32> {
    let ver = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            std::ptr::null::<libc::c_void>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if ver > 0 { Some(ver as u32) } else { None }
}

fn open_path_fd(path: &Path) -> Option<(OwnedFd, bool)> {
    let is_dir = std::fs::metadata(path).ok()?.is_dir();
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd >= 0 {
        Some((unsafe { OwnedFd::from_raw_fd(fd) }, is_dir))
    } else {
        None
    }
}

fn build_seccomp_filter(block_cross_process_signals: bool) -> Option<Vec<SockFilter>> {
    struct ArchSyscalls {
        audit_arch: u32,
        socket: u32,
        ptrace: u32,
        vm_readv: u32,
        vm_writev: u32,
        kill: u32,
        rt_sigqueueinfo: u32,
        rt_tgsigqueueinfo: u32,
    }

    #[cfg(target_arch = "x86_64")]
    const ARCH_NR: Option<ArchSyscalls> = Some(ArchSyscalls {
        audit_arch: 0xC000_003E,
        socket: 41,
        ptrace: 101,
        vm_readv: 310,
        vm_writev: 311,
        kill: 62,
        rt_sigqueueinfo: 127,
        rt_tgsigqueueinfo: 297,
    });
    #[cfg(target_arch = "aarch64")]
    const ARCH_NR: Option<ArchSyscalls> = Some(ArchSyscalls {
        audit_arch: 0xC000_00B7,
        socket: 198,
        ptrace: 117,
        vm_readv: 270,
        vm_writev: 271,
        kill: 129,
        rt_sigqueueinfo: 128,
        rt_tgsigqueueinfo: 240,
    });
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    const ARCH_NR: Option<ArchSyscalls> = None;

    const SYS_PIDFD_SEND_SIGNAL: u32 = 424;
    const SYS_IO_URING_SETUP: u32 = 425;
    const SYS_IO_URING_ENTER: u32 = 426;
    const SYS_PIDFD_GETFD: u32 = 438;

    let nr = ARCH_NR?;
    let errno_eacces = SECCOMP_RET_ERRNO | (libc::EACCES as u32 & 0xFFFF);
    let errno_eperm = SECCOMP_RET_ERRNO | (libc::EPERM as u32 & 0xFFFF);

    let mut filter = vec![
        // Load arch (seccomp_data.arch at offset 4)
        bpf_stmt(BPF_LD_W_ABS, 4),
        // Verify arch, else kill
        bpf_jump(BPF_JMP_JEQ_K, nr.audit_arch, 1, 0),
        bpf_stmt(BPF_RET_K, SECCOMP_RET_KILL_THREAD),
        // Load syscall nr (seccomp_data.nr at offset 0)
        bpf_stmt(BPF_LD_W_ABS, 0),
    ];

    // On x86_64, reject x32 ABI syscalls (bit 0x4000_0000) so they cannot bypass nr checks.
    #[cfg(target_arch = "x86_64")]
    {
        filter.push(bpf_jump(BPF_JMP_JSET_K, 0x4000_0000, 0, 1));
        filter.push(bpf_stmt(BPF_RET_K, SECCOMP_RET_KILL_THREAD));
    }

    let mut blocked_syscalls = vec![
        nr.ptrace,
        nr.vm_readv,
        nr.vm_writev,
        SYS_IO_URING_SETUP,
        SYS_IO_URING_ENTER,
        SYS_PIDFD_GETFD,
    ];
    if block_cross_process_signals {
        blocked_syscalls.extend([
            nr.kill,
            SYS_PIDFD_SEND_SIGNAL,
            nr.rt_sigqueueinfo,
            nr.rt_tgsigqueueinfo,
        ]);
    }
    for blocked in blocked_syscalls {
        filter.push(bpf_jump(BPF_JMP_JEQ_K, blocked, 0, 1));
        filter.push(bpf_stmt(BPF_RET_K, errno_eperm));
    }

    filter.extend([
        // Allow only AF_UNIX for socket(); deny all other socket families with EACCES.
        bpf_jump(BPF_JMP_JEQ_K, nr.socket, 0, 3),
        // Load args[0] (socket domain at offset 16)
        bpf_stmt(BPF_LD_W_ABS, 16),
        // If AF_UNIX -> skip EACCES to ALLOW
        bpf_jump(BPF_JMP_JEQ_K, libc::AF_UNIX as u32, 1, 0),
        bpf_stmt(BPF_RET_K, errno_eacces),
        bpf_stmt(BPF_RET_K, SECCOMP_RET_ALLOW),
    ]);

    Some(filter)
}

fn add_landlock_rule(
    ruleset_fd: RawFd,
    parent_fd: RawFd,
    allowed_access: u64,
) -> std::io::Result<()> {
    let rule = LandlockPathBeneathAttr {
        allowed_access,
        parent_fd,
    };
    if unsafe {
        libc::syscall(
            SYS_LANDLOCK_ADD_RULE,
            ruleset_fd,
            LANDLOCK_RULE_PATH_BENEATH,
            &rule as *const LandlockPathBeneathAttr,
            0u32,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn collect_landlock_paths(policy: &SandboxPolicy) -> (Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>) {
    let mut ro = vec![
        PathBuf::from("/usr"),
        PathBuf::from("/lib"),
        PathBuf::from("/lib64"),
        PathBuf::from("/bin"),
        PathBuf::from("/sbin"),
        PathBuf::from("/etc/ld.so.cache"),
        PathBuf::from("/etc/ld.so.conf"),
        PathBuf::from("/etc/ld.so.conf.d"),
        PathBuf::from("/etc/localtime"),
        PathBuf::from("/etc/ssl"),
        policy.install_dir.clone(),
    ];
    if let Some(exe_parent) = policy.executable_path.parent() {
        ro.push(exe_parent.to_path_buf());
    }
    ro.extend(policy.extra_ro_dirs.iter().cloned());

    let mut rw = vec![
        policy.plugin_data_dir.clone(),
        PathBuf::from("/dev/null"),
        PathBuf::from("/dev/urandom"),
        PathBuf::from("/dev/zero"),
    ];

    let mut sock_dirs = vec![policy.runtime_dir.clone()];

    if matches!(
        policy.profile,
        SandboxProfile::OffscreenPane | SandboxProfile::UiSurface
    ) {
        ro.extend([
            PathBuf::from("/etc/fonts"),
            PathBuf::from("/var/cache/fontconfig"),
            PathBuf::from("/usr/share/fonts"),
            PathBuf::from("/sys/dev/char"),
            PathBuf::from("/sys/devices"),
            PathBuf::from("/etc/vulkan"),
            PathBuf::from("/usr/share/vulkan"),
            PathBuf::from("/etc/glvnd"),
            PathBuf::from("/usr/share/glvnd"),
            PathBuf::from("/proc/cpuinfo"),
        ]);
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            let home = PathBuf::from(home);
            ro.push(home.join(".config").join("fontconfig"));
            ro.push(home.join(".local").join("share").join("fonts"));
        }
        rw.extend([PathBuf::from("/dev/dri"), PathBuf::from("/dev/shm")]);
    }

    if policy.profile == SandboxProfile::UiSurface {
        ro.extend([
            PathBuf::from("/usr/share/icons"),
            PathBuf::from("/etc/machine-id"),
        ]);
        if let Some(xauth) = std::env::var_os("XAUTHORITY").filter(|x| !x.is_empty()) {
            ro.push(PathBuf::from(xauth));
        } else if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            ro.push(PathBuf::from(home).join(".Xauthority"));
        }
        rw.push(PathBuf::from("/tmp/.X11-unix"));
        if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR").filter(|x| !x.is_empty())
            && let Some(wayland) = std::env::var("WAYLAND_DISPLAY")
                .ok()
                .filter(|w| !w.is_empty() && !w.contains('/') && !w.contains(".."))
        {
            let sock = PathBuf::from(xdg).join(wayland);
            if sock.exists() {
                sock_dirs.push(sock);
            }
        }
    }

    (ro, rw, sock_dirs)
}

fn build_static_landlock_ruleset(abi: u32, policy: &SandboxPolicy) -> Result<(OwnedFd, u64)> {
    let mut scoped = 0u64;
    let mut attr_size = std::mem::size_of::<u64>();
    if abi >= 6 {
        scoped = LANDLOCK_SCOPE_SIGNAL;
        if matches!(
            policy.profile,
            SandboxProfile::Strict | SandboxProfile::OffscreenPane
        ) {
            scoped |= LANDLOCK_SCOPE_ABSTRACT_UNIX_SOCKET;
        }
        attr_size = std::mem::size_of::<LandlockRulesetAttr>();
    }

    let mut handled_fs = LANDLOCK_ACCESS_FS_EXECUTE
        | LANDLOCK_ACCESS_FS_WRITE_FILE
        | LANDLOCK_ACCESS_FS_READ_FILE
        | LANDLOCK_ACCESS_FS_READ_DIR
        | LANDLOCK_ACCESS_FS_REMOVE_DIR
        | LANDLOCK_ACCESS_FS_REMOVE_FILE
        | LANDLOCK_ACCESS_FS_MAKE_CHAR
        | LANDLOCK_ACCESS_FS_MAKE_DIR
        | LANDLOCK_ACCESS_FS_MAKE_REG
        | LANDLOCK_ACCESS_FS_MAKE_SOCK
        | LANDLOCK_ACCESS_FS_MAKE_FIFO
        | LANDLOCK_ACCESS_FS_MAKE_BLOCK
        | LANDLOCK_ACCESS_FS_MAKE_SYM;
    if abi >= 3 {
        handled_fs |= LANDLOCK_ACCESS_FS_TRUNCATE;
    }

    let ro_file_access = LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_FILE;
    let ro_dir_access = ro_file_access | LANDLOCK_ACCESS_FS_READ_DIR;
    let mut rw_file_access = ro_file_access | LANDLOCK_ACCESS_FS_WRITE_FILE;
    if abi >= 3 {
        rw_file_access |= LANDLOCK_ACCESS_FS_TRUNCATE;
    }
    let mut rw_dir_access = ro_dir_access
        | LANDLOCK_ACCESS_FS_WRITE_FILE
        | LANDLOCK_ACCESS_FS_REMOVE_DIR
        | LANDLOCK_ACCESS_FS_REMOVE_FILE
        | LANDLOCK_ACCESS_FS_MAKE_DIR
        | LANDLOCK_ACCESS_FS_MAKE_REG
        | LANDLOCK_ACCESS_FS_MAKE_SOCK
        | LANDLOCK_ACCESS_FS_MAKE_FIFO
        | LANDLOCK_ACCESS_FS_MAKE_SYM;
    if abi >= 3 {
        rw_dir_access |= LANDLOCK_ACCESS_FS_TRUNCATE;
    }
    let sock_file_access = LANDLOCK_ACCESS_FS_READ_FILE | LANDLOCK_ACCESS_FS_WRITE_FILE;
    let sock_dir_access = sock_file_access | LANDLOCK_ACCESS_FS_READ_DIR;

    let attr = LandlockRulesetAttr {
        handled_access_fs: handled_fs,
        handled_access_net: 0,
        scoped,
    };
    let raw_ruleset_fd = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            &attr as *const LandlockRulesetAttr,
            attr_size,
            0u32,
        )
    };
    if raw_ruleset_fd < 0 {
        return Err(std::io::Error::last_os_error()).context("creating Landlock ruleset");
    }
    let ruleset_fd = unsafe { OwnedFd::from_raw_fd(raw_ruleset_fd as RawFd) };
    let _ = unsafe { libc::fcntl(ruleset_fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };

    let (ro_paths, rw_paths, sock_paths) = collect_landlock_paths(policy);
    let ro_fds: Vec<(OwnedFd, bool)> = ro_paths.iter().filter_map(|p| open_path_fd(p)).collect();
    let rw_fds: Vec<(OwnedFd, bool)> = rw_paths.iter().filter_map(|p| open_path_fd(p)).collect();
    let sock_fds: Vec<(OwnedFd, bool)> =
        sock_paths.iter().filter_map(|p| open_path_fd(p)).collect();

    for (fd, is_dir) in &ro_fds {
        let allowed = if *is_dir {
            ro_dir_access
        } else {
            ro_file_access
        };
        add_landlock_rule(ruleset_fd.as_raw_fd(), fd.as_raw_fd(), allowed)
            .context("adding Landlock read-only rule")?;
    }
    for (fd, is_dir) in &sock_fds {
        let allowed = if *is_dir {
            sock_dir_access
        } else {
            sock_file_access
        };
        add_landlock_rule(ruleset_fd.as_raw_fd(), fd.as_raw_fd(), allowed)
            .context("adding Landlock socket rule")?;
    }
    for (fd, is_dir) in &rw_fds {
        let allowed = if *is_dir {
            rw_dir_access
        } else {
            rw_file_access
        };
        add_landlock_rule(ruleset_fd.as_raw_fd(), fd.as_raw_fd(), allowed)
            .context("adding Landlock read-write rule")?;
    }

    drop(ro_fds);
    drop(rw_fds);
    drop(sock_fds);

    Ok((ruleset_fd, ro_dir_access))
}

pub fn spawn(policy: &SandboxPolicy) -> Result<SandboxedChild> {
    let landlock_abi = probe_landlock_abi();
    let block_signals_via_seccomp = !landlock_abi.is_some_and(|abi| abi >= 6);
    let seccomp_filter = build_seccomp_filter(block_signals_via_seccomp);

    let (status, use_landlock, use_seccomp) = match (landlock_abi, seccomp_filter.as_ref()) {
        (Some(abi), Some(_)) => (
            SandboxStatus {
                mode: SandboxEnforceMode::Enforced,
                backend: "landlock+seccomp".to_owned(),
                detail: Some(format!("Landlock ABI v{abi} + seccomp-bpf")),
            },
            true,
            true,
        ),
        (None, Some(_)) => {
            if policy.fallback == SandboxFallback::FailClosed {
                bail!(
                    "Linux Landlock is unavailable on this kernel; refusing to spawn untrusted plugin '{}'",
                    policy.plugin_id
                );
            }
            (
                SandboxStatus {
                    mode: SandboxEnforceMode::Degraded,
                    backend: "seccomp-only".to_owned(),
                    detail: Some("Landlock unavailable; seccomp-bpf + env scrub active".to_owned()),
                },
                false,
                true,
            )
        }
        (Some(abi), None) => {
            if policy.fallback == SandboxFallback::FailClosed {
                bail!(
                    "Linux seccomp-bpf filter unavailable on this architecture for '{}'",
                    policy.plugin_id
                );
            }
            (
                SandboxStatus {
                    mode: SandboxEnforceMode::Degraded,
                    backend: "landlock-only".to_owned(),
                    detail: Some(format!("Landlock ABI v{abi} active; seccomp unsupported")),
                },
                true,
                false,
            )
        }
        (None, None) => {
            if policy.fallback == SandboxFallback::FailClosed {
                bail!(
                    "Linux Landlock and seccomp-bpf unavailable for '{}'",
                    policy.plugin_id
                );
            }
            (
                SandboxStatus {
                    mode: SandboxEnforceMode::Unsupported,
                    backend: "env-scrub-only".to_owned(),
                    detail: Some("Landlock and seccomp-bpf unavailable".to_owned()),
                },
                false,
                false,
            )
        }
    };

    let seccomp_vec = if use_seccomp { seccomp_filter } else { None };
    let spawn_once = || -> Result<std::process::Child> {
        let ruleset = if use_landlock {
            Some(build_static_landlock_ruleset(
                landlock_abi.unwrap_or(1),
                policy,
            )?)
        } else {
            None
        };
        let ruleset_args = ruleset
            .as_ref()
            .map(|(fd, ro_dir_access)| (fd.as_raw_fd(), *ro_dir_access));
        let seccomp_for_exec = seccomp_vec.clone();

        let mut cmd = Command::new(&policy.executable_path);
        cmd.args(&policy.args);
        configure_base_command(&mut cmd, policy);

        unsafe {
            cmd.pre_exec(move || {
                let _ = libc::setpgid(0, 0);
                // Mark any inherited non-CLOEXEC descriptors from parent as CLOEXEC before exec.
                let _ = libc::syscall(
                    436, /* SYS_close_range */
                    3usize,
                    usize::MAX,
                    4usize, /* CLOSE_RANGE_CLOEXEC */
                );
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }

                if let Some((ruleset_fd, ro_dir_access)) = ruleset_args {
                    // Open the child's own /proc/self after fork so the plugin cannot access the host's /proc/<pid>.
                    let proc_self_fd =
                        libc::open(c"/proc/self".as_ptr(), libc::O_PATH | libc::O_CLOEXEC);
                    if proc_self_fd >= 0 {
                        let res = add_landlock_rule(ruleset_fd, proc_self_fd, ro_dir_access);
                        libc::close(proc_self_fd);
                        if let Err(err) = res {
                            libc::close(ruleset_fd);
                            return Err(err);
                        }
                    }

                    if libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset_fd, 0u32) != 0 {
                        let err = std::io::Error::last_os_error();
                        libc::close(ruleset_fd);
                        return Err(err);
                    }
                    libc::close(ruleset_fd);
                }

                if let Some(ref filter) = seccomp_for_exec {
                    let prog = SockFprog {
                        len: filter.len() as u16,
                        filter: filter.as_ptr(),
                    };
                    if libc::prctl(
                        libc::PR_SET_SECCOMP,
                        2, // SECCOMP_MODE_FILTER
                        &prog as *const SockFprog,
                        0,
                        0,
                    ) != 0
                    {
                        return Err(std::io::Error::last_os_error());
                    }
                }

                Ok(())
            });
        }

        let child = cmd
            .spawn()
            .with_context(|| format!("spawning sandboxed plugin '{}'", policy.plugin_id))?;
        drop(ruleset);
        Ok(child)
    };

    let mut attempt = 0;
    let mut child = loop {
        match spawn_once() {
            Ok(child) => break child,
            Err(err)
                if err
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(crate::is_etxtbsy)
                    && attempt < crate::ETXTBSY_RETRY_DELAYS_MS.len() =>
            {
                std::thread::sleep(std::time::Duration::from_millis(
                    crate::ETXTBSY_RETRY_DELAYS_MS[attempt],
                ));
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    };
    let _stdin_keepalive = child.stdin.take();

    Ok(SandboxedChild {
        child,
        status,
        reaped: false,
        _stdin_keepalive,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collect_landlock_paths_omits_parent_proc_self() {
        let policy = SandboxPolicy {
            plugin_id: "corvid.linux-test".into(),
            executable_path: PathBuf::from("/usr/bin/true"),
            args: Vec::new(),
            current_dir: None,
            install_dir: PathBuf::from("/tmp/install"),
            plugin_data_dir: PathBuf::from("/tmp/data"),
            runtime_dir: PathBuf::from("/tmp/runtime"),
            extra_ro_dirs: Vec::new(),
            env: Vec::new(),
            profile: SandboxProfile::Strict,
            fallback: SandboxFallback::EnforceOrDegrade,
        };
        let (ro, _, _) = collect_landlock_paths(&policy);
        assert!(!ro.contains(&PathBuf::from("/proc/self")));
    }

    #[test]
    fn collect_landlock_paths_includes_xauthority_for_ui_surface() {
        let policy = SandboxPolicy {
            plugin_id: "corvid.linux-ui-test".into(),
            executable_path: PathBuf::from("/usr/bin/true"),
            args: Vec::new(),
            current_dir: None,
            install_dir: PathBuf::from("/tmp/install"),
            plugin_data_dir: PathBuf::from("/tmp/data"),
            runtime_dir: PathBuf::from("/tmp/runtime"),
            extra_ro_dirs: Vec::new(),
            env: Vec::new(),
            profile: SandboxProfile::UiSurface,
            fallback: SandboxFallback::EnforceOrDegrade,
        };
        let (ro, _, _) = collect_landlock_paths(&policy);
        if let Some(xauth) = std::env::var_os("XAUTHORITY").filter(|x| !x.is_empty()) {
            assert!(ro.contains(&PathBuf::from(xauth)));
        } else if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            assert!(ro.contains(&PathBuf::from(home).join(".Xauthority")));
        }
    }

    #[test]
    fn collect_landlock_paths_offscreen_pane_allows_fonts_and_shm_without_display() {
        let policy = SandboxPolicy {
            plugin_id: "corvid.linux-offscreen-test".into(),
            executable_path: PathBuf::from("/usr/bin/true"),
            args: Vec::new(),
            current_dir: None,
            install_dir: PathBuf::from("/tmp/install"),
            plugin_data_dir: PathBuf::from("/tmp/data"),
            runtime_dir: PathBuf::from("/tmp/runtime"),
            extra_ro_dirs: Vec::new(),
            env: Vec::new(),
            profile: SandboxProfile::OffscreenPane,
            fallback: SandboxFallback::EnforceOrDegrade,
        };
        let (ro, rw, sock_dirs) = collect_landlock_paths(&policy);
        assert!(ro.contains(&PathBuf::from("/usr/share/fonts")));
        assert!(ro.contains(&PathBuf::from("/etc/fonts")));
        assert!(rw.contains(&PathBuf::from("/dev/shm")));
        assert!(rw.contains(&PathBuf::from("/dev/dri")));
        assert!(!rw.contains(&PathBuf::from("/tmp/.X11-unix")));
        assert!(!ro.iter().any(|p| p.ends_with(".Xauthority")));
        assert_eq!(sock_dirs, vec![PathBuf::from("/tmp/runtime")]);
    }

    #[test]
    fn seccomp_filter_builds_for_both_signal_modes() {
        if cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
            let f1 = build_seccomp_filter(true).expect("seccomp filter");
            let f2 = build_seccomp_filter(false).expect("seccomp filter");
            assert!(f1.len() > f2.len());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn spawn_recovers_from_transient_etxtbsy_and_bounds_persistent_etxtbsy() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let install_dir = dir.path().join("install");
        let runtime_dir = dir.path().join("runtime");
        let data_dir = dir.path().join("data");
        for d in [&install_dir, &runtime_dir, &data_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        let script = install_dir.join("run.sh");
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();

        let policy = SandboxPolicy {
            plugin_id: "corvid.etxtbsy-test".into(),
            profile: SandboxProfile::Strict,
            fallback: SandboxFallback::EnforceOrDegrade,
            executable_path: script.clone(),
            args: Vec::new(),
            current_dir: Some(install_dir.clone()),
            install_dir,
            runtime_dir,
            plugin_data_dir: data_dir,
            extra_ro_dirs: Vec::new(),
            env: Vec::new(),
        };

        // Hold a writable FD for 25ms, then release it so retry succeeds.
        let writer = std::fs::OpenOptions::new()
            .write(true)
            .open(&script)
            .unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(25));
            drop(writer);
        });
        let mut child = spawn(&policy).expect("spawn should recover after writer drops");
        releaser.join().unwrap();
        let status = child.wait().unwrap();
        assert!(status.success());

        // Hold a writable FD past the retry budget and confirm bounded ETXTBSY failure.
        let _persistent_writer = std::fs::OpenOptions::new()
            .write(true)
            .open(&script)
            .unwrap();
        let err = match spawn(&policy) {
            Ok(_) => panic!("persistent writable FD should fail with ETXTBSY"),
            Err(err) => err,
        };
        assert!(
            err.downcast_ref::<std::io::Error>()
                .is_some_and(crate::is_etxtbsy),
            "expected ETXTBSY, got: {err:#}"
        );
    }
}
