#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod paths;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod subprocess;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod unix;
#[cfg(windows)]
pub mod windows;

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod local {
    use std::io;
    use std::path::Path;

    use anyhow::{Context, Result};
    use compio::io::util::Splittable;
    use compio::io::{AsyncRead, AsyncWrite};

    use crate::wire::envelope::Body;
    use crate::{
        COMMAND_TIMEOUT, CompioFrameReader, CompioFrameWriter, FrameError, FrameRole, PeerRole,
        ProtocolFault, Session, accept_hello_with_compatibility,
    };

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub type LocalServerStream = compio::net::UnixStream;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub type LocalClientStream = compio::net::UnixStream;

    #[cfg(windows)]
    pub type LocalServerStream = compio::runtime::fd::AsyncFd<std::os::windows::io::OwnedHandle>;
    #[cfg(windows)]
    pub type LocalClientStream = compio::fs::named_pipe::NamedPipeClient;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum LocalRole {
        Client,
        Control,
        Upgrade,
        TerminalHost,
        Hub,
        Extension,
        WasmHost,
    }

    impl LocalRole {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        fn into_unix(self) -> crate::unix::SocketRole {
            match self {
                Self::Client => crate::unix::SocketRole::Client,
                Self::Control => crate::unix::SocketRole::Control,
                Self::Upgrade => crate::unix::SocketRole::Upgrade,
                Self::TerminalHost => crate::unix::SocketRole::TerminalHost,
                Self::Hub => crate::unix::SocketRole::Hub,
                Self::Extension => crate::unix::SocketRole::Extension,
                Self::WasmHost => crate::unix::SocketRole::WasmHost,
            }
        }

        #[cfg(windows)]
        fn into_windows(self) -> crate::windows::DaemonPipe {
            match self {
                Self::Client => crate::windows::DaemonPipe::Client,
                Self::Control => crate::windows::DaemonPipe::Control,
                Self::Upgrade => crate::windows::DaemonPipe::Upgrade,
                Self::TerminalHost => crate::windows::DaemonPipe::TerminalHost,
                Self::Hub => crate::windows::DaemonPipe::Hub,
                Self::Extension => crate::windows::DaemonPipe::Extension,
                Self::WasmHost => crate::windows::DaemonPipe::WasmHost,
            }
        }
    }

    pub fn ensure_runtime_dir(dir: &Path) -> Result<()> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            crate::unix::RuntimeDir::create_all(dir)?;
            Ok(())
        }
        #[cfg(windows)]
        {
            crate::windows::StateDirectory::create_all(dir)?;
            Ok(())
        }
    }

    #[cfg(windows)]
    const LOCAL_BIND_RETRY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);
    #[cfg(windows)]
    const LOCAL_BIND_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_millis(25);

    #[cfg(windows)]
    fn is_retryable_os_error(error: &anyhow::Error, code: u32) -> bool {
        error.chain().any(|cause| {
            cause
                .downcast_ref::<io::Error>()
                .and_then(io::Error::raw_os_error)
                == Some(code as i32)
        })
    }

    #[cfg(windows)]
    async fn bind_windows_runtime(
        dir: &Path,
        role: LocalRole,
        timeout: std::time::Duration,
    ) -> Result<LocalListener> {
        use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};

        let runtime = crate::windows::StateDirectory::create_all(dir)?;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let lock = match runtime.lock_instance() {
                Ok(lock) => lock,
                Err(error)
                    if is_retryable_os_error(&error, ERROR_SHARING_VIOLATION)
                        && std::time::Instant::now() < deadline =>
                {
                    compio::time::sleep(LOCAL_BIND_RETRY_INTERVAL).await;
                    continue;
                }
                Err(error) => return Err(error),
            };
            match role
                .into_windows()
                .bind_compio_with_timeout(&runtime, std::time::Duration::from_secs(2))
            {
                Ok(listener) => {
                    return Ok(LocalListener {
                        inner: corvid_async::Mutex::new(listener),
                        _lock: Some(lock),
                        _runtime: Some(runtime),
                    });
                }
                Err(error)
                    if is_retryable_os_error(&error, ERROR_ACCESS_DENIED)
                        && std::time::Instant::now() < deadline =>
                {
                    drop(lock);
                    compio::time::sleep(LOCAL_BIND_RETRY_INTERVAL).await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    pub struct LocalListener {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        inner: crate::unix::OwnedCompioSocket,
        #[cfg(windows)]
        inner: corvid_async::Mutex<crate::windows::CompioPipeListener>,
        #[cfg(windows)]
        _lock: Option<std::fs::File>,
        #[cfg(windows)]
        _runtime: Option<crate::windows::StateDirectory>,
    }

    impl LocalListener {
        pub async fn bind_runtime(dir: &Path, role: LocalRole) -> Result<Self> {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                Ok(Self {
                    inner: crate::unix::OwnedCompioSocket::bind(dir, role.into_unix()).await?,
                })
            }
            #[cfg(windows)]
            {
                bind_windows_runtime(dir, role, LOCAL_BIND_RETRY_TIMEOUT).await
            }
        }

        pub async fn accept(&self) -> Result<LocalServerStream> {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                loop {
                    if let Some(stream) = self.inner.accept().await? {
                        return Ok(stream);
                    }
                }
            }
            #[cfg(windows)]
            {
                let mut listener = self.inner.lock().await;
                listener.accept().await
            }
        }
    }

    pub async fn connect_runtime(dir: &Path, role: LocalRole) -> Result<LocalClientStream> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            crate::unix::RuntimeDir::open(dir)?
                .connect_compio(role.into_unix())
                .await
        }
        #[cfg(windows)]
        {
            role.into_windows().connect_compio(dir).await
        }
    }

    pub fn server_peer_pid(stream: &LocalServerStream) -> io::Result<u32> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            crate::unix::peer_pid(stream)
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId;

            let mut pid = 0u32;
            if unsafe { GetNamedPipeClientProcessId(stream.as_raw_handle(), &mut pid) } == 0 {
                return Err(io::Error::last_os_error());
            }
            (pid != 0)
                .then_some(pid)
                .ok_or_else(|| io::Error::other("invalid peer PID"))
        }
    }

    pub fn client_peer_pid(stream: &LocalClientStream) -> io::Result<u32> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            crate::unix::peer_pid(stream)
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;

            let mut pid = 0u32;
            if unsafe { GetNamedPipeServerProcessId(stream.as_raw_handle(), &mut pid) } == 0 {
                return Err(io::Error::last_os_error());
            }
            (pid != 0)
                .then_some(pid)
                .ok_or_else(|| io::Error::other("invalid peer PID"))
        }
    }

    pub struct AcceptedSession<R, W> {
        pub session: Session,
        pub reader: CompioFrameReader<R>,
        pub writer: CompioFrameWriter<W>,
    }

    pub struct AcceptOptions<'a> {
        pub role: PeerRole,
        pub host_id: &'a str,
        pub server_epoch: &'a str,
        pub capabilities: &'a [&'a str],
        pub daemon_version: Option<&'a str>,
        pub min_compatible_client_version: Option<&'a str>,
        pub expected_controller_id: Option<&'a str>,
    }

    impl<'a> AcceptOptions<'a> {
        pub fn new(
            role: PeerRole,
            host_id: &'a str,
            server_epoch: &'a str,
            capabilities: &'a [&'a str],
        ) -> Self {
            Self {
                role,
                host_id,
                server_epoch,
                capabilities,
                daemon_version: None,
                min_compatible_client_version: None,
                expected_controller_id: None,
            }
        }
    }

    pub fn server_frame_roles(role: PeerRole) -> (FrameRole, FrameRole) {
        match role {
            PeerRole::Tui => (FrameRole::StructuredOnly, FrameRole::TuiOutput),
            PeerRole::Control | PeerRole::Upgrade | PeerRole::Hub | PeerRole::Extension => {
                (FrameRole::StructuredOnly, FrameRole::StructuredOnly)
            }
        }
    }

    pub fn client_frame_roles(role: PeerRole) -> (FrameRole, FrameRole) {
        let (server_in, server_out) = server_frame_roles(role);
        (server_out, server_in)
    }

    pub async fn accept_session<S>(
        stream: S,
        options: AcceptOptions<'_>,
    ) -> Result<AcceptedSession<S::ReadHalf, S::WriteHalf>>
    where
        S: Splittable,
        S::ReadHalf: AsyncRead,
        S::WriteHalf: AsyncWrite,
    {
        let (read_half, write_half) = stream.split();
        let (input_role, output_role) = server_frame_roles(options.role);

        compio::time::timeout(COMMAND_TIMEOUT, async {
            let mut writer = CompioFrameWriter::start(write_half, output_role)
                .await
                .context("writing framing preamble")?;
            let mut reader = match CompioFrameReader::start(read_half, input_role).await {
                Ok(reader) => reader,
                Err(FrameError::ProtocolMismatch) => {
                    return Err(ProtocolFault::unsupported_framing().into());
                }
                Err(error) => return Err(error.into()),
            };
            let first = reader
                .next_envelope()
                .await
                .context("reading hello")?
                .context("peer disconnected before hello")?;
            let safe_request_id = first
                .request_id
                .as_deref()
                .filter(|id| !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control))
                .map(str::to_owned);
            let accepted = accept_hello_with_compatibility(
                &first,
                options.role,
                options.host_id,
                options.server_epoch,
                options.capabilities,
                options.daemon_version,
                options.min_compatible_client_version,
            );

            let (session, reply) = match accepted {
                Ok((session, reply)) => {
                    if let Some(expected_controller) = options.expected_controller_id
                        && session.controller_id.as_deref() != Some(expected_controller)
                    {
                        let fault = ProtocolFault::new("InvalidMessage", "controller mismatch");
                        let _ =
                            writer
                                .envelope(&session.envelope(
                                    safe_request_id,
                                    Body::Error(fault.clone().into_wire()),
                                ))
                                .await;
                        return Err(fault.into());
                    }
                    (session, reply)
                }
                Err(fault) => {
                    let mut reply = crate::wire::Envelope {
                        protocol_major: crate::PROTOCOL_MAJOR,
                        protocol_minor: crate::PROTOCOL_MINOR,
                        request_id: safe_request_id,
                        host_id: Some(options.host_id.to_owned()),
                        server_epoch: Some(options.server_epoch.to_owned()),
                        body: Some(Body::Error(fault.clone().into_wire())),
                        ..Default::default()
                    };
                    if reply.host_id.as_deref().is_some_and(str::is_empty) {
                        reply.host_id = None;
                    }
                    if reply.server_epoch.as_deref().is_some_and(str::is_empty) {
                        reply.server_epoch = None;
                    }
                    let _ = writer.envelope(&reply).await;
                    return Err(fault.into());
                }
            };

            writer
                .envelope(&reply)
                .await
                .context("writing hello result")?;

            Ok(AcceptedSession {
                session,
                reader,
                writer,
            })
        })
        .await
        .context("accepting local session timed out")?
    }
}
