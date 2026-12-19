use anyhow::{Result, ensure};
use corvid_async::{mpsc, oneshot};
use corvid_protocol::ProtocolFault;
use gpui::{App, PromptButton, PromptLevel, Window};

pub struct Prompt {
    pub title: &'static str,
    pub message: String,
    pub action: Option<&'static str>,
    pub decision: oneshot::Sender<bool>,
}

impl Prompt {
    pub fn show(self, window: &mut Window, cx: &mut App) -> impl Future<Output = ()> + use<> {
        let buttons = match self.action {
            Some(action) => vec![PromptButton::ok(action), PromptButton::cancel("Cancel")],
            None => vec![PromptButton::ok("OK")],
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            self.title,
            Some(&self.message),
            &buttons,
            cx,
        );
        async move {
            let approved = answer.await == Ok(0) && self.action.is_some();
            let _ = self.decision.send(approved);
        }
    }
}

pub struct Prompts(pub mpsc::UnboundedSender<Prompt>);

#[derive(Clone, Copy)]
pub enum Operation {
    Install,
    Upgrade,
}

impl Prompts {
    pub async fn confirm(&self, operation: Operation, host: &str, detail: &str) -> Result<()> {
        let (title, action) = match operation {
            Operation::Install => ("Install Corvid daemon?", "Install"),
            Operation::Upgrade => ("Upgrade Corvid daemon?", "Upgrade"),
        };
        let approved = self
            .ask(title, format!("Target: {host}\n\n{detail}"), Some(action))
            .await;
        ensure!(approved, "Corvid daemon setup canceled.");
        Ok(())
    }

    pub async fn manual_upgrade(&self, host: &str, detail: &str) {
        self.ask(
            "Corvid daemon update required",
            format!("Target: {host}\n\n{detail}"),
            None,
        )
        .await;
    }

    pub async fn client_upgrade_required(&self, host: &str, detail: &str) {
        self.ask(
            "Corvid Desktop update required",
            format!("Target: {host}\n\n{detail}\n\nThe daemon will not be downgraded."),
            None,
        )
        .await;
    }

    async fn ask(
        &self,
        title: &'static str,
        message: String,
        action: Option<&'static str>,
    ) -> bool {
        let (decision, response) = oneshot::channel();
        self.0
            .send(Prompt {
                title,
                message,
                action,
                decision,
            })
            .is_ok()
            && response.await == Ok(true)
    }
}

pub fn has_fault(error: &anyhow::Error, code: &str) -> bool {
    error
        .downcast_ref::<ProtocolFault>()
        .is_some_and(|fault| fault.code == code)
}

pub fn client_too_old(error: &anyhow::Error) -> bool {
    has_fault(error, corvid_protocol::CLIENT_UPGRADE_REQUIRED_CODE)
}

pub fn needs_upgrade(error: &anyhow::Error) -> bool {
    !client_too_old(error)
        && (has_fault(error, "ProtocolMismatch") || has_fault(error, "UpgradeRequired"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[compio::test]
    async fn setup_requires_an_affirmative_dialog_response() {
        for decision in [None, Some(false), Some(true)] {
            let (sender, mut receiver) = mpsc::unbounded_channel();
            let prompts = Prompts(sender);
            let (result, ()) = corvid_async::join!(
                prompts.confirm(
                    Operation::Install,
                    "work-host",
                    "Install the bundled daemon."
                ),
                async {
                    let prompt = receiver.recv().await.unwrap();
                    assert_eq!(prompt.action, Some("Install"));
                    assert!(prompt.message.contains("work-host"));
                    if let Some(approved) = decision {
                        prompt.decision.send(approved).unwrap();
                    }
                },
            );
            assert_eq!(result.is_ok(), decision == Some(true));
        }
    }

    #[test]
    fn classifies_client_too_old_separately_from_daemon_upgrade() {
        let client_fault: anyhow::Error =
            ProtocolFault::client_upgrade_required(Some("0.12.0"), "0.11.0").into();
        assert!(client_too_old(&client_fault));
        assert!(!needs_upgrade(&client_fault));

        let mismatch: anyhow::Error = ProtocolFault::new("ProtocolMismatch", "old daemon").into();
        assert!(!client_too_old(&mismatch));
        assert!(needs_upgrade(&mismatch));
    }
}
