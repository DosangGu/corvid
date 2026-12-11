use std::time::{Duration, SystemTime, UNIX_EPOCH};

use corvid_presentation::ipc::{Display, Link};
use corvid_protocol::wire::{
    AgentBadge, AgentCollection, CompanionConnection, EvidenceConfidence, PresentedBinding,
    PresentedRun, PresentedSlot, ProgramPhase, PromptObservation, RunAvailability,
};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusColor {
    Muted,
    Working,
    Attention,
    Response,
    Error,
}

pub fn badge(raw: i32) -> (&'static str, StatusColor) {
    match AgentBadge::try_from(raw) {
        Ok(AgentBadge::Working) => ("Working", StatusColor::Working),
        Ok(AgentBadge::NeedsInput) => ("Needs input", StatusColor::Attention),
        Ok(AgentBadge::ResponseObserved) => ("New response", StatusColor::Response),
        Ok(AgentBadge::Ready) => ("Ready", StatusColor::Muted),
        Ok(AgentBadge::Interrupted) => ("Interrupted", StatusColor::Attention),
        Ok(AgentBadge::Error) => ("Error", StatusColor::Error),
        Ok(AgentBadge::Ended) => ("Ended", StatusColor::Muted),
        _ => ("Unknown", StatusColor::Muted),
    }
}

pub fn availability_label(
    availability: Option<RunAvailability>,
    cached: bool,
) -> Option<&'static str> {
    match availability {
        Some(RunAvailability::Available) => cached.then_some("Cached"),
        Some(RunAvailability::Historical) => Some("Historical"),
        Some(RunAvailability::Offline) => Some("Offline"),
        _ => Some("Check needed"),
    }
}

pub fn prompt_detail(run: &PresentedRun) -> Option<PromptObservation> {
    if matches!(
        AgentBadge::try_from(run.last_badge),
        Ok(AgentBadge::Unknown | AgentBadge::Unspecified)
    ) && run.collection == AgentCollection::Healthy as i32
        && run.pending_requests == 0
        && run.unverified_requests == 0
    {
        PromptObservation::try_from(run.prompt_observation).ok()
    } else {
        None
    }
}

pub fn working_with_unverified_input(run: &PresentedRun, cached: bool) -> bool {
    availability_label(RunAvailability::try_from(run.availability).ok(), cached).is_none()
        && run.pending_requests == 0
        && run.unverified_requests > 0
        && run.collection == AgentCollection::Healthy as i32
        && PromptObservation::try_from(run.prompt_observation)
            .is_ok_and(PromptObservation::confirms_execution)
}

pub fn status(run: &PresentedRun, cached: bool) -> (&'static str, StatusColor) {
    if let Some(label) =
        availability_label(RunAvailability::try_from(run.availability).ok(), cached)
    {
        return (label, StatusColor::Muted);
    }
    if working_with_unverified_input(run, cached) {
        return ("Check terminal · Working", StatusColor::Attention);
    }
    if run.pending_requests == 0 && run.unverified_requests > 0 {
        if run.collection == AgentCollection::Healthy as i32
            && run.prompt_observation == PromptObservation::Responded as i32
        {
            return ("Check terminal · New response", StatusColor::Attention);
        }
        return ("Check terminal", StatusColor::Attention);
    }
    if run.pending_requests == 0
        && let Some(status) = run
            .program_status
            .as_ref()
            .filter(|status| status.phase() == ProgramPhase::Blocked)
    {
        return (status.label(), StatusColor::Attention);
    }
    match prompt_detail(run) {
        Some(PromptObservation::Submitted) => ("Working (inferred)", StatusColor::Working),
        Some(PromptObservation::Responded) => badge(AgentBadge::ResponseObserved as i32),
        Some(observation) if observation.confirms_execution() => badge(AgentBadge::Working as i32),
        _ if matches!(
            AgentBadge::try_from(run.last_badge),
            Ok(AgentBadge::Unknown | AgentBadge::Unspecified)
        ) =>
        {
            run.program_status.as_ref().map_or_else(
                || badge(run.last_badge),
                |status| (status.label(), StatusColor::Muted),
            )
        }
        _ => badge(run.last_badge),
    }
}

