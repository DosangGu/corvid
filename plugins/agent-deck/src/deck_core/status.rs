use std::time::{Duration, SystemTime, UNIX_EPOCH};

use corvid_ai_agents::intelligence::AgentBadge;
use corvid_plugin_sdk::{ProgramPhase, ProgramStatusSummary, ProgramWaitKind};
use uuid::Uuid;

use crate::deck_core::model::{ConnectionState, DeckRun, DeckSlot, Display, Link, RunAvailability};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusColor {
    Muted,
    Working,
    Attention,
    Response,
    Error,
}

pub fn badge(badge: AgentBadge) -> (&'static str, StatusColor) {
    match badge {
        AgentBadge::Working => ("Working", StatusColor::Working),
        AgentBadge::NeedsInput => ("Needs input", StatusColor::Attention),
        AgentBadge::ResponseObserved => ("New response", StatusColor::Response),
        AgentBadge::Ready => ("Ready", StatusColor::Muted),
        AgentBadge::Error => ("Error", StatusColor::Error),
        AgentBadge::Ended => ("Ended", StatusColor::Muted),
    }
}

pub fn availability_label(availability: RunAvailability, cached: bool) -> Option<&'static str> {
    match availability {
        RunAvailability::Available => cached.then_some("Cached"),
        RunAvailability::Historical => Some("Historical"),
        RunAvailability::Offline => Some("Offline"),
        RunAvailability::CheckNeeded => Some("Check needed"),
    }
}

pub fn program_status_label(status: &ProgramStatusSummary) -> &'static str {
    match (status.phase, status.wait_kind) {
        (ProgramPhase::Idle, _) => "App idle",
        (ProgramPhase::Working, _) => "App working",
        (ProgramPhase::Blocked, ProgramWaitKind::Permission) => "App waiting for permission",
        (ProgramPhase::Blocked, ProgramWaitKind::Question) => "App waiting for an answer",
        (ProgramPhase::Blocked, ProgramWaitKind::Auth) => "App waiting for login",
        (ProgramPhase::Blocked, _) => "App waiting",
        (ProgramPhase::Done, _) => "App finished",
        (ProgramPhase::Error, _) => "App error",
        (ProgramPhase::Unspecified, _) => "App status",
    }
}

pub fn program_status_summary(status: &ProgramStatusSummary) -> String {
    let mut text = program_status_label(status).to_owned();
    if let Some(progress) = status.progress.filter(|progress| *progress <= 100) {
        use std::fmt::Write as _;
        let _ = write!(text, " {progress}%");
    }
    text
}

pub fn program_status_detail(status: &ProgramStatusSummary) -> String {
    let mut text = program_status_summary(status);
    for part in [&status.title, &status.message] {
        if !part.is_empty() {
            text.push_str(" · ");
            text.push_str(part);
        }
    }
    if status.title.is_empty() && !status.app.is_empty() {
        text.push_str(" · ");
        text.push_str(&status.app);
    }
    text
}

pub fn status(run: &DeckRun, cached: bool) -> (&'static str, StatusColor) {
    if let Some(label) = availability_label(run.availability, cached) {
        return (label, StatusColor::Muted);
    }
    if run.pending_requests == 0 && run.unverified_requests > 0 {
        return ("Check terminal", StatusColor::Attention);
    }
    if run.pending_requests == 0
        && let Some(status) = run
            .program_status
            .as_ref()
            .filter(|status| status.phase == ProgramPhase::Blocked)
    {
        return (program_status_label(status), StatusColor::Attention);
    }
    badge(run.last_badge)
}

pub fn sanitize_display_text(text: &str) -> String {
    text.chars()
        .filter(|ch| {
            !ch.is_control()
                && !matches!(
                    ch,
                    '\u{061C}'
                        | '\u{200E}'
                        | '\u{200F}'
                        | '\u{202A}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}'
                )
        })
        .collect()
}

pub fn card_title(run: &DeckRun) -> String {
    run.session_title
        .as_deref()
        .map(sanitize_display_text)
        .map(|title| title.trim().to_owned())
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| "Untitled".to_owned())
}

