use std::collections::{BTreeSet, HashMap};
use std::io;
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::path::{Path, PathBuf};

use compio::runtime::fd::PollFd;

use crate::discovery::resolve_entrypoint;
use crate::manifest::{MAX_MANIFEST_BYTES, MAX_PLUGINS, PluginManifest};
use crate::state::PluginStoreState;

fn nearest_existing_ancestor(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .find(|ancestor| ancestor.exists())
        .map(Path::to_path_buf)
}

fn collect_targets(
    bundled_dirs: &[PathBuf],
    user_dirs: &[PathBuf],
    state_dir: Option<&Path>,
) -> BTreeSet<PathBuf> {
    let mut targets = BTreeSet::new();
    if let Some(dir) = state_dir {
        if dir.exists() {
            targets.insert(dir.to_path_buf());
            let state_path = PluginStoreState::state_path(dir);
            if state_path.exists() {
                targets.insert(state_path);
            }
        } else if let Some(ancestor) = nearest_existing_ancestor(dir) {
            targets.insert(ancestor);
        }
    }

    let mut plugin_count = 0usize;
    for root in bundled_dirs.iter().chain(user_dirs.iter()) {
        if !root.exists() {
            if let Some(ancestor) = nearest_existing_ancestor(root) {
                targets.insert(ancestor);
            }
            continue;
        }
        targets.insert(root.to_path_buf());
        let Ok(read_dir) = std::fs::read_dir(root) else {
            continue;
        };
        let mut children: Vec<PathBuf> = read_dir
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| {
                std::fs::symlink_metadata(path)
                    .ok()
                    .is_some_and(|meta| !meta.file_type().is_symlink() && meta.file_type().is_dir())
            })
            .collect();
        children.sort();
        for child in children {
            if plugin_count >= MAX_PLUGINS {
                break;
            }
            plugin_count += 1;
            targets.insert(child.clone());
            let manifest_path = child.join("plugin.json");
            if let Ok(meta) = std::fs::symlink_metadata(&manifest_path)
                && !meta.file_type().is_symlink()
                && meta.file_type().is_file()
            {
                targets.insert(manifest_path.clone());
                if meta.len() <= MAX_MANIFEST_BYTES
                    && let Ok(bytes) = std::fs::read(&manifest_path)
                    && let Ok(manifest) = serde_json::from_slice::<PluginManifest>(&bytes)
                    && manifest.validate().is_ok()
                    && let Some(entrypoint) = resolve_entrypoint(&child, &manifest.entrypoint)
                    && entrypoint.exists()
                {
                    targets.insert(entrypoint);
                }
            }
        }
    }
    targets
}

#[cfg(target_os = "macos")]
pub(super) struct StoreWatcher {
    // Do not dup() kqueue fds on macOS; own the single fd directly inside PollFd.
    poll_fd: PollFd<OwnedFd>,
    watched: HashMap<PathBuf, OwnedFd>,
}

#[cfg(target_os = "macos")]
impl StoreWatcher {
    pub(super) fn new(
        bundled_dirs: &[PathBuf],
        user_dirs: &[PathBuf],
        state_dir: Option<&Path>,
    ) -> io::Result<Self> {
        let kq = nix::sys::event::Kqueue::new().map_err(io::Error::from)?;
        let poll_fd = PollFd::new(OwnedFd::from(kq))?;
        let mut watcher = Self {
            poll_fd,
            watched: HashMap::new(),
        };
        watcher.sync_targets(bundled_dirs, user_dirs, state_dir);
        Ok(watcher)
    }

    pub(super) fn sync_targets(
        &mut self,
        bundled_dirs: &[PathBuf],
        user_dirs: &[PathBuf],
        state_dir: Option<&Path>,
    ) {
        let desired = collect_targets(bundled_dirs, user_dirs, state_dir);
        // Dropping an OwnedFd automatically removes its EVFILT_VNODE registration.
        self.watched.retain(|path, _| desired.contains(path));
        for path in desired {
            if self.watched.contains_key(&path) {
                continue;
            }
            if let Ok(fd) = open_evtonly(&path)
                && register_vnode(self.poll_fd.as_raw_fd(), fd.as_raw_fd()).is_ok()
            {
                self.watched.insert(path, fd);
            }
        }
    }