pub fn evidence_label(run: &PresentedRun) -> &'static str {
    if run.collection == AgentCollection::Healthy as i32 {
        match PromptObservation::try_from(run.prompt_observation).unwrap_or_default() {
            PromptObservation::Submitted => return "Prompt submission observed",
            PromptObservation::Responded => return "Response observed for this prompt",
            PromptObservation::ModelRequested => return "Model request observed",
            PromptObservation::ModelAttemptFinished => return "Model request attempt finished",
            PromptObservation::ToolExecuted => return "Tool execution observed",
            PromptObservation::Unspecified => {}
        }
    }
    match AgentCollection::try_from(run.collection) {
        Ok(AgentCollection::Healthy) => match EvidenceConfidence::try_from(run.confidence) {
            Ok(EvidenceConfidence::Confirmed) => "Confirmed evidence",
            Ok(EvidenceConfidence::Inferred) => "Inferred evidence",
            _ => "Uncertain evidence",
        },
        Ok(AgentCollection::GapDetected) => "Collection gap",
        Ok(AgentCollection::Degraded) => "Collection degraded",
        Ok(AgentCollection::Unsupported) => "Unsupported collection",
        Ok(AgentCollection::NotRegistered) => "Session hook not received",
        _ => "Collection unavailable",
    }
}

pub fn sanitize_display_text(text: &str) -> String {
    corvid_core::layout::sanitize_for_terminal_display(text, None)
}

pub fn card_title(run: &PresentedRun) -> String {
    run.session_title
        .as_deref()
        .map(sanitize_display_text)
        .map(|title| title.trim().to_owned())
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| "Untitled".to_owned())
}

pub fn placement_label(slot: Option<&PresentedSlot>) -> String {
    match slot.filter(|slot| slot.revision != 0) {
        Some(slot) => format!(
            "Slot {:02} · {}",
            slot.slot_id,
            if slot.pinned { "Pinned" } else { "Unpinned" },
        ),
        None => "Queued · No slot assigned".into(),
    }
}

pub fn observation_age(observed_unix_ms: u64) -> Option<String> {
    let now_unix_ms = u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_millis(),
    )
    .ok()?;
    observation_age_from(observed_unix_ms, now_unix_ms)
}

pub fn observation_age_from(observed_unix_ms: u64, now_unix_ms: u64) -> Option<String> {
    let seconds = Duration::from_millis(now_unix_ms.checked_sub(observed_unix_ms)?).as_secs();
    let (scale, unit) = [(86_400, "d"), (3600, "h"), (60, "m"), (1, "s")]
        .into_iter()
        .find(|&(scale, _)| seconds >= scale)
        .unwrap_or((1, "s"));
    Some(format!("{}{unit}", seconds / scale))
}

pub fn connection_text(display: &Display) -> Option<&'static str> {
    Some(match display.link {
        Link::Connecting => "Connecting to agents…",
        Link::Unavailable => "Agent monitor unavailable",
        Link::Incompatible => "Update Corvid to reconnect",
        Link::Online => match display
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.data.connection)
        {
            Some(value) => match CompanionConnection::try_from(value) {
                Ok(CompanionConnection::Ready)
                    if display
                        .snapshot
                        .as_ref()
                        .and_then(|snapshot| snapshot.generation())
                        .is_some() =>
                {
                    return None;
                }
                Ok(CompanionConnection::Connecting) => "Connecting to host…",
                Ok(CompanionConnection::Syncing) => "Synchronizing agents…",
                Ok(CompanionConnection::Offline) => "Host disconnected",
                Ok(CompanionConnection::Incompatible) => "Update Corvid on the host to reconnect",
                Ok(CompanionConnection::Error) => "Could not connect to host",
                _ => "Waiting for agent status…",
            },
            None => "Loading agents…",
        },
    })
}

pub fn binding_label(binding: &PresentedBinding) -> String {
    let client = Uuid::parse_str(&binding.client_id)
        .map_or_else(|_| "unknown client".to_owned(), |id| id.to_string());
    match &binding.wezterm {
        Some(location) => format!(
            "{} · WezTerm {} / window {} / pane {}",
            client, location.gui_pid, location.window_id, location.pane_id
        ),
        None => format!("{client} · Manual switch"),
    }
}

pub fn short_id(id: &str) -> String {
    Uuid::parse_str(id)
        .map(|id| id.as_hyphenated().to_string()[..8].to_owned())
        .unwrap_or_else(|_| "unknown ID".to_owned())
}