pub fn placement_label(slot: Option<&DeckSlot>) -> String {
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

pub fn observation_age_next_refresh(observed_unix_ms: u64, now_unix_ms: u64) -> Option<Duration> {
    let elapsed_ms = now_unix_ms.checked_sub(observed_unix_ms)?;
    let scale_ms = [86_400_000, 3_600_000, 60_000]
        .into_iter()
        .find(|&scale| elapsed_ms >= scale)
        .unwrap_or(1_000);
    let remainder = elapsed_ms % scale_ms;
    Some(Duration::from_millis(scale_ms - remainder))
}

pub fn connection_text(display: &Display) -> Option<&'static str> {
    Some(match display.link {
        Link::Connecting => "Connecting to agents…",
        Link::Unavailable => "Agent service unavailable",
        Link::Incompatible => "Update Corvid to reconnect",
        Link::Online => match display
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.data.connection)
        {
            Some(ConnectionState::Ready)
                if display
                    .snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.generation())
                    .is_some() =>
            {
                return None;
            }
            Some(ConnectionState::Ready) => "Waiting for agent status…",
            Some(ConnectionState::Connecting) => "Connecting to host…",
            Some(ConnectionState::Offline) => "Host disconnected",
            Some(ConnectionState::Incompatible) => "Update Corvid on the host to reconnect",
            None => "Loading agents…",
        },
    })
}

