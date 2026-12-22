use std::fs::{File, Metadata};
use std::io::{self, Read, Write};
#[cfg(all(feature = "compio", target_os = "linux"))]
use std::os::fd::AsRawFd;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
#[cfg(feature = "compio")]
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use nix::errno::Errno;
use nix::fcntl::{Flock, FlockArg, OFlag, openat};
use nix::sys::stat::{Mode, mkdirat};
use nix::unistd::geteuid;

const DIRECTORY_FLAGS: OFlag = OFlag::O_RDONLY
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC);
#[cfg(target_os = "linux")]
const TRAVERSE_DIRECTORY_FLAGS: OFlag = OFlag::O_PATH
    .union(OFlag::O_DIRECTORY)
    .union(OFlag::O_NOFOLLOW)
    .union(OFlag::O_CLOEXEC);
#[cfg(not(target_os = "linux"))]
const TRAVERSE_DIRECTORY_FLAGS: OFlag = DIRECTORY_FLAGS;
#[cfg(feature = "compio")]
const SOCKET_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// Best-effort path lookup for local launch/upgrade clients. This PID-only
/// query is not process-identity or ownership evidence; the daemon uses bound
/// observation handles and verifies birth/executable identity separately.
pub fn process_image_path(pid: u32) -> io::Result<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("/proc/{pid}/exe"))
    }
    #[cfg(target_os = "macos")]
    {
        crate::macos::process_path(pid)
    }
}

#[cfg(target_os = "macos")]
fn validate_socket_path(path: &Path) -> Result<()> {
    std::os::unix::net::SocketAddr::from_pathname(path).context("invalid Unix socket path")?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SocketRole {
    Client,
    Control,
    Upgrade,
    TerminalHost,
    Hub,
    Extension,
}

#[cfg(feature = "compio")]
impl SocketRole {
    fn name(self) -> &'static str {
        match self {
            Self::Client => "client.sock",
            Self::Control => "control.sock",
            Self::Upgrade => "upgrade.sock",
            Self::TerminalHost => "pty.sock",
            Self::Hub => "hub.sock",
            Self::Extension => "extension.sock",
        }
    }
}

pub struct RuntimeDir {
    path: PathBuf,
    directory: File,
    uid: u32,
}

impl RuntimeDir {
    pub fn open(path: &Path) -> Result<Self> {
        Self::validate(path, Create::None)
    }

    pub fn create(path: &Path) -> Result<Self> {
        Self::validate(path, Create::Final)
    }

    pub fn create_all(path: &Path) -> Result<Self> {
        Self::validate(path, Create::Parents)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn validate(path: &Path, create: Create) -> Result<Self> {
        let uid = geteuid().as_raw();
        let directory = open_runtime_path(path, uid, create)?;
        Ok(Self {
            path: path.to_owned(),
            directory,
            uid,
        })
    }

    pub fn lock_instance(&self) -> Result<Instance<'_>> {
        Ok(Instance {
            runtime: self,
            _lock: self.lock_file("daemon.lock")?,
        })
    }

    pub fn lock_startup(&self) -> Result<Flock<File>> {
        self.lock_file("startup.lock")
    }

    pub fn lock_storage(&self) -> Result<Flock<File>> {
        self.lock_file("state.lock")
    }

    pub fn read_private_file(&self, name: &str, max_bytes: u64) -> Result<Option<Vec<u8>>> {
        let Some((file, metadata)) = self.open_private_file_for_read(name)? else {
            return Ok(None);
        };
        ensure!(metadata.len() <= max_bytes, "{name} exceeds its size limit");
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
        let Some((file, metadata)) = self.open_private_file_for_read(name)? else {
            return Ok(None);
        };
        let total_len = metadata.len();
        let mut bytes = Vec::new();
        file.take(max_bytes).read_to_end(&mut bytes)?;
        Ok(Some((bytes, total_len)))
    }

