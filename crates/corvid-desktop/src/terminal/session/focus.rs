use corvid_async::oneshot;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FocusRunKey {
    pub host_id: String,
    pub remote_epoch: String,
    pub terminal_id: String,
}

/// Internal Desktop focus request routed from ExtensionHost / Hub to a workspace pane.
pub struct FocusRequest {
    pub run: FocusRunKey,
    pub result: FocusReply,
}

/// Reply handle carrying the optional OS peer PID for cooperative foreground activation.
pub struct FocusReply {
    sender: oneshot::Sender<()>,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    peer_pid: Option<u32>,
}

impl From<oneshot::Sender<()>> for FocusReply {
    fn from(sender: oneshot::Sender<()>) -> Self {
        Self::with_peer_pid(sender, None)
    }
}

impl FocusReply {
    pub fn with_peer_pid(sender: oneshot::Sender<()>, peer_pid: Option<u32>) -> Self {
        Self { sender, peer_pid }
    }

    /// The requesting process as authenticated by the local transport.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn peer_pid(&self) -> Option<u32> {
        self.peer_pid
    }

    pub fn finish(self) {
        let _ = self.sender.send(());
    }

    pub fn is_closed(&self) -> bool {
        self.sender.is_closed()
    }

    pub fn closed(&mut self) -> impl Future<Output = ()> + '_ {
        self.sender.closed()
    }
}
