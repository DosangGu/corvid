use super::*;
use crate::app::signal::UiSignal;
use uuid::Uuid;

#[test]
fn each_toast_callback_keeps_its_original_notice() -> Result<()> {
    let _apartment = Apartment::new()?;
    let (events, mut received) = corvid_async::mpsc::channel(3);
    let callbacks = Callbacks {
        events,
        issues: corvid_async::watch::channel(None).0,
        capabilities: corvid_async::watch::channel(Default::default()).0,
        signal: UiSignal::default(),
    };
    let first = notice(Uuid::new_v4(), false);
    let second = notice(Uuid::new_v4(), false);
    let summary = notice(first.key.host, true);
    let first_callback = activation_handler(callbacks.clone(), first.clone());
    let second_callback = activation_handler(callbacks.clone(), second.clone());
    let summary_callback = activation_handler(callbacks.clone(), summary.clone());
    for (callback, expected) in [
        (second_callback, second),
        (first_callback, first),
        (summary_callback, summary),
    ] {
        callback.Invoke(None::<&ToastNotification>, None::<&IInspectable>)?;
        let Event::Activate(actual) = received.try_recv()? else {
            anyhow::bail!("expected toast activation");
        };
        assert_eq!(actual.key, expected.key);
        assert_eq!(actual.summary, expected.summary);
    }
    assert_eq!(callbacks.signal.take_presentation(), None);
    Ok(())
}

fn notice(host: Uuid, summary: bool) -> Notice {
    Notice {
        summary,
        key: corvid_agent_deck_ui::deck_core::notifications::Key {
            host,
            epoch: Uuid::new_v4(),
            run: Uuid::new_v4(),
            attention: Uuid::new_v4(),
        },
        title: "Fixture notification".into(),
        body: String::new(),
        created_ms: 1,
        focus_error: None,
    }
}