    pub fn remove_private_file(&self, name: &str) -> Result<bool> {
        validate_private_file_name(name)?;
        match rustix::fs::unlinkat(&self.directory, name, rustix::fs::AtFlags::empty()) {
            Ok(()) => Ok(true),
            Err(rustix::io::Errno::NOENT) => Ok(false),
            Err(error) => Err(error).with_context(|| format!("removing {name}")),
        }
    }

    pub fn list_private_file_names(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&self.path)
            .with_context(|| format!("listing {}", self.path.display()))?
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
            if name.starts_with(".corvid-") || validate_private_file_name(&name).is_err() {
                continue;
            }
            names.push(name);
        }
        Ok(names)
    }

    fn open_private_file_for_read(&self, name: &str) -> Result<Option<(File, Metadata)>> {
        let _ = self.private_file_path(name)?;
        let fd = match openat(
            &self.directory,
            name,
            OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::ENOENT) => return Ok(None),
            Err(error) => return Err(error).with_context(|| format!("opening {name}")),
        };
        let file = File::from(fd);
        let metadata = file.metadata()?;
        self.check_private_file(name, &metadata)?;
        #[cfg(target_os = "macos")]
        macos_acl::check_private(file.as_fd(), name)?;
        Ok(Some((file, metadata)))
    }

    pub fn replace_private_file(&self, name: &str, bytes: &[u8]) -> Result<()> {
        validate_private_file_name(name)?;
        match openat(
            &self.directory,
            name,
            OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => {
                let existing = File::from(fd);
                let metadata = existing.metadata()?;
                self.check_private_file(name, &metadata)?;
                #[cfg(target_os = "macos")]
                macos_acl::check_private(existing.as_fd(), name)?;
            }
            Err(Errno::ENOENT) => {}
            Err(error) => return Err(error).with_context(|| format!("examining {name}")),
        }

        let temp_name = format!(".corvid-{}.tmp", uuid::Uuid::new_v4().simple());
        struct TempUnlinkGuard<'a> {
            dir: BorrowedFd<'a>,
            name: &'a str,
            armed: bool,
        }
        impl Drop for TempUnlinkGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    let _ = rustix::fs::unlinkat(self.dir, self.name, rustix::fs::AtFlags::empty());
                }
            }
        }

        let temp_fd = rustix::fs::openat(
            &self.directory,
            &temp_name,
            rustix::fs::OFlags::WRONLY
                | rustix::fs::OFlags::CREATE
                | rustix::fs::OFlags::EXCL
                | rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        )
        .with_context(|| format!("creating temporary file for {name}"))?;
        let mut guard = TempUnlinkGuard {
            dir: self.directory.as_fd(),
            name: &temp_name,
            armed: true,
        };
        let mut file = File::from(temp_fd);
        rustix::fs::fchmod(&file, rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR)
            .with_context(|| format!("protecting temporary file for {name}"))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        rustix::fs::renameat(&self.directory, &temp_name, &self.directory, name)
            .with_context(|| format!("publishing {name}"))?;
        guard.armed = false;
        self.directory.sync_all()?;
        Ok(())
    }

    fn private_file_path(&self, name: &str) -> Result<PathBuf> {
        validate_private_file_name(name)?;
        Ok(self.path.join(name))
    }

    fn check_private_file(&self, name: &str, metadata: &Metadata) -> Result<()> {
        ensure!(
            metadata.is_file() && metadata.uid() == self.uid && metadata.mode() & 0o777 == 0o600,
            "{name} must be a private regular file owned by this UID"
        );
        Ok(())
    }

    fn lock_file(&self, name: &str) -> Result<Flock<File>> {
        let fd = openat(
            &self.directory,
            name,
            OFlag::O_RDWR
                | OFlag::O_CREAT
                | OFlag::O_NOFOLLOW
                | OFlag::O_CLOEXEC
                | OFlag::O_NONBLOCK,
            Mode::from_bits_truncate(0o600),
        )
        .context("opening Corvid lock")?;
        let file = File::from(fd);
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file()
                && metadata.uid() == self.uid
                && metadata.mode() & 0o777 == 0o600
                && metadata.nlink() == 1,
            "unsafe Corvid lock"
        );
        #[cfg(target_os = "macos")]
        macos_acl::check_private(file.as_fd(), name)?;

        Flock::lock(file, FlockArg::LockExclusiveNonblock)
            .map_err(|(_, error)| error)
            .with_context(|| format!("acquiring {name}"))
    }

    #[cfg(feature = "compio")]
    pub async fn connect(&self, role: SocketRole) -> Result<compio::net::UnixStream> {
        self.connect_compio(role).await
    }

    #[cfg(feature = "compio")]
    pub async fn connect_compio(&self, role: SocketRole) -> Result<compio::net::UnixStream> {
        let path = self.checked_socket_path(role)?;
        let stream = compio::time::timeout(
            SOCKET_PROBE_TIMEOUT,
            compio::net::UnixStream::connect(&path),
        )
        .await
        .context("connecting to daemon socket timed out")?
        .context("connecting to daemon socket")?;
        authenticate(&stream, self.uid)?;
        Ok(stream)
    }

    #[cfg(feature = "compio")]
    fn checked_socket_path(&self, role: SocketRole) -> Result<PathBuf> {
        let path = self.socket_path(role)?;
        let stat = rustix::fs::statat(
            &self.directory,
            role.name(),
            rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(io::Error::from)
        .context("opening daemon socket")?;
        check_socket_stat(&stat, self.uid)?;
        #[cfg(target_os = "macos")]
        {
            let dir_stat =
                rustix::fs::fstat(&self.directory).context("checking runtime directory")?;
            let path_stat = rustix::fs::stat(&self.path).context("checking runtime path")?;
            ensure!(
                stat_identity(&path_stat) == stat_identity(&dir_stat),
                "runtime directory changed on disk"
            );
        }
        Ok(path)
    }

    #[cfg(feature = "compio")]
    fn socket_path(&self, role: SocketRole) -> Result<PathBuf> {
        #[cfg(target_os = "linux")]
        {
            Ok(PathBuf::from(format!(
                "/proc/self/fd/{}/{}",
                self.directory.as_raw_fd(),
                role.name()
            )))
        }
        #[cfg(target_os = "macos")]
        {
            let path = self.path.join(role.name());
            validate_socket_path(&path)?;
            Ok(path)
        }
    }
}

