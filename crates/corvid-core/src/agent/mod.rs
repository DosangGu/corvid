//! Provider-independent state derived from terminal OSC observations.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Default)]
struct Correlation {
    response_for_prompt: bool,
}

/// Normalizes and validates an application identifier (`[a-z0-9_-]`, 1..=64 ASCII bytes).
pub fn normalize_app_id(raw: &str) -> Option<String> {
    let normalized = raw.trim().to_ascii_lowercase();
    (!normalized.is_empty()
        && normalized.len() <= 64
        && normalized
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_'))
    .then_some(normalized)
}

/// Validates a provider session identifier for safe storage and shell-free CLI resume.
pub fn valid_session_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256 && !id.starts_with('-') && !id.chars().any(char::is_control)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    Confirmed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    TerminalOsc,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    pub source: Source,
    pub source_version: String,
    pub observed_unix_ms: u64,
    pub confidence: Confidence,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observed<T> {
    pub value: T,
    pub evidence: Evidence,
}

impl<T> Observed<T> {
    fn new(value: T, evidence: &Evidence) -> Self {
        Self {
            value,
            evidence: evidence.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    ProcessExited,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lifecycle {
    Live,
    Ended(EndReason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessLiveness {
    Running,
    Exited,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    Working,
    AwaitingPrompt,
    Error,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Collection {
    Healthy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseOutcome {
    Observed,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Response {
    pub outcome: ResponseOutcome,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionCause {
    Input,
    Response,
    Failure,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attention {
    pub id: Uuid,
    pub cause: AttentionCause,
    pub created_unix_ms: u64,
    pub acknowledged_unix_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Badge {
    Ended,
    NeedsInput(usize),
    Error,
    Working,
    ResponseObserved,
    Ready,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunIdentity {
    pub id: Uuid,
    pub terminal_id: Uuid,
    #[serde(default, alias = "provider_id")]
    pub app_id: Option<String>,
    pub provider_session: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OscPhase {
    Idle,
    Working,
    Blocked,
    Done,
    Error,
}

pub struct AgentRun {
    pub identity: RunIdentity,
    pub lifecycle: Observed<Lifecycle>,
    pub process: Observed<ProcessLiveness>,
    pub activity: Observed<Activity>,
    pub collection: Observed<Collection>,
    pub recent_response: Option<Observed<Response>>,
    pub attention: BTreeMap<Uuid, Attention>,
    correlation: Correlation,
    osc_blocked: bool,
}

impl AgentRun {
    pub fn new_osc(identity: RunIdentity, evidence: Evidence) -> Self {
        Self {
            identity,
            lifecycle: Observed::new(Lifecycle::Live, &evidence),
            process: Observed::new(ProcessLiveness::Running, &evidence),
            activity: Observed::new(Activity::AwaitingPrompt, &evidence),
            collection: Observed::new(Collection::Healthy, &evidence),
            recent_response: None,
            attention: BTreeMap::new(),
            correlation: Correlation::default(),
            osc_blocked: false,
        }
    }

    pub fn observe_osc_status(
        &mut self,
        phase: OscPhase,
        emit_attention: bool,
        evidence: Evidence,
    ) -> Option<Uuid> {
        self.lifecycle = Observed::new(Lifecycle::Live, &evidence);
        self.process = Observed::new(ProcessLiveness::Running, &evidence);
        self.collection = Observed::new(Collection::Healthy, &evidence);
        match phase {
            OscPhase::Working => {
                self.osc_blocked = false;
                self.correlation.response_for_prompt = false;
                self.activity = Observed::new(Activity::Working, &evidence);
                None
            }
            OscPhase::Blocked => {
                self.osc_blocked = true;
                self.correlation.response_for_prompt = false;
                self.activity = Observed::new(Activity::AwaitingPrompt, &evidence);
                emit_attention.then(|| self.push_osc_attention(AttentionCause::Input, &evidence))
            }
            OscPhase::Done => {
                self.osc_blocked = false;
                self.correlation.response_for_prompt = true;
                self.activity = Observed::new(Activity::AwaitingPrompt, &evidence);
                self.recent_response = Some(Observed::new(
                    Response {
                        outcome: ResponseOutcome::Observed,
                    },
                    &evidence,
                ));
                emit_attention.then(|| self.push_osc_attention(AttentionCause::Response, &evidence))
            }
            OscPhase::Error => {
                self.osc_blocked = false;
                self.correlation.response_for_prompt = false;
                self.activity = Observed::new(Activity::Error, &evidence);
                self.recent_response = Some(Observed::new(
                    Response {
                        outcome: ResponseOutcome::Failed,
                    },
                    &evidence,
                ));
                emit_attention.then(|| self.push_osc_attention(AttentionCause::Failure, &evidence))
            }
            OscPhase::Idle => {
                self.osc_blocked = false;
                self.correlation.response_for_prompt = false;
                self.activity = Observed::new(Activity::AwaitingPrompt, &evidence);
                None
            }
        }
    }

    pub fn observe_osc_notification(&mut self, evidence: Evidence) -> Uuid {
        self.lifecycle = Observed::new(Lifecycle::Live, &evidence);
        self.process = Observed::new(ProcessLiveness::Running, &evidence);
        self.collection = Observed::new(Collection::Healthy, &evidence);
        self.osc_blocked = false;
        self.correlation.response_for_prompt = true;
        self.activity = Observed::new(Activity::AwaitingPrompt, &evidence);
        self.recent_response = Some(Observed::new(
            Response {
                outcome: ResponseOutcome::Observed,
            },
            &evidence,
        ));
        self.push_osc_attention(AttentionCause::Response, &evidence)
    }

    pub fn retire_osc(&mut self, evidence: Evidence) {
        self.osc_blocked = false;
        self.lifecycle = Observed::new(Lifecycle::Ended(EndReason::ProcessExited), &evidence);
        self.process = Observed::new(ProcessLiveness::Exited, &evidence);
    }

    fn push_osc_attention(&mut self, cause: AttentionCause, evidence: &Evidence) -> Uuid {
        const MAX_ATTENTION: usize = 256;
        if self.attention.len() >= MAX_ATTENTION
            && let Some(oldest) = self
                .attention
                .iter()
                .min_by_key(|(id, item)| (item.created_unix_ms, *id))
                .map(|(id, _)| *id)
        {
            self.attention.remove(&oldest);
        }
        let id = Uuid::new_v4();
        self.attention.insert(
            id,
            Attention {
                id,
                cause,
                created_unix_ms: evidence.observed_unix_ms,
                acknowledged_unix_ms: None,
            },
        );
        id
    }

    pub fn badge(&self) -> Badge {
        if matches!(self.lifecycle.value, Lifecycle::Ended(_)) {
            return Badge::Ended;
        }
        if self.osc_blocked {
            return Badge::NeedsInput(1);
        }
        match self.activity.value {
            Activity::Working => Badge::Working,
            Activity::Error => Badge::Error,
            Activity::AwaitingPrompt => {
                if self.correlation.response_for_prompt {
                    Badge::ResponseObserved
                } else {
                    Badge::Ready
                }
            }
        }
    }

    pub fn acknowledge(&mut self, attention_id: Uuid, unix_ms: u64) -> bool {
        let Some(attention) = self.attention.get_mut(&attention_id) else {
            return false;
        };
        if attention.acknowledged_unix_ms.is_some() {
            return false;
        }
        attention.acknowledged_unix_ms = Some(unix_ms);
        true
    }

    pub fn clear_osc_notification(&mut self, attention_id: Uuid, unix_ms: u64) -> bool {
        let acked = self.acknowledge(attention_id, unix_ms);
        let cleared_response = std::mem::replace(&mut self.correlation.response_for_prompt, false);
        acked || cleared_response
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_app_id_validation() {
        assert_eq!(
            normalize_app_id("  Aider-CLI_2 ").as_deref(),
            Some("aider-cli_2")
        );
        assert!(normalize_app_id("aider-cli_2").is_some());
        assert!(normalize_app_id("").is_none());
        assert!(normalize_app_id("a\nb").is_none());
        assert!(normalize_app_id("a.b").is_none());
        assert!(normalize_app_id("bad/id").is_none());
        assert!(normalize_app_id(&"a".repeat(64)).is_some());
        assert!(normalize_app_id(&"x".repeat(65)).is_none());
    }
}
