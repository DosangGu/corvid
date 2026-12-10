use std::io::{IoSlice, IoSliceMut, Read, Write};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use corvid_protocol::RENDER_LIMIT;
use nix::fcntl::{FcntlArg, FdFlag, fcntl};
use nix::sys::socket::{ControlMessage, ControlMessageOwned, MsgFlags, recvmsg, sendmsg};

const MAX_FDS: usize = 3;

pub(super) fn set_stream_timeout(stream: &UnixStream, timeout: Duration) -> Result<()> {
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    Ok(())
}

pub(super) fn send_message_with_fds(
    mut stream: &UnixStream,
    payload: &[u8],
    fds: &[RawFd],
) -> Result<()> {
    ensure!(
        payload.len() <= RENDER_LIMIT,
        "handoff payload exceeds limit"
    );
    ensure!(fds.len() <= MAX_FDS, "too many handoff file descriptors");

    let header = (payload.len() as u32).to_be_bytes();
    let iov = [IoSlice::new(&header)];
    let sent = if fds.is_empty() {
        sendmsg::<()>(stream.as_raw_fd(), &iov, &[], MsgFlags::empty(), None)?
    } else {
        let cmsg = [ControlMessage::ScmRights(fds)];
        sendmsg::<()>(stream.as_raw_fd(), &iov, &cmsg, MsgFlags::empty(), None)?
    };
    ensure!(sent > 0, "failed to send handoff message header");
    if sent < header.len() {
        stream.write_all(&header[sent..])?;
    }
    if !payload.is_empty() {
        stream.write_all(payload)?;
    }
    stream.flush()?;
    Ok(())
}

pub(super) fn recv_message_with_fds(mut stream: &UnixStream) -> Result<(Vec<u8>, Vec<OwnedFd>)> {
    let mut header = [0u8; 4];
    let mut cmsg_buf = nix::cmsg_space!([RawFd; MAX_FDS]);
    let mut received = 0usize;
    let mut fds = Vec::new();

    #[cfg(target_os = "linux")]
    let flags = MsgFlags::MSG_CMSG_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = MsgFlags::empty();

    while received < header.len() {
        let mut iov = [IoSliceMut::new(&mut header[received..])];
        let msg = recvmsg::<()>(stream.as_raw_fd(), &mut iov, Some(&mut cmsg_buf), flags)?;
        if let Ok(cmsgs) = msg.cmsgs() {
            for cmsg in cmsgs {
                if let ControlMessageOwned::ScmRights(raw_fds) = cmsg {
                    for raw_fd in raw_fds {
                        // SAFETY: Kernel transferred ownership of `raw_fd` via SCM_RIGHTS.
                        let owned = unsafe { OwnedFd::from_raw_fd(raw_fd) };
                        let _ = fcntl(&owned, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC));
                        fds.push(owned);
                    }
                }
            }
        }
        if msg.flags.contains(MsgFlags::MSG_CTRUNC) {
            fds.clear();
            bail!("handoff control message truncated");
        }
        if msg.bytes == 0 {
            bail!("handoff peer closed before header");
        }
        received += msg.bytes;
    }

    let len = u32::from_be_bytes(header) as usize;
    ensure!(len <= RENDER_LIMIT, "handoff payload exceeds limit");
    let mut payload = vec![0u8; len];
    stream
        .read_exact(&mut payload)
        .context("reading handoff payload")?;
    Ok((payload, fds))
}

pub(super) fn clear_cloexec(fd: BorrowedFd<'_>) -> Result<()> {
    let flags = FdFlag::from_bits_retain(fcntl(fd, FcntlArg::F_GETFD)?);
    fcntl(fd, FcntlArg::F_SETFD(flags & !FdFlag::FD_CLOEXEC))?;
    Ok(())
}