/// Obtain the kernel-authenticated process ID, never a client-provided label.
pub fn peer_pid(stream: &impl AsFd) -> io::Result<u32> {
    use nix::sys::socket::{getsockopt, sockopt};

    #[cfg(target_os = "linux")]
    let pid = getsockopt(stream, sockopt::PeerCredentials)?.pid();
    #[cfg(target_os = "macos")]
    let pid = getsockopt(stream, sockopt::LocalPeerPid)?;
    u32::try_from(pid)
        .ok()
        .filter(|pid| *pid != 0)
        .ok_or_else(|| io::Error::other("invalid peer PID"))
}

impl AsFd for RuntimeDir {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.directory.as_fd()
    }
}

#[derive(Clone, Copy)]
enum Create {
    None,
    Final,
    Parents,
}

fn open_runtime_path(path: &Path, uid: u32, create: Create) -> Result<File> {
    let mut components = path.components().peekable();
    ensure!(
        matches!(components.next(), Some(Component::RootDir)) && components.peek().is_some(),
        "runtime directory must be an absolute path below the root"
    );

    let root_fd = nix::fcntl::open("/", TRAVERSE_DIRECTORY_FLAGS, Mode::empty())
        .context("opening root directory")?;
    let mut parent = File::from(root_fd);
    let mut current = PathBuf::from("/");
    check_parent(&current, &parent.metadata()?, uid)?;
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            bail!("runtime directory cannot contain parent traversal");
        };
        current.push(name);
        let is_final = components.peek().is_none();
        let may_create =
            matches!(create, Create::Parents) || (is_final && matches!(create, Create::Final));
        let flags = if is_final {
            DIRECTORY_FLAGS
        } else {
            TRAVERSE_DIRECTORY_FLAGS
        };
        parent = open_component(&parent, name, may_create, flags)?;
        let metadata = parent.metadata()?;
        if is_final {
            ensure!(
                metadata.uid() == uid && metadata.mode() & 0o777 == 0o700,
                "runtime directory '{}' must belong to this UID and have mode 0700 (uid {}, mode {:04o})",
                current.display(),
                metadata.uid(),
                metadata.mode() & 0o7777
            );
            #[cfg(target_os = "macos")]
            macos_acl::check_private(parent.as_fd(), "runtime directory")?;
        } else {
            check_parent(&current, &metadata, uid)?;
            #[cfg(target_os = "macos")]
            macos_acl::check_parent(parent.as_fd())?;
        }
    }
    Ok(parent)
}

