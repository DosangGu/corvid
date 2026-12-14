use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use corvid_agent_deck_ui::deck_core::model::{ConnectionState, DeckAttention, DeckAttentionItem};
use corvid_agent_deck_ui::deck_core::native::{Availability, NativeError};
use corvid_async::time::timeout;

use super::*;

struct FakeNative {
    _callbacks: Callbacks,
    statuses: Arc<Mutex<Vec<Status>>>,
}

impl NativeServices for FakeNative {
    fn update_status(&mut self, status: Status) -> Result<(), NativeError> {
        self.statuses.lock().unwrap().push(status);
        Ok(())
    }
}

fn start_fixture(
    start: impl FnOnce(Callbacks) -> Result<FakeNative> + Send + 'static,
) -> Result<(mpsc::Sender<Update>, Background, UiSignal)> {
    let signal = UiSignal::default();
    let (tx, updates) = mpsc::channel(8);
    let background = Background::start(updates, signal.clone(), start)?;
    Ok((tx, background, signal))
}

#[test]
fn native_start_failure_leaves_an_operating_monitor_without_hidden_mode() -> Result<()> {
    let (_tx, background, _) = start_fixture(|callbacks| {
        callbacks.capabilities.send_replace(Capabilities {
            status_icon: Availability::Starting,
        });
        anyhow::bail!("fixture startup failed")
    })?;
    let view = background.view.borrow();
    assert_eq!(view.capabilities.status_icon, Availability::Unavailable);
    assert!(!view.capabilities.can_start_hidden());
    assert!(view.status.contains("fixture startup failed"));
    Ok(())
}

#[compio::test]
async fn snapshots_update_status_icon_and_capability_loss_opens_window() -> Result<()> {
    let statuses = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&statuses);
    let (cb_tx, cb_rx) = std::sync::mpsc::sync_channel(1);
    let (updates, background, signal) = start_fixture(move |callbacks| {
        callbacks.capabilities.send_replace(Capabilities {
            status_icon: Availability::Ready,
        });
        cb_tx.send(callbacks.clone()).unwrap();
        Ok(FakeNative {
            _callbacks: callbacks,
            statuses: recorded,
        })
    })?;
    let callbacks = cb_rx.try_recv()?;
    let host_id = Uuid::new_v4();
    updates
        .send(Update::Snapshot(
            host_id,
            Ok(DeckAttention {
                connection: ConnectionState::Ready,
                control_generation: Some(Uuid::new_v4().to_string()),
                attention: vec![DeckAttentionItem::default()],
                ..Default::default()
            }),
        ))
        .await?;

    let mut view = background.view.clone();
    timeout(Duration::from_secs(3), async {
        loop {
            if statuses
                .lock()
                .unwrap()
                .iter()
                .any(|s| s.attention && s.text.contains("1 connected hosts — 1 unseen"))
            {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;

    callbacks.capabilities.send_replace(Capabilities {
        status_icon: Availability::Unavailable,
    });
    timeout(
        Duration::from_secs(3),
        view.wait_for(|state| state.capabilities.status_icon == Availability::Unavailable),
    )
    .await??;
    assert_eq!(
        signal.take_presentation(),
        Some(crate::app::signal::Presentation::Open)
    );
    Ok(())
}