    pub(super) async fn wait_change(&mut self) -> io::Result<()> {
        self.poll_fd.read_ready().await?;
        drain_kqueue(self.poll_fd.as_raw_fd());
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn open_evtonly(path: &Path) -> io::Result<OwnedFd> {
    use std::ffi::CString;
    use std::os::fd::FromRawFd as _;
    use std::os::unix::ffi::OsStrExt as _;

    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"))?;
    let raw =
        unsafe { nix::libc::open(c_path.as_ptr(), nix::libc::O_EVTONLY | nix::libc::O_CLOEXEC) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

#[cfg(target_os = "macos")]
fn register_vnode(kq_fd: i32, target_fd: i32) -> io::Result<()> {
    let change = nix::libc::kevent {
        ident: target_fd as usize,
        filter: nix::libc::EVFILT_VNODE,
        flags: nix::libc::EV_ADD | nix::libc::EV_CLEAR,
        fflags: nix::libc::NOTE_WRITE
            | nix::libc::NOTE_EXTEND
            | nix::libc::NOTE_ATTRIB
            | nix::libc::NOTE_DELETE
            | nix::libc::NOTE_RENAME,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    let rc =
        unsafe { nix::libc::kevent(kq_fd, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn drain_kqueue(kq_fd: i32) {
    let timeout = nix::libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let mut events = [nix::libc::kevent {
        ident: 0,
        filter: 0,
        flags: 0,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
    }; 32];
    loop {
        let count = unsafe {
            nix::libc::kevent(
                kq_fd,
                std::ptr::null(),
                0,
                events.as_mut_ptr(),
                events.len() as _,
                &timeout,
            )
        };
        if count <= 0 || (count as usize) < events.len() {
            break;
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) struct StoreWatcher {
    poll_fd: PollFd<OwnedFd>,
    watched: HashMap<PathBuf, i32>,
}

#[cfg(target_os = "linux")]
impl StoreWatcher {
    pub(super) fn new(
        bundled_dirs: &[PathBuf],
        user_dirs: &[PathBuf],
        state_dir: Option<&Path>,
    ) -> io::Result<Self> {
        use nix::sys::inotify::{InitFlags, Inotify};

        let inotify = Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC)
            .map_err(io::Error::from)?;
        let poll_fd = PollFd::new(OwnedFd::from(inotify))?;
        let mut watcher = Self {
            poll_fd,
            watched: HashMap::new(),
        };
        watcher.sync_targets(bundled_dirs, user_dirs, state_dir);
        Ok(watcher)
    }

    pub(super) fn sync_targets(
        &mut self,
        bundled_dirs: &[PathBuf],
        user_dirs: &[PathBuf],
        state_dir: Option<&Path>,
    ) {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt as _;

        let desired = collect_targets(bundled_dirs, user_dirs, state_dir);
        let raw_fd = self.poll_fd.as_raw_fd();
        self.watched.retain(|path, wd| {
            if desired.contains(path) {
                true
            } else {
                unsafe {
                    nix::libc::inotify_rm_watch(raw_fd, *wd);
                }
                false
            }
        });
        let mask = nix::libc::IN_CREATE
            | nix::libc::IN_DELETE
            | nix::libc::IN_DELETE_SELF
            | nix::libc::IN_MODIFY
            | nix::libc::IN_MOVED_FROM
            | nix::libc::IN_MOVED_TO
            | nix::libc::IN_MOVE_SELF
            | nix::libc::IN_ATTRIB
            | nix::libc::IN_CLOSE_WRITE;
        for path in desired {
            if self.watched.contains_key(&path) {
                continue;
            }
            if let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) {
                let wd = unsafe { nix::libc::inotify_add_watch(raw_fd, c_path.as_ptr(), mask) };
                if wd >= 0 {
                    self.watched.insert(path, wd);
                }
            }
        }
    }

    pub(super) async fn wait_change(&mut self) -> io::Result<()> {
        self.poll_fd.read_ready().await?;
        drain_inotify(self.poll_fd.as_raw_fd());
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn drain_inotify(raw_fd: i32) {
    let mut buf = [0u8; 4096];
    loop {
        let count = unsafe { nix::libc::read(raw_fd, buf.as_mut_ptr().cast(), buf.len()) };
        if count > 0 {
            continue;
        }
        if count < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
        }
        break;
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn store_watcher_signals_on_create_modify_and_stays_silent_when_idle() {
        let runtime = compio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let plugins_dir = dir.path().join("plugins");
            let state_dir = dir.path().join("state");
            std::fs::create_dir_all(&plugins_dir).unwrap();
            std::fs::create_dir_all(&state_dir).unwrap();

            let mut watcher =
                StoreWatcher::new(&[], std::slice::from_ref(&plugins_dir), Some(&state_dir))
                    .unwrap();

            // Must remain silent when nothing changes.
            assert!(
                compio::time::timeout(Duration::from_millis(120), watcher.wait_change())
                    .await
                    .is_err()
            );

            // Creating a plugin subdirectory and manifest must wake the watcher promptly.
            let plugin_dir = plugins_dir.join("sample");
            let manifest = plugin_dir.join("plugin.json");
            let writer_dir = plugin_dir.clone();
            let writer_manifest = manifest.clone();
            let writer = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                std::fs::create_dir_all(&writer_dir).unwrap();
                std::fs::write(&writer_manifest, r#"{"schema_version":1}"#).unwrap();
            });
            let start = Instant::now();
            compio::time::timeout(Duration::from_secs(2), watcher.wait_change())
                .await
                .expect("create event timed out")
                .expect("create watch failed");
            writer.join().unwrap();
            assert!(start.elapsed() < Duration::from_millis(500));

            // After sync_targets, modifying plugin.json inside the new subdir must wake too.
            watcher.sync_targets(&[], std::slice::from_ref(&plugins_dir), Some(&state_dir));
            let writer_manifest = manifest.clone();
            let modifier = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                std::fs::write(&writer_manifest, r#"{"schema_version":1,"name":"updated"}"#)
                    .unwrap();
            });
            let start = Instant::now();
            compio::time::timeout(Duration::from_secs(2), watcher.wait_change())
                .await
                .expect("modify event timed out")
                .expect("modify watch failed");
            modifier.join().unwrap();
            assert!(start.elapsed() < Duration::from_millis(500));
        });
    }
}