#[cfg(any(test, target_os = "linux"))]
pub(crate) fn is_safe_runtime_candidate(path: &Path) -> bool {
    let mut components = path.components().peekable();
    if !matches!(components.next(), Some(Component::RootDir)) || components.peek().is_none() {
        return false;
    }

    let uid = geteuid().as_raw();
    let Ok(root_fd) = nix::fcntl::open("/", TRAVERSE_DIRECTORY_FLAGS, Mode::empty()) else {
        return false;
    };
    let mut parent = File::from(root_fd);
    let mut current = PathBuf::from("/");
    let Ok(mut parent_meta) = parent.metadata() else {
        return false;
    };
    if check_parent(&current, &parent_meta, uid).is_err() {
        return false;
    }

    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return false;
        };
        current.push(name);
        let is_final = components.peek().is_none();
        if is_final {
            return match openat(&parent, name, DIRECTORY_FLAGS, Mode::empty()) {
                Ok(fd) => File::from(fd)
                    .metadata()
                    .is_ok_and(|meta| meta.uid() == uid && meta.mode() & 0o777 == 0o700),
                Err(Errno::ENOENT) => {
                    uid == 0 || (parent_meta.uid() == uid && parent_meta.mode() & 0o300 == 0o300)
                }
                Err(_) => false,
            };
        }

        let Ok(next_fd) = openat(&parent, name, TRAVERSE_DIRECTORY_FLAGS, Mode::empty()) else {
            return false;
        };
        let next = File::from(next_fd);
        let Ok(next_meta) = next.metadata() else {
            return false;
        };
        if check_parent(&current, &next_meta, uid).is_err() {
            return false;
        }
        parent = next;
        parent_meta = next_meta;
    }

    false
}

fn open_component(
    parent: &File,
    name: &std::ffi::OsStr,
    create: bool,
    flags: OFlag,
) -> Result<File> {
    let fd = match openat(parent, name, flags, Mode::empty()) {
        Err(Errno::ENOENT) if create => {
            match mkdirat(parent, name, Mode::from_bits_truncate(0o700)) {
                Ok(()) | Err(Errno::EEXIST) => {}
                Err(error) => return Err(error).context("creating private directory"),
            }
            openat(parent, name, flags, Mode::empty())
        }
        result => result,
    }
    .context("opening private path without following symlinks")?;
    Ok(File::from(fd))
}

fn check_parent(path: &Path, metadata: &Metadata, uid: u32) -> Result<()> {
    ensure!(
        (metadata.uid() == 0 || metadata.uid() == uid) && metadata.mode() & 0o022 == 0,
        "runtime parent '{}' has an unsafe owner or writable permissions (uid {}, mode {:04o})",
        path.display(),
        metadata.uid(),
        metadata.mode() & 0o7777
    );
    Ok(())
}