pub fn short_id(id: &str) -> String {
    Uuid::parse_str(id)
        .map(|id| id.as_hyphenated().to_string()[..8].to_owned())
        .unwrap_or_else(|_| "unknown ID".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deck_core::model::{DeckSlots, Snapshot};

    fn available(last_badge: AgentBadge) -> DeckRun {
        DeckRun {
            availability: RunAvailability::Available,
            last_badge,
            ..Default::default()
        }
    }

    #[test]
    fn app_status_is_passive_and_unverified_requests_prompt_inspection() {
        let mut run = available(AgentBadge::Ready);
        run.program_status = Some(ProgramStatusSummary {
            phase: ProgramPhase::Blocked,
            wait_kind: ProgramWaitKind::Auth,
            progress: None,
            app: String::new(),
            title: String::new(),
            message: String::new(),
            osc_7501: false,
            session_id: None,
        });
        assert_eq!(
            status(&run, false),
            ("App waiting for login", StatusColor::Attention)
        );
        run.last_badge = AgentBadge::NeedsInput;
        run.pending_requests = 1;
        assert_eq!(status(&run, false), ("Needs input", StatusColor::Attention));
        run.pending_requests = 0;
        run.last_badge = AgentBadge::Ready;
        run.unverified_requests = 1;
        assert_eq!(
            status(&run, false),
            ("Check terminal", StatusColor::Attention)
        );
    }

    #[test]
    fn blocked_program_status_surfaces_attention_when_working_without_pending_requests() {
        let mut run = available(AgentBadge::Working);
        run.program_status = Some(ProgramStatusSummary {
            phase: ProgramPhase::Blocked,
            wait_kind: ProgramWaitKind::Permission,
            progress: None,
            app: "claude".to_owned(),
            title: String::new(),
            message: String::new(),
            osc_7501: false,
            session_id: None,
        });
        assert_eq!(
            status(&run, false),
            ("App waiting for permission", StatusColor::Attention)
        );

        run.pending_requests = 1;
        assert_eq!(status(&run, false), ("Working", StatusColor::Working));
    }

    #[test]
    fn only_observed_responses_use_the_completion_color() {
        let observed = available(AgentBadge::ResponseObserved);
        assert_eq!(
            status(&observed, false),
            ("New response", StatusColor::Response)
        );
        assert_eq!(status(&observed, true), ("Cached", StatusColor::Muted));

        let ready = available(AgentBadge::Ready);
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
            run.availability = availability;
            assert_eq!(status(&run, false), (label, StatusColor::Muted));
        }

        let cached = available(AgentBadge::Working);
        assert_eq!(status(&cached, true), ("Cached", StatusColor::Muted));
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
    fn badge_maps_every_variant() {
        assert_eq!(
            badge(AgentBadge::Working),
            ("Working", StatusColor::Working)
        );
        assert_eq!(
            badge(AgentBadge::NeedsInput),
            ("Needs input", StatusColor::Attention)
        );
        assert_eq!(
            badge(AgentBadge::ResponseObserved),
            ("New response", StatusColor::Response)
        );
        assert_eq!(badge(AgentBadge::Ready), ("Ready", StatusColor::Muted));
        assert_eq!(badge(AgentBadge::Error), ("Error", StatusColor::Error));
        assert_eq!(badge(AgentBadge::Ended), ("Ended", StatusColor::Muted));
    }

    #[test]
    fn availability_label_distinguishes_live_cached_historical_offline_and_unknown() {
        assert_eq!(availability_label(RunAvailability::Available, false), None);
        assert_eq!(
            availability_label(RunAvailability::Available, true),
            Some("Cached")
        );
        assert_eq!(
            availability_label(RunAvailability::Historical, false),
            Some("Historical")
        );
        assert_eq!(
            availability_label(RunAvailability::Offline, false),
            Some("Offline")
        );
        assert_eq!(
            availability_label(RunAvailability::CheckNeeded, false),
            Some("Check needed")
        );
    }

    #[test]
    fn placement_label_formats_pinned_unpinned_zero_revision_and_none() {
        assert_eq!(placement_label(None), "Queued · No slot assigned");
        assert_eq!(
            placement_label(Some(&DeckSlot {
                slot_id: 2,
                revision: 0,
                pinned: true,
                ..Default::default()
            })),
            "Queued · No slot assigned"
        );
        assert_eq!(
            placement_label(Some(&DeckSlot {
                slot_id: 3,
                revision: 1,
                pinned: true,
                ..Default::default()
            })),
            "Slot 03 · Pinned"
        );
        assert_eq!(
            placement_label(Some(&DeckSlot {
                slot_id: 3,
                revision: 1,
                pinned: false,
                ..Default::default()
            })),
            "Slot 03 · Unpinned"
        );
    }

    #[test]
    fn connection_text_maps_all_link_and_connection_states() {
        let base_display = |link, snapshot| Display { link, snapshot };
        assert_eq!(
            connection_text(&base_display(Link::Connecting, None)),
            Some("Connecting to agents…")
        );
        assert_eq!(
            connection_text(&base_display(Link::Unavailable, None)),
            Some("Agent service unavailable")
        );
        assert_eq!(
            connection_text(&base_display(Link::Incompatible, None)),
            Some("Update Corvid to reconnect")
        );
        assert_eq!(
            connection_text(&base_display(Link::Online, None)),
            Some("Loading agents…")
        );

        let snap = |connection, control_generation: Option<String>| {
            std::sync::Arc::new(Snapshot {
                link: Uuid::nil(),
                host: Uuid::nil(),
                page: 0,
                data: DeckSlots {
                    connection,
                    control_generation,
                    ..Default::default()
                },
            })
        };
        assert_eq!(
            connection_text(&base_display(
                Link::Online,
                Some(snap(
                    ConnectionState::Ready,
                    Some(Uuid::new_v4().to_string())
                ))
            )),
            None
        );
        assert_eq!(
            connection_text(&base_display(
                Link::Online,
                Some(snap(ConnectionState::Ready, None))
            )),
            Some("Waiting for agent status…")
        );
        assert_eq!(
            connection_text(&base_display(
                Link::Online,
                Some(snap(ConnectionState::Connecting, None))
            )),
            Some("Connecting to host…")
        );
        assert_eq!(
            connection_text(&base_display(
                Link::Online,
                Some(snap(ConnectionState::Offline, None))
            )),
            Some("Host disconnected")
        );
        assert_eq!(
            connection_text(&base_display(
                Link::Online,
                Some(snap(ConnectionState::Incompatible, None))
            )),
            Some("Update Corvid on the host to reconnect")
        );
    }

    #[test]
    fn short_id_formats_valid_and_invalid_uuids() {
        let id = Uuid::parse_str("12345678-1234-5678-1234-567812345678").unwrap();
        assert_eq!(short_id(&id.to_string()), "12345678");
        assert_eq!(short_id("bad"), "unknown ID");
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

    #[test]
    fn observation_age_next_refresh_aligns_to_unit_boundaries() {
        assert_eq!(
            observation_age_next_refresh(10_000, 10_000),
            Some(Duration::from_millis(1_000))
        );
        assert_eq!(
            observation_age_next_refresh(10_000, 10_350),
            Some(Duration::from_millis(650))
        );
        assert_eq!(
            observation_age_next_refresh(0, 60_000),
            Some(Duration::from_secs(60))
        );
        assert_eq!(
            observation_age_next_refresh(0, 75_000),
            Some(Duration::from_secs(45))
        );
        assert_eq!(
            observation_age_next_refresh(0, 3_600_000),
            Some(Duration::from_secs(3_600))
        );
        assert_eq!(
            observation_age_next_refresh(0, 86_400_000),
            Some(Duration::from_secs(86_400))
        );
        assert_eq!(observation_age_next_refresh(2_000, 1_000), None);
    }
}
