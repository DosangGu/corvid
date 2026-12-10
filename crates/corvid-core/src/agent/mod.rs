//! Provider-independent state derived from terminal OSC observations.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Default)]
struct Correlation {
    response_for_prompt: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Claude,
    Codex,
    Antigravity,
    Terminal,
    #[cfg(feature = "test-provider")]
    Fixture,
    #[cfg(feature = "test-provider")]
    FixtureManual,
    #[cfg(feature = "test-provider")]
    FixtureUnverified,
}

impl Provider {
    pub const LAUNCHABLE: &[Self] = &[Self::Antigravity, Self::Claude, Self::Codex];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
            Self::Antigravity => "Antigravity",
            Self::Terminal => "Terminal",
            #[cfg(feature = "test-provider")]
            Self::Fixture => "Fixture",
            #[cfg(feature = "test-provider")]
            Self::FixtureManual => "Fixture Manual",
            #[cfg(feature = "test-provider")]
            Self::FixtureUnverified => "Fixture Unverified",
        }
    }
}

/// Extensible provider identifier (`[a-z0-9_-]`, 1..=64 ASCII bytes).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProviderId(String);

impl ProviderId {
    pub const CLAUDE: &'static str = "claude";
    pub const CODEX: &'static str = "codex";
    pub const ANTIGRAVITY: &'static str = "antigravity";
    pub const TERMINAL: &'static str = "terminal";

    pub fn parse(raw: &str) -> Option<Self> {
        let normalized = raw.trim().to_ascii_lowercase();
        Self::is_valid(&normalized).then_some(Self(normalized))
    }

    pub fn is_valid(raw: &str) -> bool {
        !raw.is_empty()
            && raw.len() <= 64
            && raw
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn from_provider(provider: Provider) -> Self {
        let raw = match provider {
            Provider::Claude => Self::CLAUDE,
            Provider::Codex => Self::CODEX,
            Provider::Antigravity => Self::ANTIGRAVITY,
            Provider::Terminal => Self::TERMINAL,
            #[cfg(feature = "test-provider")]
            Provider::Fixture => "fixture",
            #[cfg(feature = "test-provider")]
            Provider::FixtureManual => "fixture_manual",
            #[cfg(feature = "test-provider")]
            Provider::FixtureUnverified => "fixture_unverified",
        };
        Self(raw.to_owned())
    }

    pub fn into_known_provider(&self) -> Option<Provider> {
        match self.0.as_str() {
            Self::CLAUDE => Some(Provider::Claude),
            Self::CODEX => Some(Provider::Codex),
            Self::ANTIGRAVITY => Some(Provider::Antigravity),
            Self::TERMINAL => Some(Provider::Terminal),
            #[cfg(feature = "test-provider")]
            "fixture" => Some(Provider::Fixture),
            #[cfg(feature = "test-provider")]
            "fixture_manual" => Some(Provider::FixtureManual),
            #[cfg(feature = "test-provider")]
            "fixture_unverified" => Some(Provider::FixtureUnverified),
            _ => None,
        }
    }
}

impl std::fmt::Display for ProviderId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for ProviderId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<Provider> for ProviderId {
    fn from(provider: Provider) -> Self {
        Self::from_provider(provider)
    }
}

pub mod catalog;
pub use catalog::{ProviderCatalog, ResolvedResumeSpec, ResumeSpecError, default_providers_dir};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderDescriptor {
    pub id: ProviderId,
    pub display_name: String,
    #[serde(default)]
    pub osc_app_names: Vec<String>,
    #[serde(default)]
    pub command_names: Vec<String>,
    #[serde(default)]
    pub launchable: bool,
    #[serde(default)]
    pub icon_hint: Option<String>,
    #[serde(default)]
    pub accent_color: Option<String>,
    #[serde(default)]
    pub launch_args: Vec<String>,
    #[serde(default)]
    pub resume_args: Vec<String>,
}

/// Validates a provider session identifier for safe storage and shell-free CLI resume.
pub fn valid_session_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256 && !id.starts_with('-') && !id.chars().any(char::is_control)
}

/// A provider conversation, independent of a process, pane, or daemon epoch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSessionKey {
    pub provider: Provider,
    pub provider_session_id: String,
}