fn validate_private_file_name(name: &str) -> Result<()> {
    let mut components = Path::new(name).components();
    ensure!(
        matches!(components.next(), Some(Component::Normal(c)) if c == name)
            && components.next().is_none(),
        "invalid private file name"
    );
    Ok(())
}

#[cfg(feature = "compio")]
fn check_socket_stat(stat: &rustix::fs::Stat, uid: u32) -> Result<()> {
    let file_type = rustix::fs::FileType::from_raw_mode(stat.st_mode);
    let mode = rustix::fs::Mode::from_raw_mode(stat.st_mode).bits() & 0o777;
    ensure!(
        file_type == rustix::fs::FileType::Socket && stat.st_uid == uid && mode == 0o600,
        "daemon socket must be owned by this UID and have mode 0600"
    );
    Ok(())
}

#[cfg(feature = "compio")]
fn authenticate(stream: &impl AsFd, uid: u32) -> Result<()> {
    #[cfg(target_os = "linux")]
    let peer_uid = nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials)
        .context("reading Unix peer credentials")?
        .uid();
    #[cfg(target_os = "macos")]
    let peer_uid = nix::unistd::getpeereid(stream)
        .context("reading Unix peer credentials")?
        .0
        .as_raw();
    ensure!(peer_uid == uid, "unauthorized Unix peer UID");
    Ok(())
}

pub struct Instance<'a> {
    runtime: &'a RuntimeDir,
    _lock: Flock<File>,
}

impl Instance<'_> {
    #[cfg(feature = "compio")]
    pub async fn bind(&self, role: SocketRole) -> Result<CompioBoundSocket<'_>> {
        self.bind_compio(role).await
    }

    #[cfg(feature = "compio")]
    pub async fn bind_compio(&self, role: SocketRole) -> Result<CompioBoundSocket<'_>> {
        let (listener, name, device, inode) = self.runtime.bind_compio_raw(role).await?;
        Ok(SocketListener {
            instance: self,
            listener,
            name,
            device,
            inode,
        })
    }
}

#[cfg(feature = "compio")]
pub(crate) struct OwnedCompioSocket {
    // Field drop order is significant: unlink the socket while `_lock` and
    // `runtime.directory` are still open.
    listener: compio::net::UnixListener,
    name: &'static str,
    device: u64,
    inode: u64,
    _lock: Flock<File>,
    runtime: RuntimeDir,
}

#[cfg(feature = "compio")]
impl OwnedCompioSocket {
    pub(crate) async fn bind(dir: &Path, role: SocketRole) -> Result<Self> {
        let runtime = RuntimeDir::create_all(dir)?;
        let lock = runtime.lock_file("daemon.lock")?;
        let (listener, name, device, inode) = runtime.bind_compio_raw(role).await?;
        Ok(Self {
            listener,
            name,
            device,
            inode,
            _lock: lock,
            runtime,
        })
    }

    pub(crate) async fn accept(&self) -> Result<Option<compio::net::UnixStream>> {
        let (stream, _) = self
            .listener
            .accept()
            .await
            .context("accepting Unix peer")?;
        if authenticate(&stream, self.runtime.uid).is_err() {
            return Ok(None);
        }
        Ok(Some(stream))
    }
}

#[cfg(feature = "compio")]
impl Drop for OwnedCompioSocket {
    fn drop(&mut self) {
        let _ = unlink_if_same(
            self.runtime.directory.as_fd(),
            self.name,
            self.device,
            self.inode,
        );
    }
}

