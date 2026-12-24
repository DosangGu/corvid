use super::{ExtensionServerHandle, ServerInner};

pub(super) type ActorOp = Box<dyn FnOnce(&mut ServerInner) + Send>;

pub(super) fn spawn_server_actor(mut inner: ServerInner) -> async_channel::Sender<ActorOp> {
    let (tx, rx) = async_channel::unbounded::<ActorOp>();
    std::thread::Builder::new()
        .name("corvid-ext-server-actor".to_owned())
        .spawn(move || {
            while let Ok(op) = rx.recv_blocking() {
                op(&mut inner);
            }
        })
        .expect("spawn extension server actor thread");
    tx
}

impl ExtensionServerHandle {
    pub(super) fn with_state<R: Send + 'static>(
        &self,
        op: impl FnOnce(&mut ServerInner) -> R + Send + 'static,
    ) -> R {
        let (reply_tx, reply_rx) = async_channel::bounded::<R>(1);
        let send_res = self.cmd_tx.try_send(Box::new(move |inner| {
            let _ = reply_tx.try_send(op(inner));
        }));
        assert!(send_res.is_ok(), "extension server actor stopped");
        reply_rx
            .recv_blocking()
            .expect("extension server actor dropped reply")
    }

    pub(super) async fn with_state_async<R: Send + 'static>(
        &self,
        op: impl FnOnce(&mut ServerInner) -> R + Send + 'static,
    ) -> R {
        let (reply_tx, reply_rx) = async_channel::bounded::<R>(1);
        let send_res = self.cmd_tx.try_send(Box::new(move |inner| {
            let _ = reply_tx.try_send(op(inner));
        }));
        assert!(send_res.is_ok(), "extension server actor stopped");
        reply_rx
            .recv()
            .await
            .expect("extension server actor dropped reply")
    }

    pub(super) fn send_state(&self, op: impl FnOnce(&mut ServerInner) + Send + 'static) {
        let _ = self.cmd_tx.try_send(Box::new(op));
    }
}
