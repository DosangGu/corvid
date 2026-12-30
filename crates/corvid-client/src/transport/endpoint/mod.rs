#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use corvid_protocol::wire::envelope::Body;
use corvid_protocol::{COMMAND_TIMEOUT, Frame, PeerRole, ProtocolFault, Session};
use uuid::Uuid;

use crate::transport::time::timeout;

mod bootstrap;
pub(crate) mod native;
mod process;
mod tui;
pub(crate) use tui::TuiConnection;
pub(crate) mod wire;
use wire::Wire;
mod wsl;
pub use bootstrap::{DaemonInstallation, HostPlatform};
pub use wsl::WslDistribution;

const RELAY_SETUP_TIMEOUT: Duration = Duration::from_secs(10);
const DIAGNOSTIC_TIMEOUT: Duration = Duration::from_millis(250);
const MAX_DIAGNOSTIC: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlEndpoint {
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    Local(PathBuf),
    Ssh(SshAlias),
    Wsl(WslDistribution),
}

#[derive(Clone, Debug)]
pub enum RemoteHost {
    Ssh(SshAlias),
    Wsl(WslDistribution),
}

impl RemoteHost {
    pub fn name(&self) -> &str {
        match self {
            Self::Ssh(alias) => alias.as_str(),
            Self::Wsl(distribution) => distribution.as_str(),
        }
    }

    pub fn endpoint(self) -> ControlEndpoint {
        match self {
            Self::Ssh(alias) => ControlEndpoint::Ssh(alias),
            Self::Wsl(distribution) => ControlEndpoint::Wsl(distribution),
        }
    }

    fn remote_command(&self, remote: &str) -> Result<Command> {
        match self {
            Self::Ssh(alias) => alias.remote_command(remote),
            Self::Wsl(distribution) => distribution.remote_command(remote),
        }
    }