#[cfg(feature = "compio")]
impl RuntimeDir {
    async fn bind_compio_raw(
        &self,
        role: SocketRole,
    ) -> Result<(compio::net::UnixListener, &'static str, u64, u64)> {
        let socket_path = self.socket_path(role)?;
        remove_stale(self.directory.as_fd(), role.name(), self.uid, async {
            compio::time::timeout(SOCKET_PROBE_TIMEOUT, async {
                loop {
                    // A pending completion-based accept can keep a socket alive
                    // briefly after its previous daemon exits. Only remove it
                    // once the kernel confirms it no longer takes connections.
                    match compio::net::UnixStream::connect(&socket_path).await {
                        Ok(stream) => drop(stream),
                        Err(error) => return Err::<(), _>(error),
                    }
                    compio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .map_err(|_| ())
        })
        .await?;

        // Publish only after setting the socket mode. The staged pathname is
        // shorter than every public name so it also fits on macOS.
        let (staging_name, staging_fd) = create_staging_dir(self.directory.as_fd())?;
        struct StagingGuard<'a> {
            parent: BorrowedFd<'a>,
            name: &'a str,
            dir_fd: File,
        }
        impl Drop for StagingGuard<'_> {
            fn drop(&mut self) {
                let _ = rustix::fs::unlinkat(&self.dir_fd, "s", rustix::fs::AtFlags::empty());
                let _ =
                    rustix::fs::unlinkat(self.parent, self.name, rustix::fs::AtFlags::REMOVEDIR);
            }
        }
        let staging = StagingGuard {
            parent: self.directory.as_fd(),
            name: &staging_name,
            dir_fd: staging_fd,
        };

        #[cfg(target_os = "linux")]
        let staged_bind_path =
            PathBuf::from(format!("/proc/self/fd/{}/s", staging.dir_fd.as_raw_fd()));
        #[cfg(target_os = "macos")]
        let staged_bind_path = self.path.join(&staging_name).join("s");

        let listener = compio::net::UnixListener::bind(&staged_bind_path)
            .await
            .context("binding daemon socket")?;
        rustix::fs::chmodat(
            &staging.dir_fd,
            "s",
            rustix::fs::Mode::from_raw_mode(0o600),
            rustix::fs::AtFlags::empty(),
        )
        .context("protecting daemon socket")?;
        let stat = rustix::fs::statat(&staging.dir_fd, "s", rustix::fs::AtFlags::SYMLINK_NOFOLLOW)
            .context("reading bound socket identity")?;
        rustix::fs::renameat_with(
            &staging.dir_fd,
            "s",
            &self.directory,
            role.name(),
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .context("publishing daemon socket")?;
        let (device, inode) = stat_identity(&stat);
        Ok((listener, role.name(), device, inode))
    }
}

#[cfg(feature = "compio")]
fn create_staging_dir(parent: BorrowedFd<'_>) -> Result<(String, File)> {
    for _ in 0..8 {
        let bytes = uuid::Uuid::new_v4();
        let b = bytes.as_bytes();
        let name = format!(".{:02x}{:02x}", b[0], b[1]);
        match rustix::fs::mkdirat(parent, &name, rustix::fs::Mode::from_raw_mode(0o700)) {
            Ok(()) => {
                let fd = openat(parent, name.as_str(), DIRECTORY_FLAGS, Mode::empty())
                    .context("opening staged socket directory")?;
                return Ok((name, File::from(fd)));
            }
            Err(rustix::io::Errno::EXIST) => continue,
            Err(error) => return Err(error).context("creating staged socket directory"),
        }
    }
    bail!("could not allocate staged socket directory")
}

#[cfg(feature = "compio")]
async fn remove_stale<S>(
    dir: BorrowedFd<'_>,
    name: &str,
    uid: u32,
    connect: impl Future<Output = std::result::Result<io::Result<S>, ()>>,
) -> Result<()> {
    let stat = match rustix::fs::statat(dir, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(rustix::io::Errno::NOENT) => return Ok(()),
        Err(error) => {
            return Err(io::Error::from(error)).context("examining existing socket path");
        }
    };
    check_socket_stat(&stat, uid)?;

    match connect.await {
        Ok(Err(error)) if error.kind() == io::ErrorKind::ConnectionRefused => {
            let (device, inode) = stat_identity(&stat);
            unlink_if_same(dir, name, device, inode)?;
            Ok(())
        }
        Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        _ => bail!("socket may belong to a live daemon"),
    }
}

#[allow(clippy::unnecessary_cast)]
fn stat_identity(stat: &rustix::fs::Stat) -> (u64, u64) {
    (stat.st_dev as u64, stat.st_ino as u64)
}

fn unlink_if_same(dir: BorrowedFd<'_>, name: &str, device: u64, inode: u64) -> io::Result<()> {
    match rustix::fs::statat(dir, name, rustix::fs::AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat)
            if rustix::fs::FileType::from_raw_mode(stat.st_mode)
                == rustix::fs::FileType::Socket
                && stat_identity(&stat) == (device, inode) =>
        {
            rustix::fs::unlinkat(dir, name, rustix::fs::AtFlags::empty()).map_err(io::Error::from)
        }
        Ok(_) => Err(io::Error::other("socket path identity changed")),
        Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(error) => Err(io::Error::from(error)),
    }
}

pub struct SocketListener<'a, L> {
    instance: &'a Instance<'a>,
    listener: L,
    name: &'static str,
    device: u64,
    inode: u64,
}