impl AgentSessionKey {
    pub fn has_valid_id(&self) -> bool {
        valid_session_id(&self.provider_session_id)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    Confirmed,
    Inferred,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Launch,
    ProviderHook,
    ProviderNotify,
    ProcessProbe,
    ChildExit,
    Collector,
    TerminalOsc,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    pub source: Source,
    pub source_version: String,
    pub observed_unix_ms: u64,
    pub provider_unix_ms: Option<u64>,
    pub provider_event_id: Option<String>,
    pub confidence: Confidence,
    pub uncertainty: Option<String>,
    pub coverage_generation: u64,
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
    ContextEnded,
    ContextReplaced,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lifecycle {
    Live,
    Ended(EndReason),
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessLiveness {
    Running,
    Exited { code: Option<u32> },
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    Working,
    AwaitingPrompt,
    Interrupted,
    Error,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Collection {
    NotRegistered,
    Healthy,
    Degraded,
    GapDetected,
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestKind {
    Question,
    PlanApproval,
    Permission,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestStatus {
    Pending,
    Resolved,
    Cancelled,
    Unverified,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseOutcome {
    Observed,
    Interrupted,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Response {
    pub turn: Option<String>,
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
    pub request_id: Option<Uuid>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Badge {
    Ended,
    NeedsInput(usize),
    Unknown,
    Interrupted,
    Error,
    Working,
    ResponseObserved,
    Ready,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunIdentity {
    pub id: Uuid,
    pub terminal_id: Uuid,
    pub provider: Provider,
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
    pub fn new_osc(identity: RunIdentity, mut evidence: Evidence) -> Self {
        evidence.coverage_generation = 0;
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
                        turn: None,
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
                        turn: None,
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
                turn: None,
                outcome: ResponseOutcome::Observed,
            },
            &evidence,
        ));
        self.push_osc_attention(AttentionCause::Response, &evidence)
    }

    pub fn retire_osc(&mut self, evidence: Evidence) {
        self.osc_blocked = false;
        self.lifecycle = Observed::new(Lifecycle::Ended(EndReason::ProcessExited), &evidence);
        self.process = Observed::new(ProcessLiveness::Exited { code: None }, &evidence);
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
                request_id: None,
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
        if self.lifecycle.value == Lifecycle::Unknown
            || self.collection.value != Collection::Healthy
            || self.activity.evidence.confidence != Confidence::Confirmed
        {
            return Badge::Unknown;
        }
        match self.activity.value {
            Activity::Working => Badge::Working,
            Activity::Interrupted => Badge::Interrupted,
            Activity::Error => Badge::Error,
            Activity::AwaitingPrompt => {
                if self.correlation.response_for_prompt {
                    Badge::ResponseObserved
                } else {
                    Badge::Ready
                }
            }
            Activity::Unknown => Badge::Unknown,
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
    fn provider_id_parse_and_validation() {
        assert_eq!(
            ProviderId::parse("  Aider-CLI_2 ")
                .as_ref()
                .map(ProviderId::as_str),
            Some("aider-cli_2")
        );
        assert!(ProviderId::is_valid("aider-cli_2"));
        assert!(!ProviderId::is_valid("Aider"));
        assert!(!ProviderId::is_valid(""));
        assert!(!ProviderId::is_valid("a\nb"));
        assert!(!ProviderId::is_valid("a.b"));
        assert!(!ProviderId::is_valid(&"a".repeat(65)));
        assert!(ProviderId::is_valid(&"a".repeat(64)));
        assert!(ProviderId::parse("").is_none());
        assert!(ProviderId::parse("bad/id").is_none());
        assert!(ProviderId::parse(&"x".repeat(65)).is_none());
    }

    #[test]
    fn provider_id_round_trips_known_providers() {
        for provider in [
            Provider::Claude,
            Provider::Codex,
            Provider::Antigravity,
            Provider::Terminal,
        ] {
            let id = ProviderId::from_provider(provider);
            assert_eq!(id.into_known_provider(), Some(provider));
        }
        let custom = ProviderId::parse("gemini-cli").unwrap();
        assert_eq!(custom.into_known_provider(), None);
    }
}
