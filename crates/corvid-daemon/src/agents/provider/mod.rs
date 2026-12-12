#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;

use corvid_core::agent::Provider;
use corvid_protocol::wire::AgentProvider;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use unix::{agent_environment, installed_program, installed_program_by_name};

pub(crate) fn from_wire(raw: i32) -> Option<Provider> {
    match AgentProvider::try_from(raw).ok()? {
        AgentProvider::Claude => Some(Provider::Claude),
        AgentProvider::Codex => Some(Provider::Codex),
        AgentProvider::Antigravity => Some(Provider::Antigravity),
        AgentProvider::Terminal | AgentProvider::Unspecified => None,
    }
}

pub(crate) const fn program(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "claude",
        Provider::Codex => "codex",
        Provider::Antigravity => "agy",
        Provider::Terminal => "",
        #[allow(unreachable_patterns)]
        _ => "claude",
    }
}