pub fn safe_code(code: &str) -> bool {
    (1..=64).contains(&code.len())
        && code
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_presentation::model::Snapshot;
    use corvid_protocol::wire::{
        PresentationSlots, ProgramStatus, ProgramWaitKind, WezTermLocation,
    };

    fn available(badge: AgentBadge) -> PresentedRun {
        PresentedRun {
            availability: RunAvailability::Available as i32,
            last_badge: badge as i32,
            ..Default::default()
        }
    }

    #[test]
    fn app_status_is_passive_and_a_recovered_prompt_updates_an_uncertain_card() {
        let mut run = available(AgentBadge::Unknown);
        run.collection = AgentCollection::GapDetected as i32;
        run.program_status = Some(ProgramStatus {
            phase: ProgramPhase::Blocked as i32,
            wait_kind: ProgramWaitKind::Auth as i32,
            ..Default::default()
        });
        assert_eq!(
            status(&run, false),
            ("App waiting for login", StatusColor::Attention)
        );
        run.last_badge = AgentBadge::NeedsInput as i32;
        run.pending_requests = 1;
        assert_eq!(status(&run, false), ("Needs input", StatusColor::Attention));
        run.pending_requests = 0;
        run.last_badge = AgentBadge::Unknown as i32;
        run.unverified_requests = 1;
        run.collection = AgentCollection::Healthy as i32;
        run.prompt_observation = PromptObservation::Responded as i32;
        assert_eq!(
            status(&run, false),
            ("Check terminal · New response", StatusColor::Attention)
        );
    }

    #[test]
    fn blocked_program_status_surfaces_attention_when_working_without_pending_requests() {
        let mut run = available(AgentBadge::Working);
        run.collection = AgentCollection::Healthy as i32;
        run.program_status = Some(ProgramStatus {
            phase: ProgramPhase::Blocked as i32,
            wait_kind: ProgramWaitKind::Permission as i32,
            app: "claude".to_owned(),
            ..Default::default()
        });
        assert_eq!(
            status(&run, false),
            ("App waiting for permission", StatusColor::Attention)
        );

        run.pending_requests = 1;
        assert_eq!(status(&run, false), ("Working", StatusColor::Working));
    }

    #[test]
    fn live_prompt_observations_fill_unknown_status_until_stronger_evidence_arrives() {
        let mut run = available(AgentBadge::Unknown);
        run.collection = AgentCollection::Healthy as i32;

        run.prompt_observation = PromptObservation::Submitted as i32;
        assert_eq!(
            status(&run, false),
            ("Working (inferred)", StatusColor::Working)
        );

        for observation in [
            PromptObservation::ModelRequested,
            PromptObservation::ModelAttemptFinished,
            PromptObservation::ToolExecuted,
        ] {
            run.prompt_observation = observation as i32;
            assert_eq!(status(&run, false), ("Working", StatusColor::Working));
        }

        run.prompt_observation = PromptObservation::Responded as i32;
        assert_eq!(status(&run, false), ("New response", StatusColor::Response));

        run.last_badge = AgentBadge::NeedsInput as i32;
        assert_eq!(status(&run, false), ("Needs input", StatusColor::Attention));
    }

    #[test]
    fn only_observed_responses_use_the_completion_color() {
        let mut observed = available(AgentBadge::ResponseObserved);
        observed.collection = AgentCollection::Healthy as i32;
        observed.confidence = EvidenceConfidence::Confirmed as i32;
        assert_eq!(
            status(&observed, false),
            ("New response", StatusColor::Response)
        );
        assert_eq!(status(&observed, true), ("Cached", StatusColor::Muted));

        let mut ready = available(AgentBadge::Ready);
        ready.collection = AgentCollection::Healthy as i32;
        ready.confidence = EvidenceConfidence::Confirmed as i32;
        assert_eq!(status(&ready, false), ("Ready", StatusColor::Muted));
    }

    #[test]
    fn unavailable_observations_never_show_live_status_colors() {
        for (availability, label) in [
            (RunAvailability::Historical, "Historical"),
            (RunAvailability::Offline, "Offline"),
            (RunAvailability::CheckNeeded, "Check needed"),
        ] {
            let mut run = available(AgentBadge::NeedsInput);
            run.availability = availability as i32;
            assert_eq!(status(&run, false), (label, StatusColor::Muted));
        }

        let mut cached = available(AgentBadge::Working);
        cached.availability = RunAvailability::Available as i32;
        assert_eq!(status(&cached, true), ("Cached", StatusColor::Muted));
    }

    #[test]
    fn unverified_requests_override_an_observed_response() {
        let mut run = available(AgentBadge::ResponseObserved);
        run.collection = AgentCollection::Healthy as i32;
        run.prompt_observation = PromptObservation::Responded as i32;
        run.unverified_requests = 1;
        assert_eq!(
            status(&run, false),
            ("Check terminal · New response", StatusColor::Attention)
        );
    }

    #[test]
    fn confirmed_work_is_visible_alongside_unverified_input_only_on_live_cards() {
        let mut run = available(AgentBadge::Unknown);
        run.collection = AgentCollection::Healthy as i32;
        run.prompt_observation = PromptObservation::ToolExecuted as i32;
        run.unverified_requests = 1;
        assert_eq!(
            status(&run, false),
            ("Check terminal · Working", StatusColor::Attention)
        );
        assert!(working_with_unverified_input(&run, false));
        assert!(!working_with_unverified_input(&run, true));
        assert_eq!(evidence_label(&run), "Tool execution observed");

        run.last_badge = AgentBadge::NeedsInput as i32;
        run.pending_requests = 1;
        assert_eq!(status(&run, false), ("Needs input", StatusColor::Attention));
        assert!(!working_with_unverified_input(&run, false));
    }

    #[test]
    fn unknown_badge_has_neutral_fallback() {
        let mut run = available(AgentBadge::Unknown);
        run.last_badge = i32::MAX;
        assert_eq!(status(&run, false), ("Unknown", StatusColor::Muted));
    }

    #[test]
    fn card_title_falls_back_to_untitled_for_missing_or_blank_titles() {
        let mut run = available(AgentBadge::Ready);
        assert_eq!(card_title(&run), "Untitled");
        run.session_title = Some("   ".into());
        assert_eq!(card_title(&run), "Untitled");
        run.session_title = Some("  Fix auth bug  ".into());
        assert_eq!(card_title(&run), "Fix auth bug");
        run.session_title = Some(" \u{202e}Fix\x1b[31m\n auth\u{2066} ".into());
        assert_eq!(card_title(&run), "Fix[31m auth");
        assert_eq!(sanitize_display_text("a\x00\u{202e}b"), "ab");
    }

    #[test]
    fn degraded_recovered_runs_show_recovered_status_unless_unverified() {
        let mut ready = available(AgentBadge::Ready);
        ready.collection = AgentCollection::Degraded as i32;
        ready.confidence = EvidenceConfidence::Inferred as i32;
        assert_eq!(status(&ready, false).0, "Ready");
        assert_eq!(evidence_label(&ready), "Collection degraded");

        let mut working = available(AgentBadge::Working);
        working.collection = AgentCollection::Degraded as i32;
        working.prompt_observation = PromptObservation::ModelRequested as i32;
        assert_eq!(status(&working, false).0, "Working");

        let mut responded = available(AgentBadge::ResponseObserved);
        responded.collection = AgentCollection::Degraded as i32;
        responded.prompt_observation = PromptObservation::Responded as i32;
        assert_eq!(status(&responded, false).0, "New response");

        let mut unverified = available(AgentBadge::Unknown);
        unverified.collection = AgentCollection::Degraded as i32;
        unverified.unverified_requests = 1;
        assert_eq!(status(&unverified, false).0, "Check terminal");
    }

    #[test]
    fn badge_maps_every_wire_variant_and_unknown_values() {
        assert_eq!(
            badge(AgentBadge::Working as i32),
            ("Working", StatusColor::Working)
        );
        assert_eq!(
            badge(AgentBadge::NeedsInput as i32),
            ("Needs input", StatusColor::Attention)
        );
        assert_eq!(
            badge(AgentBadge::ResponseObserved as i32),
            ("New response", StatusColor::Response)
        );
        assert_eq!(
            badge(AgentBadge::Ready as i32),
            ("Ready", StatusColor::Muted)
        );
        assert_eq!(
            badge(AgentBadge::Interrupted as i32),
            ("Interrupted", StatusColor::Attention)
        );
        assert_eq!(
            badge(AgentBadge::Error as i32),
            ("Error", StatusColor::Error)
        );
        assert_eq!(
            badge(AgentBadge::Ended as i32),
            ("Ended", StatusColor::Muted)
        );
        assert_eq!(
            badge(AgentBadge::Unspecified as i32),
            ("Unknown", StatusColor::Muted)
        );
        assert_eq!(
            badge(AgentBadge::Unknown as i32),
            ("Unknown", StatusColor::Muted)
        );
        assert_eq!(badge(i32::MAX), ("Unknown", StatusColor::Muted));
    }

    #[test]
    fn availability_label_distinguishes_live_cached_historical_offline_and_unknown() {
        assert_eq!(
            availability_label(Some(RunAvailability::Available), false),
            None
        );
        assert_eq!(
            availability_label(Some(RunAvailability::Available), true),
            Some("Cached")
        );
        assert_eq!(
            availability_label(Some(RunAvailability::Historical), false),
            Some("Historical")
        );
        assert_eq!(
            availability_label(Some(RunAvailability::Offline), false),
            Some("Offline")
        );
        assert_eq!(
            availability_label(Some(RunAvailability::CheckNeeded), false),
            Some("Check needed")
        );
        assert_eq!(
            availability_label(Some(RunAvailability::Unspecified), false),
            Some("Check needed")
        );
        assert_eq!(availability_label(None, false), Some("Check needed"));
    }

    #[test]
    fn prompt_detail_only_applies_to_healthy_unknown_runs_without_pending_or_unverified_requests() {
        let mut run = available(AgentBadge::Unknown);
        run.collection = AgentCollection::Healthy as i32;
        run.prompt_observation = PromptObservation::ToolExecuted as i32;
        assert_eq!(prompt_detail(&run), Some(PromptObservation::ToolExecuted));

        run.pending_requests = 1;
        assert_eq!(prompt_detail(&run), None);
        run.pending_requests = 0;

        run.unverified_requests = 1;
        assert_eq!(prompt_detail(&run), None);
        run.unverified_requests = 0;

        run.collection = AgentCollection::Degraded as i32;
        assert_eq!(prompt_detail(&run), None);
        run.collection = AgentCollection::Healthy as i32;

        run.last_badge = AgentBadge::Working as i32;
        assert_eq!(prompt_detail(&run), None);
        run.last_badge = AgentBadge::Unknown as i32;

        run.prompt_observation = i32::MAX;
        assert_eq!(prompt_detail(&run), None);
    }

    #[test]
    fn evidence_label_covers_all_prompt_observations_confidence_and_collection_states() {
        let mut run = available(AgentBadge::Ready);
        run.collection = AgentCollection::Healthy as i32;
        for (obs, expected) in [
            (PromptObservation::Submitted, "Prompt submission observed"),
            (
                PromptObservation::Responded,
                "Response observed for this prompt",
            ),
            (PromptObservation::ModelRequested, "Model request observed"),
            (
                PromptObservation::ModelAttemptFinished,
                "Model request attempt finished",
            ),
            (PromptObservation::ToolExecuted, "Tool execution observed"),
        ] {
            run.prompt_observation = obs as i32;
            assert_eq!(evidence_label(&run), expected);
        }

        run.prompt_observation = PromptObservation::Unspecified as i32;
        run.confidence = EvidenceConfidence::Confirmed as i32;
        assert_eq!(evidence_label(&run), "Confirmed evidence");
        run.confidence = EvidenceConfidence::Inferred as i32;
        assert_eq!(evidence_label(&run), "Inferred evidence");
        run.confidence = EvidenceConfidence::Unspecified as i32;
        assert_eq!(evidence_label(&run), "Uncertain evidence");

        for (collection, expected) in [
            (AgentCollection::GapDetected as i32, "Collection gap"),
            (AgentCollection::Degraded as i32, "Collection degraded"),
            (
                AgentCollection::Unsupported as i32,
                "Unsupported collection",
            ),
            (
                AgentCollection::NotRegistered as i32,
                "Session hook not received",
            ),
            (i32::MAX, "Collection unavailable"),
        ] {
            run.collection = collection;
            assert_eq!(evidence_label(&run), expected);
        }
    }

    #[test]
    fn placement_label_formats_pinned_unpinned_zero_revision_and_none() {
        assert_eq!(placement_label(None), "Queued · No slot assigned");
        assert_eq!(
            placement_label(Some(&PresentedSlot {
                slot_id: 2,
                revision: 0,
                pinned: true,
                ..Default::default()
            })),
            "Queued · No slot assigned"
        );
        assert_eq!(
            placement_label(Some(&PresentedSlot {
                slot_id: 3,
                revision: 1,
                pinned: true,
                ..Default::default()
            })),
            "Slot 03 · Pinned"
        );
        assert_eq!(
            placement_label(Some(&PresentedSlot {
                slot_id: 3,
                revision: 1,
                pinned: false,
                ..Default::default()
            })),
            "Slot 03 · Unpinned"
        );
    }

    #[test]
    fn connection_text_maps_all_link_and_companion_connection_states() {
        let base_display = |link, snapshot| Display {
            link,
            snapshot,
            ..Default::default()
        };
        assert_eq!(
            connection_text(&base_display(Link::Connecting, None)),
            Some("Connecting to agents…")
        );
        assert_eq!(
            connection_text(&base_display(Link::Unavailable, None)),
            Some("Agent monitor unavailable")
        );
        assert_eq!(
            connection_text(&base_display(Link::Incompatible, None)),
            Some("Update Corvid to reconnect")
        );
        assert_eq!(
            connection_text(&base_display(Link::Online, None)),
            Some("Loading agents…")
        );

        let snap = |conn, control_generation: Option<String>| {
            std::sync::Arc::new(Snapshot {
                link: Uuid::nil(),
                host: Uuid::nil(),
                page: 0,
                data: PresentationSlots {
                    connection: conn as i32,
                    control_generation,
                    ..Default::default()
                },
                #[cfg(windows)]
                can_pair_wezterm: false,
            })
        };
        assert_eq!(
            connection_text(&base_display(
                Link::Online,
                Some(snap(
                    CompanionConnection::Ready,
                    Some(Uuid::new_v4().to_string())
                ))
            )),
            None
        );
        assert_eq!(
            connection_text(&base_display(
                Link::Online,
                Some(snap(CompanionConnection::Ready, None))
            )),
            Some("Waiting for agent status…")
        );
        assert_eq!(
            connection_text(&base_display(
                Link::Online,
                Some(snap(CompanionConnection::Connecting, None))
            )),
            Some("Connecting to host…")
        );
        assert_eq!(
            connection_text(&base_display(
                Link::Online,
                Some(snap(CompanionConnection::Syncing, None))
            )),
            Some("Synchronizing agents…")
        );
        assert_eq!(
            connection_text(&base_display(
                Link::Online,
                Some(snap(CompanionConnection::Offline, None))
            )),
            Some("Host disconnected")
        );
        assert_eq!(
            connection_text(&base_display(
                Link::Online,
                Some(snap(CompanionConnection::Incompatible, None))
            )),
            Some("Update Corvid on the host to reconnect")
        );
        assert_eq!(
            connection_text(&base_display(
                Link::Online,
                Some(snap(CompanionConnection::Error, None))
            )),
            Some("Could not connect to host")
        );
    }

    #[test]
    fn binding_label_formats_wezterm_manual_and_invalid_client_ids() {
        let valid_id = Uuid::new_v4().to_string();
        assert_eq!(
            binding_label(&PresentedBinding {
                client_id: valid_id.clone(),
                wezterm: None,
                ..Default::default()
            }),
            format!("{valid_id} · Manual switch")
        );
        assert_eq!(
            binding_label(&PresentedBinding {
                client_id: "not-a-uuid".into(),
                wezterm: Some(WezTermLocation {
                    gui_pid: 10,
                    window_id: 2,
                    pane_id: 7,
                    ..Default::default()
                }),
                ..Default::default()
            }),
            "unknown client · WezTerm 10 / window 2 / pane 7"
        );
    }

    #[test]
    fn short_id_and_safe_code_validate_bounds_and_characters() {
        let id = Uuid::parse_str("12345678-1234-5678-1234-567812345678").unwrap();
        assert_eq!(short_id(&id.to_string()), "12345678");
        assert_eq!(short_id("bad"), "unknown ID");

        assert!(!safe_code(""));
        assert!(safe_code(&"a_1".repeat(21)));
        assert!(!safe_code(&"a".repeat(65)));
        assert!(!safe_code("bad-code"));
        assert!(!safe_code("bad code"));
    }

    #[test]
    fn observation_age_from_formats_seconds_minutes_hours_days_and_future_timestamps() {
        assert_eq!(observation_age_from(10_000, 10_000), Some("0s".into()));
        assert_eq!(observation_age_from(1_000, 60_000), Some("59s".into()));
        assert_eq!(observation_age_from(0, 60_000), Some("1m".into()));
        assert_eq!(observation_age_from(0, 3_600_000), Some("1h".into()));
        assert_eq!(observation_age_from(0, 86_400_000), Some("1d".into()));
        assert_eq!(observation_age_from(2_000, 1_000), None);
    }
}
