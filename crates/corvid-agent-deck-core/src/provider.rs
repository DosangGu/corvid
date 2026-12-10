use corvid_protocol::wire::{AgentProvider, PresentedRun};

/// Display label for a presented run, preferring an explicit resolved override.
pub fn run_display_name<'a>(run: &'a PresentedRun, resolved_name: Option<&'a str>) -> &'a str {
    if let Some(name) = resolved_name.map(str::trim).filter(|name| !name.is_empty()) {
        return name;
    }
    if let Some(name) = known_display_name_with_id(run.provider_id.as_deref(), run.provider) {
        return name;
    }
    if let Some(app) = run
        .program_status
        .as_ref()
        .map(|status| status.app.trim())
        .filter(|app| !app.is_empty())
    {
        return app;
    }
    if let Some(title) = run
        .session_title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
    {
        return title;
    }
    "Agent"
}

/// Returns the canonical display name for a known provider wire value.
pub fn known_display_name(raw: i32) -> Option<&'static str> {
    match AgentProvider::try_from(raw).ok()? {
        AgentProvider::Claude => Some("Claude"),
        AgentProvider::Codex => Some("Codex"),
        AgentProvider::Antigravity => Some("Antigravity"),
        AgentProvider::Terminal | AgentProvider::Unspecified => None,
    }
}

/// Returns the display name for a provider wire value, falling back to `"Agent"`.
pub fn display_name(raw: i32) -> &'static str {
    known_display_name(raw).unwrap_or("Agent")
}

/// Returns the canonical display name for a known provider wire value, or a
/// non-generic extensible `provider_id` (excluding `"terminal"`).
pub fn known_display_name_with_id(provider_id: Option<&str>, raw: i32) -> Option<&str> {
    if let Some(name) = known_display_name(raw) {
        return Some(name);
    }
    provider_id
        .map(str::trim)
        .filter(|id| !id.is_empty() && *id != "terminal")
}

/// Returns the display name for a provider wire value and optional `provider_id`,
/// falling back to `"Agent"`.
pub fn display_name_with_id(provider_id: Option<&str>, raw: i32) -> &str {
    known_display_name_with_id(provider_id, raw).unwrap_or("Agent")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_all_agent_providers_and_unknown_wire_values() {
        assert_eq!(
            known_display_name(AgentProvider::Claude as i32),
            Some("Claude")
        );
        assert_eq!(
            known_display_name(AgentProvider::Codex as i32),
            Some("Codex")
        );
        assert_eq!(
            known_display_name(AgentProvider::Antigravity as i32),
            Some("Antigravity")
        );
        assert_eq!(known_display_name(AgentProvider::Unspecified as i32), None);
        assert_eq!(known_display_name(AgentProvider::Terminal as i32), None);
        assert_eq!(known_display_name(99), None);

        assert_eq!(display_name(AgentProvider::Claude as i32), "Claude");
        assert_eq!(display_name(AgentProvider::Codex as i32), "Codex");
        assert_eq!(
            display_name(AgentProvider::Antigravity as i32),
            "Antigravity"
        );
        assert_eq!(display_name(AgentProvider::Unspecified as i32), "Agent");
        assert_eq!(display_name(99), "Agent");
    }

    #[test]
    fn resolves_extensible_provider_id_when_wire_enum_is_terminal() {
        assert_eq!(
            known_display_name_with_id(Some("aider"), AgentProvider::Terminal as i32),
            Some("aider")
        );
        assert_eq!(
            known_display_name_with_id(Some("terminal"), AgentProvider::Terminal as i32),
            None
        );
        assert_eq!(
            known_display_name_with_id(None, AgentProvider::Terminal as i32),
            None
        );
        assert_eq!(
            display_name_with_id(Some("aider"), AgentProvider::Terminal as i32),
            "aider"
        );
        assert_eq!(
            display_name_with_id(Some("terminal"), AgentProvider::Terminal as i32),
            "Agent"
        );
        assert_eq!(
            display_name_with_id(Some("custom"), AgentProvider::Claude as i32),
            "Claude"
        );
    }

    #[test]
    fn run_display_name_follows_precedence_and_ignores_blank_overrides() {
        use corvid_protocol::wire::ProgramStatus;

        let mut run = PresentedRun {
            provider: AgentProvider::Terminal as i32,
            ..Default::default()
        };
        assert_eq!(run_display_name(&run, None), "Agent");
        assert_eq!(run_display_name(&run, Some("   ")), "Agent");

        run.session_title = Some("  build  ".into());
        assert_eq!(run_display_name(&run, None), "build");

        run.program_status = Some(ProgramStatus {
            app: "cargo".into(),
            ..Default::default()
        });
        assert_eq!(run_display_name(&run, None), "cargo");

        run.provider_id = Some("aider".into());
        assert_eq!(run_display_name(&run, None), "aider");

        run.provider = AgentProvider::Claude as i32;
        assert_eq!(run_display_name(&run, None), "Claude");
        assert_eq!(
            run_display_name(&run, Some("  Custom Claude  ")),
            "Custom Claude"
        );
    }
}
