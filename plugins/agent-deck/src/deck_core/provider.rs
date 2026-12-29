use crate::deck_core::model::DeckRun;

/// Display label for a projected run, preferring an explicit resolved override.
pub fn run_display_name<'a>(run: &'a DeckRun, resolved_name: Option<&'a str>) -> &'a str {
    if let Some(name) = resolved_name.map(str::trim).filter(|name| !name.is_empty()) {
        return name;
    }
    if let Some(name) = known_display_name(run.provider_id.as_deref()) {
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

/// Returns the canonical display name for a known built-in provider ID or a
/// non-generic extensible `provider_id` (excluding `"terminal"`).
pub fn known_display_name(provider_id: Option<&str>) -> Option<&str> {
    let trimmed = provider_id.map(str::trim).filter(|id| !id.is_empty())?;
    if trimmed.eq_ignore_ascii_case("terminal") {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("claude") {
        Some("Claude")
    } else if trimmed.eq_ignore_ascii_case("codex") {
        Some("Codex")
    } else if trimmed.eq_ignore_ascii_case("antigravity") {
        Some("Antigravity")
    } else {
        Some(trimmed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_all_agent_providers_and_unknown_ids() {
        assert_eq!(known_display_name(Some("claude")), Some("Claude"));
        assert_eq!(known_display_name(Some("codex")), Some("Codex"));
        assert_eq!(known_display_name(Some("antigravity")), Some("Antigravity"));
        assert_eq!(known_display_name(Some("aider")), Some("aider"));
        assert_eq!(known_display_name(Some("terminal")), None);
        assert_eq!(known_display_name(Some("  ")), None);
        assert_eq!(known_display_name(None), None);
    }

    #[test]
    fn run_display_name_follows_precedence_and_ignores_blank_overrides() {
        use corvid_plugin_sdk::{ProgramPhase, ProgramStatusSummary, ProgramWaitKind};

        let mut run = DeckRun::default();
        assert_eq!(run_display_name(&run, None), "Agent");
        assert_eq!(run_display_name(&run, Some("   ")), "Agent");

        run.session_title = Some("  build  ".into());
        assert_eq!(run_display_name(&run, None), "build");

        run.program_status = Some(ProgramStatusSummary {
            phase: ProgramPhase::Unspecified,
            wait_kind: ProgramWaitKind::Unspecified,
            progress: None,
            app: "cargo".into(),
            title: String::new(),
            message: String::new(),
            osc_7501: false,
            session_id: None,
        });
        assert_eq!(run_display_name(&run, None), "cargo");

        run.provider_id = Some("aider".into());
        assert_eq!(run_display_name(&run, None), "aider");

        run.provider_id = Some("claude".into());
        assert_eq!(run_display_name(&run, None), "Claude");
        assert_eq!(
            run_display_name(&run, Some("  Custom Claude  ")),
            "Custom Claude"
        );
    }
}
