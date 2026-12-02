#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::path::PathBuf;

use corvid_core::agent::Provider;
use corvid_protocol::wire::AgentProvider;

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

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn installed_program(provider: Provider) -> Option<PathBuf> {
    let name = program(provider);
    if name.is_empty() {
        return None;
    }
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111) != 0)
}
