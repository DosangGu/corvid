use corvid_async::oneshot;
use corvid_protocol::ProtocolFault;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FocusRunKey {
    pub host_id: String,
    pub remote_epoch: String,
    pub agent_run_id: String,
}

/// Internal Desktop focus request routed from ExtensionHost / Hub to a workspace pane.
pub struct FocusRequest {
    pub run: FocusRunKey,
    pub result: FocusReply,
}

/// Reply handle carrying the optional OS peer PID for cooperative foreground activation.
pub struct FocusReply {
    sender: oneshot::Sender<Result<(), FocusFailure>>,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    peer_pid: Option<u32>,
}

impl From<oneshot::Sender<Result<(), FocusFailure>>> for FocusReply {
    fn from(sender: oneshot::Sender<Result<(), FocusFailure>>) -> Self {
        Self::with_peer_pid(sender, None)
    }
}

impl FocusReply {
    pub fn with_peer_pid(
        sender: oneshot::Sender<Result<(), FocusFailure>>,
        peer_pid: Option<u32>,
    ) -> Self {
        Self { sender, peer_pid }
    }

    /// The requesting process as authenticated by the local transport.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn peer_pid(&self) -> Option<u32> {
        self.peer_pid
    }

    pub fn send(self, result: Result<(), FocusFailure>) -> Result<(), Result<(), FocusFailure>> {
        self.sender.send(result)
    }

    pub fn is_closed(&self) -> bool {
        self.sender.is_closed()
    }

    pub fn closed(&mut self) -> impl Future<Output = ()> + '_ {
        self.sender.closed()
    }
}

#[derive(Debug)]
pub struct FocusFailure(#[expect(dead_code)] ProtocolFault);

impl From<ProtocolFault> for FocusFailure {
    fn from(fault: ProtocolFault) -> Self {
        Self(fault)
    }
}

impl From<&str> for FocusFailure {
    fn from(message: &str) -> Self {
        Self(ProtocolFault::new("FocusUnavailable", message))
    }
}
