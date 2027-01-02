//! Handshake, version/capability negotiation, peer-role isolation, and
//! presentation-neutral fault reporting for `corvid.protocol.v1`.
//!
//! Handshakes must negotiate `PROTOCOL_MAJOR`/`PROTOCOL_MINOR` and required
//! capabilities before attaching or mutating state. Peer roles isolate socket
//! privileges so non-interactive endpoints can never submit PTY input.

use std::fmt;
use std::time::Duration;

use semver::Version;

use crate::framing::CONTROL_LIMIT;
use crate::wire::envelope::Body;
use crate::wire::{AttachRole, Envelope, Hello, HelloResult, Limits, RpcError};

/// Major protocol version (breaking changes require incrementing this value).
pub const PROTOCOL_MAJOR: u32 = 1;
/// Minor protocol version (same-major peers permit documented additive features).
pub const PROTOCOL_MINOR: u32 = 0;
/// Default deadline for handshakes and unary RPC commands.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
/// Deadline for coordinated daemon handoff preparation.
pub const HANDOFF_TIMEOUT: Duration = Duration::from_secs(15);
/// Capability advertising `GetCapabilities` support.
pub const CAPABILITY_QUERY: &str = "capabilities.v1";
/// Oldest daemon version compatible with this client build.
pub const MIN_COMPATIBLE_DAEMON_VERSION: &str = "0.23.0";
/// Oldest client version compatible with this daemon build.
pub const MIN_COMPATIBLE_CLIENT_VERSION: &str = "0.23.0";
/// Stable wire fault code emitted when a client is older than the daemon minimum.
pub const CLIENT_UPGRADE_REQUIRED_CODE: &str = "ClientUpgradeRequired";

const MAX_CAPABILITIES: usize = 64;
const MAX_MAJOR_VERSIONS: usize = 16;
const WRITER_POLICY: &str = "exclusive_or_reject";

/// Socket-level authorization role governing which RPC bodies a peer may send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerRole {
    /// Interactive terminal writer and layout session (`client.sock`).
    Tui,
    /// Read-only queries, snapshot/watch, cold-snapshot policy, and shell-free
    /// plugin resume registration (`control.sock`); no PTY input, spawn, or approval.
    Control,
    /// Local authenticated daemon handoff and replacement (`upgrade.sock`).
    Upgrade,
    /// Multi-host read/diff subscription, safe focus, and allowlisted
    /// `hub.services.v1` bridge (`hub.sock`); strictly rejects PTY input,
    /// terminal attach, and daemon control commands.
    Hub,
    /// Out-of-process plugin ExtensionHost RPCs and `Ping` only (`extension.sock`).
    Extension,
}

/// Outcome of comparing peer versions against `MIN_COMPATIBLE_*` thresholds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompatibilityStatus {
    CompatibleCurrent,
    CompatibleUpgradeAvailable {
        running_version: String,
        target_version: String,
    },
    IncompatibleDaemonTooOld {
        running_version: Option<String>,
        min_compatible_version: String,
    },
    IncompatibleClientTooOld {
        client_version: String,
        daemon_version: Option<String>,
        min_compatible_version: String,
    },
}

/// Optional version metadata attached to compatibility-related faults.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompatibilityDetail {
    pub daemon_version: Option<String>,
    pub min_compatible_client_version: Option<String>,
}

/// Structured, presentation-neutral protocol fault.
///
/// Messages emitted by shared crates (`corvid-protocol`, `corvid-client`,
/// `corvid-daemon`) must not embed CLI commands, flags, or TUI-only
/// instructions; CLI and Desktop formatters translate faults for their own UI.
/// Keep wire `code` values stable for cross-version compatibility.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtocolFault {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub supported_major_versions: Vec<u32>,
    pub compatibility: Option<Box<CompatibilityDetail>>,
}

