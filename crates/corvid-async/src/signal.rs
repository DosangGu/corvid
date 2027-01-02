//! Process-global, async-signal-safe Unix signal hub backed by self-pipes.
//!
//! Each supported signal uses a lazily installed `sigaction` handler that
//! only saves `errno`, writes one byte to a non-blocking `FD_CLOEXEC` pipe,
//! and restores `errno`. A single background waiter thread drains the pipes
//! via `poll(-1)` and broadcasts generation updates to async subscribers.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use event_listener::Event;

/// Unix signals supported by the process-global self-pipe hub.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnixSignal {
    Int,
    Term,
    Hup,
    Winch,
    Chld,
}

impl UnixSignal {
    const COUNT: usize = 5;

    const fn index(self) -> usize {
        match self {
            Self::Int => 0,
            Self::Term => 1,
            Self::Hup => 2,
            Self::Winch => 3,
            Self::Chld => 4,
        }
    }

    const fn raw(self) -> libc::c_int {
        match self {
            Self::Int => libc::SIGINT,
            Self::Term => libc::SIGTERM,
            Self::Hup => libc::SIGHUP,
            Self::Winch => libc::SIGWINCH,
            Self::Chld => libc::SIGCHLD,
        }
    }

    const fn from_raw(sig: libc::c_int) -> Option<Self> {
        match sig {
            libc::SIGINT => Some(Self::Int),
            libc::SIGTERM => Some(Self::Term),
            libc::SIGHUP => Some(Self::Hup),
            libc::SIGWINCH => Some(Self::Winch),
            libc::SIGCHLD => Some(Self::Chld),
            _ => None,
        }
    }

    const fn sa_flags(self) -> libc::c_int {
        libc::SA_RESTART
            | match self {
                Self::Chld => libc::SA_NOCLDSTOP,
                Self::Int | Self::Term | Self::Hup | Self::Winch => 0,
            }
    }
}

static WRITE_FDS: [AtomicI32; UnixSignal::COUNT] =
    [const { AtomicI32::new(-1) }; UnixSignal::COUNT];