#[cfg(feature = "compio")]
pub type CompioBoundSocket<'a> = SocketListener<'a, compio::net::UnixListener>;

#[cfg(feature = "compio")]
impl CompioBoundSocket<'_> {
    /// A rejected peer yields `None`. Listener errors remain separate.
    pub async fn accept(&self) -> Result<Option<compio::net::UnixStream>> {
        let (stream, _) = self
            .listener
            .accept()
            .await
            .context("accepting Unix peer")?;
        if authenticate(&stream, self.instance.runtime.uid).is_err() {
            return Ok(None);
        }
        Ok(Some(stream))
    }
}

impl<L> Drop for SocketListener<'_, L> {
    fn drop(&mut self) {
        let _ = unlink_if_same(
            self.instance.runtime.directory.as_fd(),
            self.name,
            self.device,
            self.inode,
        );
    }
}

#[cfg(target_os = "macos")]
mod macos_acl {
    use std::ffi::{c_int, c_void};
    use std::io;
    use std::os::fd::{AsRawFd, BorrowedFd};

    use anyhow::{Context, Result, bail};
    use nix::errno::Errno;

    type AclT = *mut c_void;
    type AclEntryT = *mut c_void;
    type AclPermsetT = *mut c_void;
    type AclTagT = u32;
    type AclTypeT = u32;
    type AclPermT = u32;

    const ACL_TYPE_EXTENDED: AclTypeT = 0x0000_0100;
    const ACL_FIRST_ENTRY: c_int = 0;
    const ACL_NEXT_ENTRY: c_int = -1;
    const ACL_EXTENDED_ALLOW: AclTagT = 1;
    const ACL_EXTENDED_DENY: AclTagT = 2;

    // macOS <sys/acl.h> write/modify permissions that let another account alter
    // directory contents, metadata, or ACLs on an ancestor directory.
    const WRITE_PERMS: &[AclPermT] = &[
        1 << 2,  // ACL_WRITE_DATA / ACL_ADD_FILE
        1 << 4,  // ACL_APPEND_DATA / ACL_ADD_SUBDIRECTORY
        1 << 7,  // ACL_DELETE
        1 << 9,  // ACL_DELETE_CHILD
        1 << 10, // ACL_WRITE_ATTRIBUTES
        1 << 12, // ACL_WRITE_EXTATTRIBUTES
        1 << 14, // ACL_WRITE_SECURITY
        1 << 15, // ACL_CHANGE_OWNER
    ];

    unsafe extern "C" {
        fn acl_get_fd_np(fd: c_int, acl_type: AclTypeT) -> AclT;
        fn acl_get_entry(acl: AclT, entry_id: c_int, entry_p: *mut AclEntryT) -> c_int;
        fn acl_get_tag_type(entry_d: AclEntryT, tag_type_p: *mut AclTagT) -> c_int;
        fn acl_get_permset(entry_d: AclEntryT, permset_p: *mut AclPermsetT) -> c_int;
        fn acl_get_perm_np(permset_d: AclPermsetT, perm: AclPermT) -> c_int;
        fn acl_free(obj_p: *mut c_void) -> c_int;
    }