    pub async fn interactive(&self, capabilities: Vec<String>) -> Result<InteractiveConnection> {
        self.clone().endpoint().interactive(capabilities).await
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SshAlias {
    name: String,
    desktop_daemon: Option<(HostPlatform, DaemonInstallation)>,
}

impl SshAlias {
    pub fn new(value: String) -> Result<Self> {
        ensure!(
            !value.is_empty()
                && value.len() <= 253
                && !value.starts_with('-')
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')),
            "invalid SSH alias"
        );
        Ok(Self {
            name: value,
            desktop_daemon: None,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.name
    }

    pub fn with_daemon(mut self, platform: HostPlatform, daemon: DaemonInstallation) -> Self {
        self.desktop_daemon = Some((platform, daemon));
        self
    }

    pub fn daemon(&self) -> Option<(HostPlatform, DaemonInstallation)> {
        self.desktop_daemon
    }

    fn command(&self, role: PeerRole) -> Result<Command> {
        let arguments = match role {
            PeerRole::Control => "control --stdio",
            PeerRole::Tui => "terminal-relay",
            _ => unreachable!("SSH only exposes the two daemon client roles"),
        };
        let remote = match self.desktop_daemon {
            Some((platform, daemon)) => bootstrap::daemon_command(platform, daemon, arguments),
            None => format!("corvid {arguments}"),
        };
        self.remote_command(&remote)
    }

    async fn connect_control(
        &self,
        capability: &str,
        controller: &str,
    ) -> Result<ControlConnection> {
        let command = self.command(PeerRole::Control)?;
        ControlConnection::relay(command, capability, controller).await
    }

    fn remote_command(&self, remote: &str) -> Result<Command> {
        let mut command = ssh_command()?;
        command.args([
            "-T",
            "-oBatchMode=yes",
            "-oStrictHostKeyChecking=yes",
            "-oConnectTimeout=10",
            "-oConnectionAttempts=1",
            "-oServerAliveInterval=5",
            "-oServerAliveCountMax=3",
            "-oForwardAgent=no",
            "-oForwardX11=no",
            "-oClearAllForwardings=yes",
            "-oControlMaster=no",
            "-oControlPath=none",
            "-oForkAfterAuthentication=no",
            "-oStdinNull=no",
            "-oPermitLocalCommand=no",
            "-oRemoteCommand=none",
            self.as_str(),
            remote,
        ]);
        // OpenSSH can forward locale variables from its process environment.
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        Ok(command)
    }

    pub async fn interactive(&self, capabilities: Vec<String>) -> Result<InteractiveConnection> {
        InteractiveConnection::relay(self.command(PeerRole::Tui)?, capabilities).await
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn ssh_command() -> Result<Command> {
    Ok(Command::new("ssh"))
}

#[cfg(windows)]
fn ssh_command() -> Result<Command> {
    let mut command = Command::new(system_openssh()?);
    command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    Ok(command)
}

#[cfg(windows)]
pub fn check_system_openssh() -> Result<()> {
    ensure!(
        system_openssh()?.metadata()?.is_file(),
        "system OpenSSH is unavailable"
    );
    Ok(())
}

#[cfg(windows)]
fn system_openssh() -> Result<PathBuf> {
    Ok(corvid_protocol::windows::system_directory()?.join(r"OpenSSH\ssh.exe"))
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) async fn local_wire(
    path: &Path,
    peer: PeerRole,
    capabilities: Vec<String>,
    controller: Option<String>,
) -> Result<Wire> {
    native::connect(path, peer, capabilities, controller)
        .await
        .map(Wire::from_native)
}

pub(crate) struct ControlConnection {
    pub(crate) wire: Wire,
}

impl ControlConnection {
    async fn relay(command: Command, capability: &str, controller: &str) -> Result<Self> {
        let capabilities = vec![capability.to_owned()];
        let controller = Some(controller.to_owned());
        let wire = native::relay(command, PeerRole::Control, capabilities, controller)
            .await
            .map(Wire::from_native)?;
        Ok(Self { wire })
    }
}

pub struct InteractiveConnection(TuiConnection);

impl InteractiveConnection {
    fn new(wire: Wire) -> Self {
        Self(TuiConnection::from_wire(wire))
    }

    async fn relay(command: Command, capabilities: Vec<String>) -> Result<Self> {
        let wire = native::relay(command, PeerRole::Tui, capabilities, None)
            .await
            .map(Wire::from_native)?;
        Ok(Self::new(wire))
    }

    pub fn session(&self) -> &Session {
        self.0.session()
    }

    pub async fn send(&mut self, body: Body) -> Result<String> {
        Ok(timeout(COMMAND_TIMEOUT, self.0.send_request(body)).await??)
    }

    pub async fn receive(&mut self) -> Result<Frame> {
        self.0.next_frame().await?.ok_or_else(|| {
            ProtocolFault::new("Offline", "daemon closed the interactive connection").into()
        })
    }

    pub async fn browse_directories(
        &mut self,
        query: corvid_protocol::wire::BrowseDirectories,
    ) -> Result<corvid_protocol::wire::DirectoryListing> {
        let reply = self.0.exchange(Body::BrowseDirectories(query)).await?;
        match reply.body {
            Some(Body::DirectoryListing(listing)) => Ok(listing),
            Some(Body::Error(error)) => Err(ProtocolFault::from_wire(&error).into()),
            _ => bail!("unexpected folder lookup response"),
        }
    }
}

impl ControlEndpoint {
    pub async fn interactive(&self, capabilities: Vec<String>) -> Result<InteractiveConnection> {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            Self::Local(path) => {
                let wire = local_wire(path, PeerRole::Tui, capabilities, None).await?;
                Ok(InteractiveConnection::new(wire))
            }
            Self::Ssh(alias) => alias.interactive(capabilities).await,
            Self::Wsl(distribution) => {
                InteractiveConnection::relay(distribution.command(PeerRole::Tui)?, capabilities)
                    .await
            }
        }
    }

    pub(crate) async fn connect(
        &self,
        capability: &str,
        controller: Option<String>,
    ) -> Result<ControlConnection> {
        let controller = controller.unwrap_or_else(|| Uuid::new_v4().to_string());
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos", windows))]
            Self::Local(path) => {
                let wire = local_wire(
                    path,
                    PeerRole::Control,
                    vec![capability.to_owned()],
                    Some(controller),
                )
                .await?;
                Ok(ControlConnection { wire })
            }
            Self::Ssh(alias) => alias.connect_control(capability, &controller).await,
            Self::Wsl(distribution) => {
                let command = distribution.command(PeerRole::Control)?;
                ControlConnection::relay(command, capability, &controller).await
            }
        }
    }

    async fn request_control_exchange(
        &self,
        capability: &str,
        unsupported_message: &str,
        timeout_duration: Duration,
        controller: Option<String>,
        body: Body,
    ) -> Result<Body> {
        let mut conn = self.connect(capability, controller).await?;
        ensure!(
            conn.wire
                .session
                .capabilities
                .iter()
                .any(|cap| cap == capability),
            ProtocolFault::new("UnsupportedCapability", unsupported_message)
        );
        let req_id = Uuid::new_v4().to_string();
        let env = conn.wire.session.envelope(Some(req_id.clone()), body);
        timeout(COMMAND_TIMEOUT, conn.wire.writer.envelope(&env)).await??;
        let reply = timeout(timeout_duration, conn.wire.reader.next_envelope())
            .await??
            .ok_or_else(|| ProtocolFault::new("Offline", "daemon closed control connection"))?;
        conn.wire.session.validate_scope(&reply)?;
        ensure!(
            reply.request_id.as_deref() == Some(req_id.as_str()),
            "control exchange response ID mismatch"
        );
        match reply.body {
            Some(Body::Error(err)) => Err(ProtocolFault::from_wire(&err).into()),
            Some(other) => Ok(other),
            None => bail!("empty control exchange response"),
        }
    }

    async fn request_workspace_mediation(&self, body: Body) -> Result<Body> {
        const WORKSPACE_MEDIATION_TIMEOUT: Duration = Duration::from_secs(20);
        self.request_control_exchange(
            corvid_protocol::WORKSPACE_MEDIATION_CAPABILITY,
            "target host daemon does not support workspace mediation",
            WORKSPACE_MEDIATION_TIMEOUT,
            None,
            body,
        )
        .await
    }

    pub async fn call_remote_service(
        &self,
        caller_plugin_id: Option<&str>,
        host_id: Option<Uuid>,
        service_id: &str,
        method: &str,
        payload_json: Vec<u8>,
    ) -> Result<corvid_protocol::wire::ServiceResponse> {
        match self
            .request_control_exchange(
                corvid_protocol::REMOTE_SERVICE_BUS_CAPABILITY,
                "target host daemon does not support remote service bus",
                COMMAND_TIMEOUT,
                caller_plugin_id.map(str::to_owned),
                Body::CallService(corvid_protocol::wire::CallService {
                    service_id: service_id.to_owned(),
                    method: method.to_owned(),
                    payload_json,
                    host_id: host_id.map(|id| id.to_string()),
                }),
            )
            .await?
        {
            Body::ServiceResponse(resp) => Ok(resp),
            _ => bail!("unexpected response to CallService"),
        }
    }

    pub async fn workspace_read_file(
        &self,
        req: corvid_protocol::wire::WorkspaceReadFileRequest,
    ) -> Result<corvid_protocol::wire::WorkspaceReadFileResponse> {
        match self
            .request_workspace_mediation(Body::WorkspaceReadFileRequest(req))
            .await?
        {
            Body::WorkspaceReadFileResponse(resp) => Ok(resp),
            _ => bail!("unexpected response to WorkspaceReadFileRequest"),
        }
    }

    pub async fn workspace_list_dir(
        &self,
        req: corvid_protocol::wire::WorkspaceListDirRequest,
    ) -> Result<corvid_protocol::wire::WorkspaceListDirResponse> {
        match self
            .request_workspace_mediation(Body::WorkspaceListDirRequest(req))
            .await?
        {
            Body::WorkspaceListDirResponse(resp) => Ok(resp),
            _ => bail!("unexpected response to WorkspaceListDirRequest"),
        }
    }

    pub async fn workspace_git_query(
        &self,
        req: corvid_protocol::wire::WorkspaceGitQueryRequest,
    ) -> Result<corvid_protocol::wire::WorkspaceGitQueryResponse> {
        match self
            .request_workspace_mediation(Body::WorkspaceGitQueryRequest(req))
            .await?
        {
            Body::WorkspaceGitQueryResponse(resp) => Ok(resp),
            _ => bail!("unexpected response to WorkspaceGitQueryRequest"),
        }
    }

    pub async fn workspace_scm_query(
        &self,
        req: corvid_protocol::wire::WorkspaceScmQueryRequest,
    ) -> Result<corvid_protocol::wire::WorkspaceScmQueryResponse> {
        match self
            .request_workspace_mediation(Body::WorkspaceScmQueryRequest(req))
            .await?
        {
            Body::WorkspaceScmQueryResponse(resp) => Ok(resp),
            _ => bail!("unexpected response to WorkspaceScmQueryRequest"),
        }
    }

    pub async fn open_plugin_pane(
        &self,
        req: corvid_protocol::wire::ControlOpenPluginPane,
    ) -> Result<corvid_protocol::wire::PluginPaneOpened> {
        match self
            .request_control_exchange(
                corvid_protocol::CONTROL_PLUGIN_PANES_CAPABILITY,
                "target host daemon does not support daemon-authoritative plugin panes",
                COMMAND_TIMEOUT,
                None,
                Body::ControlOpenPluginPane(req),
            )
            .await?
        {
            Body::PluginPaneOpened(resp) => Ok(resp),
            _ => bail!("unexpected response to ControlOpenPluginPane"),
        }
    }

    pub async fn register_pane_resume(
        &self,
        req: corvid_protocol::wire::ControlRegisterPaneResume,
    ) -> Result<()> {
        match self
            .request_control_exchange(
                corvid_protocol::PLUGIN_RESUME_CAPABILITY,
                "target host daemon does not support plugin pane resume registration",
                COMMAND_TIMEOUT,
                None,
                Body::ControlRegisterPaneResume(req),
            )
            .await?
        {
            Body::Pong(_) => Ok(()),
            _ => bail!("unexpected response to ControlRegisterPaneResume"),
        }
    }

    pub async fn clear_pane_resume(
        &self,
        req: corvid_protocol::wire::ControlClearPaneResume,
    ) -> Result<()> {
        match self
            .request_control_exchange(
                corvid_protocol::PLUGIN_RESUME_CAPABILITY,
                "target host daemon does not support plugin pane resume clearing",
                COMMAND_TIMEOUT,
                None,
                Body::ControlClearPaneResume(req),
            )
            .await?
        {
            Body::Pong(_) => Ok(()),
            _ => bail!("unexpected response to ControlClearPaneResume"),
        }
    }

    pub async fn subscribe_remote_service_stream(
        &self,
        caller_plugin_id: Option<&str>,
        host_id: Option<Uuid>,
        service_id: &str,
        topics: &[String],
    ) -> Result<RemoteServiceStream> {
        let conn = self
            .connect(
                corvid_protocol::REMOTE_SERVICE_EVENTS_CAPABILITY,
                caller_plugin_id.map(str::to_owned),
            )
            .await?;
        ensure!(
            conn.wire
                .session
                .capabilities
                .iter()
                .any(|cap| cap == corvid_protocol::REMOTE_SERVICE_EVENTS_CAPABILITY),
            ProtocolFault::new(
                "UnsupportedCapability",
                "target host daemon does not support remote service event streaming"
            )
        );
        let mut stream = RemoteServiceStream {
            wire: conn.wire,
            pending_events: std::collections::VecDeque::new(),
        };
        stream.subscribe(host_id, service_id, topics).await?;
        Ok(stream)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum RemoteServiceStreamEvent {
    Events(corvid_protocol::wire::ServiceEventBatch),
    ProviderChanged(corvid_protocol::wire::ServiceProviderChanged),
}

pub struct RemoteServiceStream {
    wire: Wire,
    pending_events: std::collections::VecDeque<RemoteServiceStreamEvent>,
}

impl RemoteServiceStream {
    pub fn session(&self) -> &Session {
        &self.wire.session
    }

    pub async fn subscribe(
        &mut self,
        host_id: Option<Uuid>,
        service_id: &str,
        topics: &[String],
    ) -> Result<()> {
        self.exchange_ack(Body::SubscribeRemoteService(
            corvid_protocol::wire::SubscribeRemoteService {
                service_id: service_id.to_owned(),
                topics: topics.to_vec(),
                host_id: host_id.map(|id| id.to_string()),
            },
        ))
        .await
    }

    pub async fn unsubscribe(&mut self, host_id: Option<Uuid>, service_id: &str) -> Result<()> {
        self.exchange_ack(Body::UnsubscribeRemoteService(
            corvid_protocol::wire::UnsubscribeRemoteService {
                service_id: service_id.to_owned(),
                host_id: host_id.map(|id| id.to_string()),
            },
        ))
        .await
    }

    pub async fn ping(&mut self) -> Result<()> {
        self.exchange_ack(Body::Ping(corvid_protocol::wire::Ping {}))
            .await
    }

    pub async fn next_event(&mut self) -> Result<Option<RemoteServiceStreamEvent>> {
        if let Some(ev) = self.pending_events.pop_front() {
            return Ok(Some(ev));
        }
        loop {
            let Some(env) = self.wire.reader.next_envelope().await? else {
                return Ok(None);
            };
            self.wire.session.validate_scope(&env)?;
            match env.body {
                Some(Body::ServiceEventBatch(batch)) => {
                    return Ok(Some(RemoteServiceStreamEvent::Events(batch)));
                }
                Some(Body::ServiceProviderChanged(changed)) => {
                    return Ok(Some(RemoteServiceStreamEvent::ProviderChanged(changed)));
                }
                Some(Body::Error(err)) => return Err(ProtocolFault::from_wire(&err).into()),
                Some(Body::Pong(_)) | None => continue,
                Some(_) => continue,
            }
        }
    }

    async fn exchange_ack(&mut self, body: Body) -> Result<()> {
        let req_id = Uuid::new_v4().to_string();
        let env = self.wire.session.envelope(Some(req_id.clone()), body);
        timeout(COMMAND_TIMEOUT, self.wire.writer.envelope(&env)).await??;
        loop {
            let reply = timeout(COMMAND_TIMEOUT, self.wire.reader.next_envelope())
                .await??
                .ok_or_else(|| {
                    ProtocolFault::new("Offline", "daemon closed remote service event stream")
                })?;
            self.wire.session.validate_scope(&reply)?;
            if reply.request_id.is_none() {
                match reply.body {
                    Some(Body::ServiceEventBatch(batch)) => {
                        self.pending_events
                            .push_back(RemoteServiceStreamEvent::Events(batch));
                        continue;
                    }
                    Some(Body::ServiceProviderChanged(changed)) => {
                        self.pending_events
                            .push_back(RemoteServiceStreamEvent::ProviderChanged(changed));
                        continue;
                    }
                    _ => continue,
                }
            }
            ensure!(
                reply.request_id.as_deref() == Some(req_id.as_str()),
                "remote service stream response ID mismatch"
            );
            match reply.body {
                Some(Body::Pong(_)) => return Ok(()),
                Some(Body::Error(err)) => return Err(ProtocolFault::from_wire(&err).into()),
                _ => bail!("unexpected response on remote service event stream"),
            }
        }
    }
}

fn relay_failure(diagnostic: &[u8]) -> ProtocolFault {
    let message = String::from_utf8_lossy(diagnostic);
    if message.contains("Host key verification failed")
        || message.contains("REMOTE HOST IDENTIFICATION HAS CHANGED")
    {
        ProtocolFault::new("HostKeyRequired", "verify the host key using OpenSSH")
    } else if message.contains("Permission denied (") {
        ProtocolFault::new(
            "AuthenticationRequired",
            "SSH authentication needs attention",
        )
    } else if message.contains("corvid: not found") || message.contains("corvid: command not found")
    {
        ProtocolFault::new(
            "RelayUnavailable",
            "Corvid is not installed on the remote host",
        )
    } else if message.contains("unrecognized subcommand 'terminal-relay'") {
        ProtocolFault::new("UpgradeRequired", "update Corvid on the execution host")
    } else {
        ProtocolFault::new("Offline", "Corvid relay connection failed")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_only_an_explicit_alias_and_fixed_remote_command() {
        for invalid in ["", "-F", "name\n", "name;ls", "user@host", "ssh://host"] {
            assert!(SshAlias::new(invalid.to_owned()).is_err());
        }
        let alias = SshAlias::new("work.remote-1".to_owned()).unwrap();
        let command = alias.command(PeerRole::Control).unwrap();
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(args[0], "-T");
        assert_eq!(
            args[args.len() - 2..],
            ["work.remote-1", "corvid control --stdio"]
        );
        assert!(args.contains(&"-oBatchMode=yes".as_ref()));
        assert!(args.contains(&"-oStrictHostKeyChecking=yes".as_ref()));
    }

    #[test]
    fn leaves_locale_inherited_by_openssh() {
        let alias = SshAlias::new("work.remote-1".to_owned()).unwrap();
        let command = alias.command(PeerRole::Tui).unwrap();
        assert!(
            command
                .get_envs()
                .all(|(name, _)| name != "LANG" && !name.to_string_lossy().starts_with("LC_"))
        );
    }

    #[test]
    fn classifies_without_leaking_relay_diagnostics() {
        let error = relay_failure(b"secret@host: Permission denied (publickey).");
        assert_eq!(error.code, "AuthenticationRequired");
        assert!(!error.message.contains("secret"));
        assert_eq!(
            relay_failure(b"Host key verification failed.").code,
            "HostKeyRequired"
        );
    }
}