impl fmt::Display for ProtocolFault {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)?;
        if !self.supported_major_versions.is_empty() {
            write!(
                formatter,
                " (supported protocol majors: {:?})",
                self.supported_major_versions
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for ProtocolFault {}

impl ProtocolFault {
    pub fn new(code: &str, message: &str) -> Self {
        Self {
            code: code.to_owned(),
            message: message.to_owned(),
            retryable: false,
            supported_major_versions: Vec::new(),
            compatibility: None,
        }
    }

    pub fn client_upgrade_required(
        daemon_version: Option<&str>,
        min_compatible_client: &str,
    ) -> Self {
        let message = match daemon_version {
            Some(daemon) => format!(
                "client is older than the minimum compatible version ({min_compatible_client}) for daemon {daemon}. Upgrade the client"
            ),
            None => format!(
                "client is older than the minimum compatible version ({min_compatible_client}). Upgrade the client"
            ),
        };
        let mut fault = Self::new(CLIENT_UPGRADE_REQUIRED_CODE, &message);
        fault.compatibility = Some(Box::new(CompatibilityDetail {
            daemon_version: daemon_version.map(str::to_owned),
            min_compatible_client_version: Some(min_compatible_client.to_owned()),
        }));
        fault
    }

    pub fn daemon_version(&self) -> Option<&str> {
        self.compatibility
            .as_deref()
            .and_then(|detail| detail.daemon_version.as_deref())
    }

    pub fn min_compatible_client_version(&self) -> Option<&str> {
        self.compatibility
            .as_deref()
            .and_then(|detail| detail.min_compatible_client_version.as_deref())
    }

    fn invalid(message: &str) -> Self {
        Self::new("InvalidMessage", message)
    }

    fn incompatible() -> Self {
        Self::version_mismatch(
            "no compatible protocol version. Update the client or daemon manually",
        )
    }

    pub fn unsupported_framing() -> Self {
        Self::version_mismatch("unsupported framing preamble. Update the client or daemon manually")
    }

    fn version_mismatch(message: &str) -> Self {
        let mut fault = Self::new("ProtocolMismatch", message);
        fault.supported_major_versions.push(PROTOCOL_MAJOR);
        fault
    }

    pub fn into_wire(self) -> RpcError {
        let compatibility = self.compatibility.map(|detail| *detail);
        RpcError {
            code: self.code,
            message: self.message,
            retryable: self.retryable,
            supported_major_versions: self.supported_major_versions,
            daemon_version: compatibility
                .as_ref()
                .and_then(|detail| detail.daemon_version.clone()),
            min_compatible_client_version: compatibility
                .and_then(|detail| detail.min_compatible_client_version),
        }
    }

    pub fn from_wire(error: &RpcError) -> Self {
        if !valid_id(&error.code)
            || error.message.len() > 1024
            || error.message.chars().any(char::is_control)
            || error.supported_major_versions.len() > MAX_MAJOR_VERSIONS
            || error
                .daemon_version
                .as_deref()
                .is_some_and(|v| !valid_id(v))
            || error
                .min_compatible_client_version
                .as_deref()
                .is_some_and(|v| !valid_id(v))
        {
            return Self::invalid("invalid error payload");
        }

        let compatibility = (error.daemon_version.is_some()
            || error.min_compatible_client_version.is_some())
        .then(|| {
            Box::new(CompatibilityDetail {
                daemon_version: error.daemon_version.clone(),
                min_compatible_client_version: error.min_compatible_client_version.clone(),
            })
        });

        Self {
            code: error.code.clone(),
            message: error.message.clone(),
            retryable: error.retryable,
            supported_major_versions: error.supported_major_versions.clone(),
            compatibility,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Session {
    pub role: PeerRole,
    pub protocol_minor: u32,
    pub host_id: String,
    pub server_epoch: String,
    pub controller_id: Option<String>,
    pub capabilities: Vec<String>,
    pub daemon_version: Option<String>,
    pub client_version: Option<String>,
    pub min_compatible_client_version: Option<String>,
}

impl Session {
    pub fn description(&self) -> HelloResult {
        HelloResult {
            capabilities: self.capabilities.clone(),
            limits: Some(Limits {
                control_frame_bytes: CONTROL_LIMIT as u32,
                command_timeout_ms: COMMAND_TIMEOUT.as_millis() as u32,
            }),
            writer_policy: WRITER_POLICY.to_owned(),
            daemon_version: self.daemon_version.clone(),
            min_compatible_client_version: self.min_compatible_client_version.clone(),
        }
    }

    pub fn envelope(&self, request_id: Option<String>, body: Body) -> Envelope {
        Envelope {
            protocol_major: PROTOCOL_MAJOR,
            protocol_minor: self.protocol_minor,
            request_id,
            host_id: Some(self.host_id.clone()),
            server_epoch: Some(self.server_epoch.clone()),
            body: Some(body),
            ..Default::default()
        }
    }

    pub fn validate_scope(&self, envelope: &Envelope) -> Result<(), ProtocolFault> {
        if envelope.protocol_major != PROTOCOL_MAJOR
            || envelope.protocol_minor != self.protocol_minor
        {
            return Err(ProtocolFault::incompatible());
        }
        check_identity(envelope, &self.host_id, &self.server_epoch, false)
    }

    pub fn validate_request<'a>(&self, request: &'a Envelope) -> Result<&'a Body, ProtocolFault> {
        self.validate_scope(request)?;
        require_request_id(request)?;
        if request.sequence.is_some() || request.subscription_id.is_some() {
            return Err(ProtocolFault::invalid("request has event metadata"));
        }

        let body = known_body(request)?;
        match (self.role, body) {
            (PeerRole::Tui, Body::ReorderTab(_)) => {
                if self
                    .capabilities
                    .iter()
                    .any(|cap| cap == crate::REORDER_TAB_CAPABILITY)
                {
                    Ok(body)
                } else {
                    Err(ProtocolFault::new(
                        "UnsupportedCapability",
                        "tab reordering was not negotiated",
                    ))
                }
            }
            (PeerRole::Tui, Body::UpdatePluginPane(_)) => {
                if self
                    .capabilities
                    .iter()
                    .any(|cap| cap == crate::PLUGIN_PANES_CAPABILITY)
                {
                    Ok(body)
                } else {
                    Err(ProtocolFault::new(
                        "UnsupportedCapability",
                        "plugin panes were not negotiated",
                    ))
                }
            }
            (PeerRole::Tui, Body::RestoreWorkspace(_)) => Ok(body),
            (
                PeerRole::Tui | PeerRole::Control | PeerRole::Hub | PeerRole::Extension,
                Body::Ping(_),
            )
            | (
                PeerRole::Extension,
                Body::RegisterPlugin(_)
                | Body::RetirePlugin(_)
                | Body::InvokePluginAction(_)
                | Body::FocusDesktopTarget(_)
                | Body::RegisterService(_)
                | Body::CallService(_)
                | Body::ServiceResponse(_)
                | Body::SubscribeService(_)
                | Body::PublishServiceEvent(_)
                | Body::RegisterPluginCommands(_)
                | Body::LaunchPluginPane(_)
                | Body::OpenPluginPane(_)
                | Body::PaneSurfaceAttached(_)
                | Body::PresentPaneFrame(_)
                | Body::PaneHostRequest(_)
                | Body::RequestSessionRestore(_)
                | Body::PluginStorageGet(_)
                | Body::PluginStorageSet(_)
                | Body::PluginStorageDelete(_)
                | Body::PluginHttpRequest(_)
                | Body::ReadPluginConfigDirRequest(_)
                | Body::WorkspaceReadFileRequest(_)
                | Body::WorkspaceListDirRequest(_)
                | Body::WorkspaceGitQueryRequest(_)
                | Body::WorkspaceScmQueryRequest(_)
                | Body::SendPluginNotification(_)
                | Body::DismissPluginNotification(_)
                | Body::RegisterPaneResume(_)
                | Body::ClearPaneResume(_)
                | Body::SubscribeHubEvents(_)
                | Body::ListHubHosts(_)
                | Body::ListHubTerminals(_)
                | Body::HubFocusTerminal(_),
            )
            | (
                PeerRole::Hub,
                Body::SubscribeHubEvents(_)
                | Body::ListHubHosts(_)
                | Body::ListHubTerminals(_)
                | Body::HubFocusTerminal(_)
                | Body::CallService(_)
                | Body::SubscribeService(_),
            )
            | (PeerRole::Upgrade, Body::UpgradeDaemon(_))
            | (
                PeerRole::Control,
                Body::GetHost(_)
                | Body::GetCapabilities(_)
                | Body::GetConnectionStatus(_)
                | Body::ListWorkspaces(_)
                | Body::ListClients(_)
                | Body::GetSnapshot(_)
                | Body::SnapshotWatch(_)
                | Body::GetSnapshotPolicy(_)
                | Body::SetSnapshotPolicy(_)
                | Body::ClearSnapshots(_)
                | Body::WorkspaceReadFileRequest(_)
                | Body::WorkspaceListDirRequest(_)
                | Body::WorkspaceGitQueryRequest(_)
                | Body::WorkspaceScmQueryRequest(_)
                | Body::CallService(_)
                | Body::SubscribeRemoteService(_)
                | Body::UnsubscribeRemoteService(_)
                | Body::ControlOpenPluginPane(_)
                | Body::ControlRegisterPaneResume(_)
                | Body::ControlClearPaneResume(_),
            ) => Ok(body),
            (PeerRole::Tui, Body::Attach(attach)) => {
                match AttachRole::try_from(attach.requested_role) {
                    Ok(AttachRole::Writer) => Ok(body),
                    Ok(AttachRole::Unspecified) => {
                        Err(ProtocolFault::invalid("missing attach role"))
                    }
                    Err(_) => Err(ProtocolFault::new(
                        "UnsupportedCapability",
                        "attach role is unavailable",
                    )),
                }
            }
            (
                PeerRole::Tui,
                Body::InputChunk(_)
                | Body::TuiAction(_)
                | Body::BrowseDirectories(_)
                | Body::PasteBegin(_)
                | Body::PasteChunk(_)
                | Body::PasteEnd(_)
                | Body::ResizeViewport(_)
                | Body::SelectView(_)
                | Body::CreateView(_)
                | Body::RenameView(_)
                | Body::CloseView(_)
                | Body::RestartTerminal(_)
                | Body::FocusViewTerminal(_)
                | Body::SetPreviewTab(_)
                | Body::UpdateTerminalColors(_)
                | Body::ReadTerminalHistory(_)
                | Body::DisconnectWorkspaceClients(_)
                | Body::MoveTab(_)
                | Body::RearrangeTabPanes(_)
                | Body::SetTabAutoTitle(_)
                | Body::RedrawView(_)
                | Body::GracefulDetach(_)
                | Body::FrameApplied(_)
                | Body::Detach(_),
            ) => Ok(body),
            _ => Err(ProtocolFault::new(
                "UnsupportedCapability",
                "message is unavailable for this connection role",
            )),
        }
    }
}

pub fn hello(
    request_id: String,
    controller_id: Option<String>,
    required_capabilities: Vec<String>,
) -> Envelope {
    hello_with_version(
        request_id,
        controller_id,
        required_capabilities,
        Some(env!("CARGO_PKG_VERSION").to_owned()),
    )
}

pub fn hello_with_version(
    request_id: String,
    controller_id: Option<String>,
    required_capabilities: Vec<String>,
    client_version: Option<String>,
) -> Envelope {
    Envelope {
        protocol_major: PROTOCOL_MAJOR,
        protocol_minor: PROTOCOL_MINOR,
        request_id: Some(request_id),
        body: Some(Body::Hello(Hello {
            controller_id,
            supported_major_versions: vec![PROTOCOL_MAJOR],
            required_capabilities,
            client_version,
        })),
        ..Default::default()
    }
}

pub fn accept_hello(
    request: &Envelope,
    role: PeerRole,
    host_id: &str,
    server_epoch: &str,
    capabilities: &[&str],
) -> Result<(Session, Envelope), ProtocolFault> {
    accept_hello_with_compatibility(
        request,
        role,
        host_id,
        server_epoch,
        capabilities,
        None,
        None,
    )
}

pub fn accept_hello_with_compatibility(
    request: &Envelope,
    role: PeerRole,
    host_id: &str,
    server_epoch: &str,
    capabilities: &[&str],
    daemon_version: Option<&str>,
    min_compatible_client_version: Option<&str>,
) -> Result<(Session, Envelope), ProtocolFault> {
    let request_id = require_request_id(request)?;
    let hello = validate_hello(request, role)?;
    check_identity(request, host_id, server_epoch, true)?;
    if let Some(min_client) = min_compatible_client_version {
        check_client_compatibility(hello.client_version.as_deref(), daemon_version, min_client)?;
    }
    check_required(&hello.required_capabilities, capabilities)?;

    let session = Session {
        role,
        protocol_minor: shared_minor(request, PROTOCOL_MINOR),
        host_id: host_id.to_owned(),
        server_epoch: server_epoch.to_owned(),
        controller_id: hello.controller_id.clone(),
        capabilities: capabilities.iter().map(ToString::to_string).collect(),
        daemon_version: daemon_version.map(str::to_owned),
        client_version: hello.client_version.clone(),
        min_compatible_client_version: min_compatible_client_version.map(str::to_owned),
    };
    let reply = session.envelope(
        Some(request_id.to_owned()),
        Body::HelloResult(session.description()),
    );
    Ok((session, reply))
}

fn check_client_compatibility(
    client_version: Option<&str>,
    daemon_version: Option<&str>,
    min_compatible_client_version: &str,
) -> Result<(), ProtocolFault> {
    let Ok(min_client) = Version::parse(min_compatible_client_version) else {
        return Ok(());
    };
    match client_version {
        Some(raw) => {
            let Ok(client) = Version::parse(raw) else {
                return Err(ProtocolFault::invalid("invalid client version"));
            };
            if client.cmp_precedence(&min_client).is_lt() {
                return Err(ProtocolFault::client_upgrade_required(
                    daemon_version,
                    min_compatible_client_version,
                ));
            }
            Ok(())
        }
        None => Err(ProtocolFault::client_upgrade_required(
            daemon_version,
            min_compatible_client_version,
        )),
    }
}

pub fn evaluate_compatibility(
    client_version: &str,
    min_compatible_daemon_version: &str,
    session: &Session,
) -> CompatibilityStatus {
    let Ok(client) = Version::parse(client_version) else {
        return CompatibilityStatus::CompatibleCurrent;
    };
    if let Some(min_client_raw) = session.min_compatible_client_version.as_deref()
        && let Ok(min_client) = Version::parse(min_client_raw)
        && client.cmp_precedence(&min_client).is_lt()
    {
        return CompatibilityStatus::IncompatibleClientTooOld {
            client_version: client_version.to_owned(),
            daemon_version: session.daemon_version.clone(),
            min_compatible_version: min_client_raw.to_owned(),
        };
    }

    let running = session
        .daemon_version
        .as_deref()
        .and_then(|version| Version::parse(version).ok());

    if let Ok(min_daemon) = Version::parse(min_compatible_daemon_version)
        && running
            .as_ref()
            .is_none_or(|version| version.cmp_precedence(&min_daemon).is_lt())
    {
        return CompatibilityStatus::IncompatibleDaemonTooOld {
            running_version: session.daemon_version.clone(),
            min_compatible_version: min_compatible_daemon_version.to_owned(),
        };
    }

    if let Some(running) = running
        && running.cmp_precedence(&client).is_lt()
    {
        return CompatibilityStatus::CompatibleUpgradeAvailable {
            running_version: running.to_string(),
            target_version: client_version.to_owned(),
        };
    }

    CompatibilityStatus::CompatibleCurrent
}

pub fn check_hello_result(
    request: &Envelope,
    reply: &Envelope,
    role: PeerRole,
) -> Result<Session, ProtocolFault> {
    let hello = validate_hello(request, role)?;
    if require_request_id(reply)? != require_request_id(request)? {
        return Err(ProtocolFault::invalid("HelloResult request ID mismatch"));
    }
    if let Body::Error(error) = known_body(reply)? {
        return Err(ProtocolFault::from_wire(error));
    }
    if reply.protocol_major != PROTOCOL_MAJOR
        || reply.protocol_minor > shared_minor(request, PROTOCOL_MINOR)
    {
        return Err(ProtocolFault::incompatible());
    }

    let Body::HelloResult(result) = known_body(reply)? else {
        return Err(ProtocolFault::invalid("expected HelloResult"));
    };
    if !valid_capabilities(&result.capabilities)
        || result
            .daemon_version
            .as_deref()
            .is_some_and(|version| !valid_id(version))
        || result
            .min_compatible_client_version
            .as_deref()
            .is_some_and(|version| !valid_id(version))
        || result.writer_policy != WRITER_POLICY
        || !valid_limits(result.limits.as_ref())
        || reply.sequence.is_some()
        || reply.subscription_id.is_some()
    {
        return Err(ProtocolFault::invalid("invalid HelloResult"));
    }
    check_required(&hello.required_capabilities, &result.capabilities)?;

    let host_id = require_id(reply.host_id.as_deref(), "missing or invalid host ID")?;
    let server_epoch = require_id(
        reply.server_epoch.as_deref(),
        "missing or invalid server epoch",
    )?;
    check_identity(request, host_id, server_epoch, true)?;
    Ok(Session {
        role,
        protocol_minor: reply.protocol_minor,
        host_id: host_id.to_owned(),
        server_epoch: server_epoch.to_owned(),
        controller_id: hello.controller_id.clone(),
        capabilities: result.capabilities.clone(),
        daemon_version: result.daemon_version.clone(),
        client_version: hello.client_version.clone(),
        min_compatible_client_version: result.min_compatible_client_version.clone(),
    })
}

fn shared_minor(request: &Envelope, local_minor: u32) -> u32 {
    if request.protocol_major == PROTOCOL_MAJOR {
        request.protocol_minor.min(local_minor)
    } else {
        // The advertised minor belongs to the offered major in the envelope.
        0
    }
}

fn validate_hello(request: &Envelope, role: PeerRole) -> Result<&Hello, ProtocolFault> {
    let Body::Hello(hello) = known_body(request)? else {
        return Err(ProtocolFault::invalid("expected Hello"));
    };
    if request.protocol_major == 0
        || request.sequence.is_some()
        || request.subscription_id.is_some()
        || hello.supported_major_versions.is_empty()
        || hello.supported_major_versions.len() > MAX_MAJOR_VERSIONS
        || hello.supported_major_versions.contains(&0)
        || !hello
            .supported_major_versions
            .contains(&request.protocol_major)
        || !valid_capabilities(&hello.required_capabilities)
    {
        return Err(ProtocolFault::invalid("invalid Hello fields"));
    }
    if !hello.supported_major_versions.contains(&PROTOCOL_MAJOR) {
        return Err(ProtocolFault::incompatible());
    }
    if hello
        .client_version
        .as_deref()
        .is_some_and(|version| !valid_id(version))
    {
        return Err(ProtocolFault::invalid("invalid client version"));
    }
    if role == PeerRole::Control || hello.controller_id.is_some() {
        require_id(
            hello.controller_id.as_deref(),
            "missing or invalid controller ID",
        )?;
    }
    Ok(hello)
}

fn valid_limits(limits: Option<&Limits>) -> bool {
    limits.is_some_and(|limits| {
        limits.control_frame_bytes == CONTROL_LIMIT as u32
            && limits.command_timeout_ms == COMMAND_TIMEOUT.as_millis() as u32
    })
}

fn check_identity(
    envelope: &Envelope,
    host_id: &str,
    server_epoch: &str,
    allow_omission: bool,
) -> Result<(), ProtocolFault> {
    for (value, expected, code) in [
        (envelope.host_id.as_deref(), host_id, "HostMismatch"),
        (
            envelope.server_epoch.as_deref(),
            server_epoch,
            "EpochMismatch",
        ),
    ] {
        if value.is_none() && allow_omission {
            continue;
        }

        if require_id(value, "missing or invalid connection identity")? != expected {
            return Err(ProtocolFault::new(code, "connection identity has changed"));
        }
    }
    Ok(())
}

fn check_required(required: &[String], available: &[impl AsRef<str>]) -> Result<(), ProtocolFault> {
    if required
        .iter()
        .any(|required| !available.iter().any(|item| item.as_ref() == required))
    {
        return Err(ProtocolFault::new(
            "UnsupportedCapability",
            "required capability is unavailable",
        ));
    }
    Ok(())
}

fn valid_capabilities(capabilities: &[String]) -> bool {
    capabilities.len() <= MAX_CAPABILITIES
        && capabilities.iter().all(|capability| {
            !capability.is_empty()
                && capability.len() <= 64
                && capability
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        })
}

fn known_body(envelope: &Envelope) -> Result<&Body, ProtocolFault> {
    envelope.body.as_ref().ok_or_else(|| {
        ProtocolFault::new(
            "UnsupportedCapability",
            "message body is missing or unknown",
        )
    })
}

fn require_request_id(envelope: &Envelope) -> Result<&str, ProtocolFault> {
    require_id(
        envelope.request_id.as_deref(),
        "missing or invalid request ID",
    )
}

fn require_id<'a>(value: Option<&'a str>, error: &str) -> Result<&'a str, ProtocolFault> {
    value
        .filter(|id| valid_id(id))
        .ok_or_else(|| ProtocolFault::invalid(error))
}

pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui_role_allows_update_terminal_colors() {
        let session = Session {
            role: PeerRole::Tui,
            protocol_minor: PROTOCOL_MINOR,
            host_id: "host-1".into(),
            server_epoch: "epoch-1".into(),
            controller_id: None,
            capabilities: Vec::new(),
            daemon_version: None,
            client_version: None,
            min_compatible_client_version: None,
        };
        let env = session.envelope(
            Some("req-1".into()),
            Body::UpdateTerminalColors(crate::wire::UpdateTerminalColors {
                route_token: None,
                terminal_colors: Some(crate::wire::TerminalColors {
                    foreground_rgb: Some(0xd4d4d8),
                    background_rgb: Some(0x1c1c20),
                    ..Default::default()
                }),
            }),
        );
        assert!(session.validate_request(&env).is_ok());
    }

    #[test]
    fn control_role_allows_remote_service_event_rpcs_and_tui_rejects_them() {
        let make_session = |role| Session {
            role,
            protocol_minor: PROTOCOL_MINOR,
            host_id: "host-1".into(),
            server_epoch: "epoch-1".into(),
            controller_id: Some("ctrl".into()),
            capabilities: vec![crate::REMOTE_SERVICE_EVENTS_CAPABILITY.into()],
            daemon_version: None,
            client_version: None,
            min_compatible_client_version: None,
        };
        let control = make_session(PeerRole::Control);
        let tui = make_session(PeerRole::Tui);

        let sub = Body::SubscribeRemoteService(crate::wire::SubscribeRemoteService {
            service_id: "ai.agents.v1".into(),
            topics: vec!["agents.updated".into()],
            host_id: None,
        });
        let unsub = Body::UnsubscribeRemoteService(crate::wire::UnsubscribeRemoteService {
            service_id: "ai.agents.v1".into(),
            host_id: None,
        });

        assert!(
            control
                .validate_request(&control.envelope(Some("r1".into()), sub.clone()))
                .is_ok()
        );
        assert!(
            control
                .validate_request(&control.envelope(Some("r2".into()), unsub.clone()))
                .is_ok()
        );
        assert!(
            tui.validate_request(&tui.envelope(Some("r3".into()), sub))
                .is_err()
        );
        assert!(
            tui.validate_request(&tui.envelope(Some("r4".into()), unsub))
                .is_err()
        );
    }

    #[test]
    fn hub_role_allows_service_bridge_rpcs_and_rejects_extension_only_requests() {
        let hub = Session {
            role: PeerRole::Hub,
            protocol_minor: PROTOCOL_MINOR,
            host_id: "host-1".into(),
            server_epoch: "epoch-1".into(),
            controller_id: Some("hub-client".into()),
            capabilities: vec![crate::HUB_SERVICES_CAPABILITY.into()],
            daemon_version: None,
            client_version: None,
            min_compatible_client_version: None,
        };

        let call = Body::CallService(crate::wire::CallService {
            service_id: "ai.agents.v1".into(),
            method: "get_snapshot".into(),
            payload_json: b"{}".to_vec(),
            host_id: None,
        });
        let sub = Body::SubscribeService(crate::wire::SubscribeService {
            service_id: "ai.agents.v1".into(),
            topics: vec!["agents.updated".into()],
            host_id: None,
            unsubscribe: false,
        });
        let reg = Body::RegisterService(crate::wire::RegisterService {
            plugin_id: "corvid.fake".into(),
            service_ids: vec!["ai.agents.v1".into()],
        });
        let pub_ev = Body::PublishServiceEvent(crate::wire::PublishServiceEvent {
            service_id: "ai.agents.v1".into(),
            topic: "agents.updated".into(),
            payload_json: b"{}".to_vec(),
        });
        let launch = Body::LaunchPluginPane(crate::wire::LaunchPluginPane::default());

        assert!(
            hub.validate_request(&hub.envelope(Some("h1".into()), call))
                .is_ok()
        );
        assert!(
            hub.validate_request(&hub.envelope(Some("h2".into()), sub))
                .is_ok()
        );
        assert!(
            hub.validate_request(&hub.envelope(Some("h3".into()), reg))
                .is_err()
        );
        assert!(
            hub.validate_request(&hub.envelope(Some("h4".into()), pub_ev))
                .is_err()
        );
        assert!(
            hub.validate_request(&hub.envelope(Some("h5".into()), launch))
                .is_err()
        );
    }
}