    struct AclGuard(AclT);

    impl Drop for AclGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was returned by `acl_get_fd_np` or `acl_get_link_np`.
                unsafe {
                    acl_free(self.0);
                }
            }
        }
    }

    pub(super) fn check_private(fd: BorrowedFd<'_>, context: &str) -> Result<()> {
        let Some(acl) = fetch_fd_acl(fd, context)? else {
            return Ok(());
        };
        inspect_entries(acl.0, false, context)
    }

    pub(super) fn check_parent(fd: BorrowedFd<'_>) -> Result<()> {
        let Some(acl) = fetch_fd_acl(fd, "runtime parent")? else {
            return Ok(());
        };
        inspect_entries(acl.0, true, "runtime parent")
    }

    fn fetch_fd_acl(fd: BorrowedFd<'_>, context: &str) -> Result<Option<AclGuard>> {
        // SAFETY: `fd` is a valid open file descriptor and `ACL_TYPE_EXTENDED` is valid on macOS.
        let raw = unsafe { acl_get_fd_np(fd.as_raw_fd(), ACL_TYPE_EXTENDED) };
        wrap_acl(raw, context)
    }

    fn wrap_acl(raw: AclT, context: &str) -> Result<Option<AclGuard>> {
        if raw.is_null() {
            let error = io::Error::last_os_error();
            if matches!(
                error.raw_os_error(),
                Some(code)
                    if code == Errno::ENOENT as i32
                        || code == Errno::ENOTSUP as i32
                        || code == Errno::EOPNOTSUPP as i32
            ) {
                return Ok(None);
            }
            return Err(error).with_context(|| format!("reading macOS ACL for {context}"));
        }
        Ok(Some(AclGuard(raw)))
    }

    fn inspect_entries(acl: AclT, allow_read_only: bool, context: &str) -> Result<()> {
        let mut entry: AclEntryT = std::ptr::null_mut();
        let mut which = ACL_FIRST_ENTRY;
        loop {
            // SAFETY: `acl` is a live `acl_t` owned by `AclGuard` and `entry` is writable.
            let status = unsafe { acl_get_entry(acl, which, &mut entry) };
            which = ACL_NEXT_ENTRY;
            if status == -1 {
                break;
            }
            if status != 0 {
                return Err(io::Error::last_os_error())
                    .with_context(|| format!("iterating macOS ACL for {context}"));
            }
            let mut tag: AclTagT = 0;
            // SAFETY: `entry` was populated by `acl_get_entry`.
            if unsafe { acl_get_tag_type(entry, &mut tag) } != 0 {
                return Err(io::Error::last_os_error())
                    .with_context(|| format!("reading macOS ACL tag for {context}"));
            }
            match tag {
                ACL_EXTENDED_DENY => continue,
                ACL_EXTENDED_ALLOW if allow_read_only => {
                    let mut permset: AclPermsetT = std::ptr::null_mut();
                    // SAFETY: `entry` is a valid extended ACL entry and `permset` is writable.
                    if unsafe { acl_get_permset(entry, &mut permset) } != 0 {
                        return Err(io::Error::last_os_error())
                            .with_context(|| format!("reading macOS ACL permset for {context}"));
                    }
                    for &perm in WRITE_PERMS {
                        // SAFETY: `permset` was populated by `acl_get_permset`.
                        if unsafe { acl_get_perm_np(permset, perm) } == 1 {
                            bail!("{context} has an extended macOS ACL granting write access");
                        }
                    }
                }
                ACL_EXTENDED_ALLOW => {
                    bail!("{context} has an extended macOS ACL granting additional access");
                }
                _ => {
                    bail!("{context} has an unrecognized extended macOS ACL");
                }
            }
        }
        Ok(())
    }
}