#[cfg(any(target_os = "linux", target_os = "android"))]
unsafe fn errno_ptr() -> *mut libc::c_int {
    unsafe { libc::__errno_location() }
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
unsafe fn errno_ptr() -> *mut libc::c_int {
    unsafe { libc::__error() }
}

// SAFETY: Only performs async-signal-safe operations (saving/restoring errno,
// relaxed atomic load, and non-blocking 1-byte write). Never allocates, locks,
// or calls into std::thread::current().
extern "C" fn handle_signal(sig: libc::c_int) {
    let Some(signal) = UnixSignal::from_raw(sig) else {
        return;
    };
    let fd = WRITE_FDS[signal.index()].load(Ordering::Relaxed);
    if fd < 0 {
        return;
    }

    let errno = unsafe { errno_ptr() };
    let saved_errno = unsafe { *errno };
    let byte = 1_u8;
    let _ = unsafe { libc::write(fd, (&raw const byte).cast(), 1) };
    unsafe { *errno = saved_errno };
}

struct SignalSlot {
    installed: Mutex<bool>,
    generation: AtomicU64,
    event: Event,
}

impl SignalSlot {
    fn new() -> Self {
        Self {
            installed: Mutex::new(false),
            generation: AtomicU64::new(0),
            event: Event::new(),
        }
    }
}

struct SignalRegistry {
    slots: [SignalSlot; UnixSignal::COUNT],
    // Kept open for the lifetime of the process so WRITE_FDS never refers to
    // a closed or reused descriptor.
    _write_fds: [OwnedFd; UnixSignal::COUNT],
}

fn set_cloexec_and_nonblock(fd: &OwnedFd) -> io::Result<()> {
    let raw = fd.as_raw_fd();
    if unsafe { libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let flags = unsafe { libc::fcntl(raw, libc::F_GETFL) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(raw, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn create_self_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    set_cloexec_and_nonblock(&read_fd)?;
    set_cloexec_and_nonblock(&write_fd)?;
    Ok((read_fd, write_fd))
}

fn drain_pipe(fd: &OwnedFd) {
    let raw = fd.as_raw_fd();
    let mut buf = [0_u8; 64];
    loop {
        let count = unsafe { libc::read(raw, buf.as_mut_ptr().cast(), buf.len()) };
        if count > 0 {
            continue;
        }
        if count < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
            continue;
        }
        break;
    }
}

fn run_signal_waiter(registry: Arc<SignalRegistry>, read_fds: [OwnedFd; UnixSignal::COUNT]) {
    let mut poll_fds: [libc::pollfd; UnixSignal::COUNT] =
        std::array::from_fn(|index| libc::pollfd {
            fd: read_fds[index].as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
    loop {
        for pfd in &mut poll_fds {
            pfd.revents = 0;
        }
        let ready =
            unsafe { libc::poll(poll_fds.as_mut_ptr(), poll_fds.len() as libc::nfds_t, -1) };
        if ready < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        for (index, pfd) in poll_fds.iter().enumerate() {
            if pfd.revents & libc::POLLIN != 0 {
                drain_pipe(&read_fds[index]);
                let slot = &registry.slots[index];
                slot.generation.fetch_add(1, Ordering::Release);
                slot.event.notify(usize::MAX);
            }
        }
    }
}

fn registry() -> io::Result<Arc<SignalRegistry>> {
    static INIT: Mutex<Option<Arc<SignalRegistry>>> = Mutex::new(None);
    let mut guard = INIT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(existing) = guard.as_ref() {
        return Ok(Arc::clone(existing));
    }

    let mut read_vec = Vec::with_capacity(UnixSignal::COUNT);
    let mut write_vec = Vec::with_capacity(UnixSignal::COUNT);
    for _ in 0..UnixSignal::COUNT {
        let (read_fd, write_fd) = create_self_pipe()?;
        read_vec.push(read_fd);
        write_vec.push(write_fd);
    }
    let read_fds: [OwnedFd; UnixSignal::COUNT] = read_vec
        .try_into()
        .unwrap_or_else(|_| unreachable!("created COUNT read descriptors"));
    let write_fds: [OwnedFd; UnixSignal::COUNT] = write_vec
        .try_into()
        .unwrap_or_else(|_| unreachable!("created COUNT write descriptors"));
    for (index, write_fd) in write_fds.iter().enumerate() {
        WRITE_FDS[index].store(write_fd.as_raw_fd(), Ordering::Release);
    }

    let registry = Arc::new(SignalRegistry {
        slots: std::array::from_fn(|_| SignalSlot::new()),
        _write_fds: write_fds,
    });
    let waiter_registry = Arc::clone(&registry);
    let spawn_result = std::thread::Builder::new()
        .name("corvid-unix-signals".into())
        .spawn(move || run_signal_waiter(waiter_registry, read_fds));
    if let Err(error) = spawn_result {
        for fd in &WRITE_FDS {
            fd.store(-1, Ordering::Release);
        }
        return Err(error);
    }

    *guard = Some(Arc::clone(&registry));
    Ok(registry)
}

/// A cancel-safe, `Send + Sync` subscriber to a Unix signal.
///
/// Signals delivered between calls to [`Self::recv`] are coalesced into the
/// slot's generation counter so callers never miss an edge between loop ticks.
pub struct UnixSignalStream {
    registry: Arc<SignalRegistry>,
    signal: UnixSignal,
    seen: u64,
}

impl UnixSignalStream {
    pub async fn recv(&mut self) {
        let slot = &self.registry.slots[self.signal.index()];
        loop {
            let current = slot.generation.load(Ordering::Acquire);
            if current != self.seen {
                self.seen = current;
                return;
            }
            let listener = slot.event.listen();
            let current = slot.generation.load(Ordering::Acquire);
            if current != self.seen {
                self.seen = current;
                return;
            }
            listener.await;
        }
    }
}

pub fn subscribe(sig: UnixSignal) -> io::Result<UnixSignalStream> {
    let registry = registry()?;
    let slot = &registry.slots[sig.index()];
    let mut installed = slot
        .installed
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !*installed {
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = handle_signal as *const () as libc::sighandler_t;
        unsafe { libc::sigemptyset(&raw mut action.sa_mask) };
        action.sa_flags = sig.sa_flags();
        if unsafe { libc::sigaction(sig.raw(), &raw const action, std::ptr::null_mut()) } == -1 {
            return Err(io::Error::last_os_error());
        }
        *installed = true;
    }
    let seen = slot.generation.load(Ordering::Acquire);
    drop(installed);
    Ok(UnixSignalStream {
        registry,
        signal: sig,
        seen,
    })
}

pub async fn signal(sig: UnixSignal) -> io::Result<()> {
    subscribe(sig)?.recv().await;
    Ok(())
}

pub async fn ctrl_c() -> io::Result<()> {
    signal(UnixSignal::Int).await
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::time::Duration;

    use super::*;

    static WINCH_TEST_LOCK: std::sync::LazyLock<crate::Mutex<()>> =
        std::sync::LazyLock::new(|| crate::Mutex::new(()));

    #[compio::test]
    async fn multiple_subscribers_all_wake_on_single_signal() {
        let _guard = WINCH_TEST_LOCK.lock().await;
        let mut first = subscribe(UnixSignal::Winch).unwrap();
        let mut second = subscribe(UnixSignal::Winch).unwrap();
        assert!(
            compio::time::timeout(Duration::from_millis(50), first.recv())
                .await
                .is_err()
        );
        unsafe {
            assert_eq!(libc::raise(libc::SIGWINCH), 0);
        }
        compio::time::timeout(Duration::from_secs(2), async {
            crate::join!(first.recv(), second.recv());
        })
        .await
        .expect("both subscribers should wake on a single SIGWINCH");
    }

    #[compio::test]
    async fn latches_signal_raised_between_recvs() {
        let _guard = WINCH_TEST_LOCK.lock().await;
        let mut stream = subscribe(UnixSignal::Winch).unwrap();
        unsafe {
            assert_eq!(libc::raise(libc::SIGWINCH), 0);
        }
        // Yield briefly so the waiter thread drains the pipe before recv() starts.
        crate::time::sleep(Duration::from_millis(20)).await;
        compio::time::timeout(Duration::from_secs(2), stream.recv())
            .await
            .expect("latched SIGWINCH should wake recv immediately");
    }

    #[compio::test]
    async fn sigchld_during_concurrent_thread_spawn_does_not_abort() {
        let mut sigchld = subscribe(UnixSignal::Chld).unwrap();
        let spawner = std::thread::spawn(|| {
            for _ in 0..100 {
                let child = Command::new("/bin/sh")
                    .args(["-c", "exit 0"])
                    .spawn()
                    .unwrap();
                let worker = std::thread::spawn(|| {});
                worker.join().unwrap();
                let mut child = child;
                let _ = child.wait();
            }
        });
        compio::time::timeout(Duration::from_secs(5), sigchld.recv())
            .await
            .expect("SIGCHLD subscriber should wake");
        spawner.join().unwrap();
    }
}
