use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use corvid_plugin_sdk::{HostConnection, HostInfo};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::intelligence::{
    AgentBadge, AgentKey, AgentSnapshot, NormalizedAgent, NormalizedAvailability,
    READY_PRIORITY_SCORE, ScoreRunInput, score_run_priority,
};

pub const MINUTE_MS: u64 = 60_000;
pub const REQUEST_PEAK_MS: u64 = 30 * MINUTE_MS;
pub const DECAY_TICK_MS: u64 = MINUTE_MS;

/// Computed priority score and request recency for slot placement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SlotPriority {
    pub score: f64,
    pub recent_request: Option<u64>,
}

/// Visual tone shared across Agent Deck, Stream Deck, and future agent surfaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusTone {
    Muted,
    Working,
    Attention,
    Response,
    Error,
}

/// Normalized status label, visual tone, and concurrent-work indicator for an agent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentStatusDisplay {
    pub label: Cow<'static, str>,
    pub tone: StatusTone,
    pub active_working_dot: bool,
}

/// Single projected slot ready for rendering by any deck-like surface.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProjectedSlot {
    pub key: AgentKey,
    pub host_label: String,
    pub pinned: bool,
    pub priority: SlotPriority,
    pub status: AgentStatusDisplay,
    pub title: String,
    pub waiting: bool,
}

/// View-scoped projection of an `AgentSnapshot` for a caller-supplied `capacity`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProjectedDeck {
    pub order: Vec<AgentKey>,
    pub visible: Vec<ProjectedSlot>,
    pub overflow: Vec<ProjectedSlot>,
    pub overflow_waiting: usize,
    pub next_decay_unix_ms: Option<u64>,
}

/// Strips control characters and Unicode bidi formatting characters from display strings.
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

/// Returns a sanitized, trimmed card title, falling back to `"Untitled"`.
pub fn card_title(session_title: Option<&str>) -> String {
    session_title
        .map(sanitize_display_text)
        .map(|title| title.trim().to_owned())
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| "Untitled".to_owned())
}

/// Computes canonical attention-weighted priority and request recency for an agent.
pub fn agent_priority(agent: &NormalizedAgent, online: bool, now_unix_ms: u64) -> SlotPriority {
    let available = agent.availability == NormalizedAvailability::Available;
    let new_result_unix_ms = matches!(
        agent.badge,
        AgentBadge::ResponseObserved | AgentBadge::Error
    )
    .then_some(agent.response_observed_unix_ms)
    .flatten();
    let score = score_run_priority(
        &ScoreRunInput {
            online,
            available,
            badge: agent.badge,
            pending_requests: agent.pending_requests,
            pending_since_unix_ms: agent.pending_since_unix_ms,
            new_result_unix_ms,
        },
        now_unix_ms,
    );
    let recent_request =
        (online && available && agent.badge != AgentBadge::Ended && agent.pending_requests > 0)
            .then_some(agent.pending_since_unix_ms)
            .flatten()
            .filter(|&since| now_unix_ms.saturating_sub(since) <= REQUEST_PEAK_MS);
    SlotPriority {
        score,
        recent_request,
    }
}

/// Classifies an agent into a presentation-neutral status label, tone, and active-work dot.
pub fn classify_agent_status(
    agent: &NormalizedAgent,
    host_online: bool,
    cached: bool,
) -> AgentStatusDisplay {
    if !host_online {
        return AgentStatusDisplay {
            label: Cow::Borrowed("Offline"),
            tone: StatusTone::Muted,
            active_working_dot: false,
        };
    }
    match agent.availability {
        NormalizedAvailability::Historical => {
            return AgentStatusDisplay {
                label: Cow::Borrowed("Historical"),
                tone: StatusTone::Muted,
                active_working_dot: false,
            };
        }
        NormalizedAvailability::Offline => {
            return AgentStatusDisplay {
                label: Cow::Borrowed("Offline"),
                tone: StatusTone::Muted,
                active_working_dot: false,
            };
        }
        NormalizedAvailability::CheckNeeded => {
            return AgentStatusDisplay {
                label: Cow::Borrowed("Check needed"),
                tone: StatusTone::Muted,
                active_working_dot: false,
            };
        }
        NormalizedAvailability::Available if cached => {
            return AgentStatusDisplay {
                label: Cow::Borrowed("Cached"),
                tone: StatusTone::Muted,
                active_working_dot: false,
            };
        }
        NormalizedAvailability::Available => {}
    }

    if agent.pending_requests == 0 && agent.unverified_requests > 0 {
        return AgentStatusDisplay {
            label: Cow::Borrowed("Check terminal"),
            tone: StatusTone::Attention,
            active_working_dot: agent.badge == AgentBadge::Working,
        };
    }

    let (label, tone) = match agent.badge {
        AgentBadge::Working => ("Working", StatusTone::Working),
        AgentBadge::NeedsInput => ("Needs input", StatusTone::Attention),
        AgentBadge::ResponseObserved => ("New response", StatusTone::Response),
        AgentBadge::Ready => ("Ready", StatusTone::Muted),
        AgentBadge::Error => ("Error", StatusTone::Error),
        AgentBadge::Ended => ("Ended", StatusTone::Muted),
    };
    AgentStatusDisplay {
        label: Cow::Borrowed(label),
        tone,
        active_working_dot: false,
    }
}

/// Projects the existing order into a visible window of `capacity` slots followed by its queue.
///
/// A strictly higher priority score replaces the lowest-priority unpinned visible item,
/// appending displaced items to the tail in slot order. Recent unpinned waiting items within
/// the visible window are ordered oldest-first around pinned slots.
pub fn prioritize_order<T: Copy>(
    order: &mut Vec<T>,
    capacity: usize,
    now_unix_ms: u64,
    describe: impl Fn(&T, u64) -> (bool, SlotPriority),
) {
    let visible = capacity.min(order.len());
    if visible < order.len() {
        promote_order(order, visible, now_unix_ms, &describe);
    }
    let waiting: Vec<(usize, u64, T)> = order[..visible]
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let (pinned, priority) = describe(item, now_unix_ms);
            (!pinned)
                .then_some(priority.recent_request)
                .flatten()
                .map(|time| (index, time, *item))
        })
        .collect();
    let mut sorted = waiting.clone();
    sorted.sort_by_key(|&(_, time, _)| time.min(now_unix_ms));
    for ((slot, _, _), (_, _, item)) in waiting.into_iter().zip(sorted) {
        order[slot] = item;
    }
}

fn promote_order<T>(
    order: &mut Vec<T>,
    visible: usize,
    now_unix_ms: u64,
    describe: &impl Fn(&T, u64) -> (bool, SlotPriority),
) {
    let entries: Vec<(bool, SlotPriority)> = order
        .iter()
        .map(|item| describe(item, now_unix_ms))
        .collect();
    let mut victims: Vec<usize> = (0..visible).filter(|&i| !entries[i].0).collect();
    victims.sort_by(|&a, &b| {
        entries[a]
            .1
            .score
            .total_cmp(&entries[b].1.score)
            .then(b.cmp(&a))
    });
    let mut candidates: Vec<usize> = (visible..order.len()).collect();
    candidates.sort_by(|&a, &b| entries[b].1.score.total_cmp(&entries[a].1.score));
    let swaps: Vec<(usize, usize)> = victims
        .into_iter()
        .zip(candidates)
        .take_while(|&(slot, queued)| entries[queued].1.score > entries[slot].1.score)
        .collect();
    if swaps.is_empty() {
        return;
    }
    let mut displaced: Vec<Option<usize>> = vec![None; order.len() - visible];
    for (slot, queued) in swaps {
        order.swap(slot, queued);
        displaced[queued - visible] = Some(slot);
    }
    let queued = order.split_off(visible);
    let mut tail: Vec<(usize, T)> = Vec::new();
    for (item, slot) in queued.into_iter().zip(displaced) {
        if let Some(slot) = slot {
            tail.push((slot, item));
        } else {
            order.push(item);
        }
    }
    tail.sort_by_key(|(slot, _)| *slot);
    order.extend(tail.into_iter().map(|(_, item)| item));
}

/// Projects an `AgentSnapshot` into visible slots and overflow queue for a given `capacity`.
pub fn project_snapshot(
    previous_order: &[AgentKey],
    snapshot: &AgentSnapshot,
    capacity: usize,
    host_filter: Option<Uuid>,
    now_unix_ms: u64,
) -> ProjectedDeck {
    let ready_hosts: BTreeMap<Uuid, &HostInfo> = snapshot
        .hosts
        .iter()
        .filter(|host| {
            host.connection == HostConnection::Ready
                && host.epoch.is_some()
                && host_filter.is_none_or(|filter| host.host_id == filter)
        })
        .map(|host| (host.host_id, host))
        .collect();

    let mut eligible_list: Vec<(&NormalizedAgent, &HostInfo)> = Vec::new();
    let mut eligible_by_key: BTreeMap<AgentKey, (&NormalizedAgent, &HostInfo)> = BTreeMap::new();
    for agent in &snapshot.agents {
        let Some(host) = ready_hosts.get(&agent.key.host_id).copied() else {
            continue;
        };
        if host.epoch != Some(agent.key.epoch)
            || agent.availability == NormalizedAvailability::Historical
            || agent.badge == AgentBadge::Ended
        {
            continue;
        }
        eligible_list.push((agent, host));
        eligible_by_key.insert(agent.key, (agent, host));
    }

    let mut seen: BTreeSet<AgentKey> = BTreeSet::new();
    let mut order: Vec<AgentKey> = previous_order
        .iter()
        .copied()
        .filter(|key| eligible_by_key.contains_key(key))
        .chain(eligible_list.iter().map(|(agent, _)| agent.key))
        .filter(|key| seen.insert(*key))
        .collect();

    prioritize_order(&mut order, capacity, now_unix_ms, |key, now| {
        let (agent, _) = eligible_by_key[key];
        (agent.pinned, agent_priority(agent, true, now))
    });

    let mut any_decaying = false;
    let mut all_slots: Vec<ProjectedSlot> = Vec::with_capacity(order.len());
    for &key in &order {
        let (agent, host) = eligible_by_key[&key];
        let priority = agent_priority(agent, true, now_unix_ms);
        if has_active_time_decay(agent, priority.score) {
            any_decaying = true;
        }
        let waiting =
            agent.availability == NormalizedAvailability::Available && agent.pending_requests > 0;
        all_slots.push(ProjectedSlot {
            key,
            host_label: host.label.clone(),
            pinned: agent.pinned,
            priority,
            status: classify_agent_status(agent, true, false),
            title: card_title(agent.session_title.as_deref()),
            waiting,
        });
    }

    let split_at = capacity.min(all_slots.len());
    let overflow = all_slots.split_off(split_at);
    let overflow_waiting = overflow.iter().filter(|slot| slot.waiting).count();
    let next_decay_unix_ms = any_decaying.then_some(now_unix_ms.saturating_add(DECAY_TICK_MS));

    ProjectedDeck {
        order,
        visible: all_slots,
        overflow,
        overflow_waiting,
        next_decay_unix_ms,
    }
}

fn has_active_time_decay(agent: &NormalizedAgent, current_score: f64) -> bool {
    if current_score <= READY_PRIORITY_SCORE
        || agent.availability != NormalizedAvailability::Available
        || agent.badge == AgentBadge::Ended
    {
        return false;
    }
    if agent.pending_requests > 0 {
        return agent.pending_since_unix_ms.is_some();
    }
    matches!(
        agent.badge,
        AgentBadge::ResponseObserved | AgentBadge::Error
    ) && agent.response_observed_unix_ms.is_some()
}

/// Selects the highest-urgency waiting agent across ready hosts.
///
/// Precedence:
/// 1. Confirmed pending input (`pending_requests > 0` or `NeedsInput`)
/// 2. Unverified input (`unverified_requests > 0`)
/// 3. Error (`Error`)
/// 4. New response (`ResponseObserved`, only when `include_responses` is true)
pub fn select_next_waiting<'a>(
    snapshot: &'a AgentSnapshot,
    host_filter: Option<Uuid>,
    include_responses: bool,
    now_unix_ms: u64,
) -> Option<&'a NormalizedAgent> {
    let ready_hosts: BTreeMap<Uuid, Uuid> = snapshot
        .hosts
        .iter()
        .filter_map(|host| {
            let epoch = host.epoch?;
            (host.connection == HostConnection::Ready
                && host_filter.is_none_or(|filter| host.host_id == filter))
            .then_some((host.host_id, epoch))
        })
        .collect();

    let mut best: Option<(u8, f64, u64, AgentKey, &'a NormalizedAgent)> = None;
    for agent in &snapshot.agents {
        let Some(&epoch) = ready_hosts.get(&agent.key.host_id) else {
            continue;
        };
        if epoch != agent.key.epoch
            || agent.availability != NormalizedAvailability::Available
            || agent.badge == AgentBadge::Ended
        {
            continue;
        }

        let tier: u8 = if agent.pending_requests > 0 || agent.badge == AgentBadge::NeedsInput {
            4
        } else if agent.unverified_requests > 0 {
            3
        } else if agent.badge == AgentBadge::Error {
            2
        } else if include_responses && agent.badge == AgentBadge::ResponseObserved {
            1
        } else {
            continue;
        };

        let priority = agent_priority(agent, true, now_unix_ms);
        let timestamp = agent
            .pending_since_unix_ms
            .or(agent.response_observed_unix_ms)
            .or(agent.last_observed_unix_ms)
            .unwrap_or(u64::MAX);

        let is_better = match &best {
            None => true,
            Some((best_tier, best_score, best_ts, best_key, _)) => tier
                .cmp(best_tier)
                .then_with(|| priority.score.total_cmp(best_score))
                .then_with(|| best_ts.cmp(&timestamp))
                .then_with(|| best_key.cmp(&agent.key))
                .is_gt(),
        };
        if is_better {
            best = Some((tier, priority.score, timestamp, agent.key, agent));
        }
    }

    best.map(|(_, _, _, _, agent)| agent)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 240 * MINUTE_MS;

    fn host(id: u128, label: &str, epoch: Option<u128>, connection: HostConnection) -> HostInfo {
        HostInfo {
            host_id: Uuid::from_u128(id),
            label: label.to_owned(),
            epoch: epoch.map(Uuid::from_u128),
            sequence: 1,
            connection,
        }
    }

    fn agent(host_id: u128, epoch: u128, term_id: u128, badge: AgentBadge) -> NormalizedAgent {
        NormalizedAgent {
            key: AgentKey {
                host_id: Uuid::from_u128(host_id),
                epoch: Uuid::from_u128(epoch),
                terminal_id: Uuid::from_u128(term_id),
            },
            terminal_id: Uuid::from_u128(term_id),
            workspace_id: Uuid::from_u128(100),
            tab_id: Uuid::from_u128(200),
            pane_id: Uuid::from_u128(300 + term_id),
            provider_id: "claude".to_owned(),
            provider_display_name: "Claude Code".to_owned(),
            icon_hint: None,
            accent_color: None,
            availability: NormalizedAvailability::Available,
            badge,
            pending_requests: u32::from(badge == AgentBadge::NeedsInput),
            unverified_requests: 0,
            unseen_attention: 0,
            latest_unseen_attention_id: None,
            terminal_available: true,
            session_title: Some(format!("Session {term_id}")),
            last_observed_unix_ms: Some(NOW - MINUTE_MS),
            pending_since_unix_ms: (badge == AgentBadge::NeedsInput).then_some(NOW - 5 * MINUTE_MS),
            response_observed_unix_ms: matches!(
                badge,
                AgentBadge::ResponseObserved | AgentBadge::Error
            )
            .then_some(NOW - 10 * MINUTE_MS),
            program_resume: None,
            pinned: false,
            priority_score: 0.0,
        }
    }

    #[test]
    fn prioritize_order_promotes_protects_pins_and_sorts_waiting_oldest_first() {
        let mut order = vec!['a', 'b', 'c', 'd', 'e'];
        let describe = |card: &char, now| {
            let mut item = agent(1, 10, *card as u128, AgentBadge::Ready);
            match card {
                'a' => {
                    item.badge = AgentBadge::ResponseObserved;
                    item.response_observed_unix_ms = Some(now - 60 * MINUTE_MS);
                }
                'e' => {
                    item.badge = AgentBadge::NeedsInput;
                    item.pending_requests = 1;
                    item.pending_since_unix_ms = Some(now);
                }
                _ => {}
            }
            (*card == 'c', agent_priority(&item, true, now))
        };
        prioritize_order(&mut order, 3, NOW, describe);
        assert_eq!(order, ['a', 'e', 'c', 'd', 'b']);

        // Repeated runs remain stable.
        prioritize_order(&mut order, 3, NOW, describe);
        assert_eq!(order, ['a', 'e', 'c', 'd', 'b']);

        // Oldest waiting unpinned cards occupy earlier slots around pinned cards.
        let mut waiting_order = vec!['a', 'b', 'c', 'd', 'e'];
        prioritize_order(&mut waiting_order, 4, NOW, |card, now| {
            let age = match card {
                'a' => 5,
                'c' => 29,
                'd' => 25,
                'e' => 1,
                _ => return (true, SlotPriority::default()),
            };
            let mut item = agent(1, 10, *card as u128, AgentBadge::NeedsInput);
            item.pending_since_unix_ms = Some(now - age * MINUTE_MS);
            (*card == 'c', agent_priority(&item, true, now))
        });
        assert_eq!(waiting_order, ['d', 'b', 'c', 'a', 'e']);
    }

    #[test]
    fn project_snapshot_handles_multi_host_filter_exclusion_compaction_and_decay_timer() {
        let mut a_local_ready = agent(1, 10, 1, AgentBadge::Ready);
        a_local_ready.pinned = true;
        let a_remote_waiting = agent(2, 20, 2, AgentBadge::NeedsInput);
        let a_remote_working = agent(2, 20, 3, AgentBadge::Working);
        let mut a_offline_host = agent(3, 30, 4, AgentBadge::NeedsInput);
        a_offline_host.pending_requests = 1;
        let mut a_historical = agent(1, 10, 5, AgentBadge::Ready);
        a_historical.availability = NormalizedAvailability::Historical;
        let a_ended = agent(1, 10, 6, AgentBadge::Ended);
        let a_stale_epoch = agent(1, 99, 7, AgentBadge::NeedsInput);

        let snapshot = AgentSnapshot {
            hosts: vec![
                host(1, "Local", Some(10), HostConnection::Ready),
                host(2, "SSH box", Some(20), HostConnection::Ready),
                host(3, "Offline box", Some(30), HostConnection::Offline),
            ],
            agents: vec![
                a_local_ready.clone(),
                a_remote_waiting.clone(),
                a_remote_working.clone(),
                a_offline_host,
                a_historical,
                a_ended,
                a_stale_epoch,
            ],
            attention: Vec::new(),
            generated_unix_ms: NOW,
        };

        let projected = project_snapshot(&[], &snapshot, 2, None, NOW);
        assert_eq!(projected.visible.len(), 2);
        assert_eq!(projected.overflow.len(), 1);
        assert_eq!(projected.overflow_waiting, 0);
        assert_eq!(projected.visible[0].key, a_local_ready.key);
        assert!(projected.visible[0].pinned);
        assert_eq!(projected.visible[1].key, a_remote_waiting.key);
        assert_eq!(projected.visible[1].host_label, "SSH box");
        assert_eq!(projected.overflow[0].key, a_remote_working.key);
        assert_eq!(projected.next_decay_unix_ms, Some(NOW + DECAY_TICK_MS));

        // When capacity shrinks to 1 and only the pinned slot is visible, waiting moves to overflow.
        let narrow = project_snapshot(&projected.order, &snapshot, 1, None, NOW);
        assert_eq!(narrow.visible.len(), 1);
        assert_eq!(narrow.overflow.len(), 2);
        assert_eq!(narrow.overflow_waiting, 1);

        // Host filter isolates SSH box only.
        let filtered = project_snapshot(&[], &snapshot, 4, Some(Uuid::from_u128(2)), NOW);
        assert_eq!(filtered.visible.len(), 2);
        assert!(
            filtered
                .visible
                .iter()
                .all(|slot| slot.key.host_id == Uuid::from_u128(2))
        );

        // Steady-state snapshot (no time-varying scores) does not schedule a decay timer.
        let steady_snapshot = AgentSnapshot {
            hosts: vec![host(1, "Local", Some(10), HostConnection::Ready)],
            agents: vec![agent(1, 10, 1, AgentBadge::Working)],
            attention: Vec::new(),
            generated_unix_ms: NOW,
        };
        let steady = project_snapshot(&[], &steady_snapshot, 4, None, NOW);
        assert_eq!(steady.next_decay_unix_ms, None);
    }

    #[test]
    fn classify_agent_status_and_card_title_match_deck_semantics() {
        let working = agent(1, 10, 1, AgentBadge::Working);
        assert_eq!(
            classify_agent_status(&working, true, false),
            AgentStatusDisplay {
                label: Cow::Borrowed("Working"),
                tone: StatusTone::Working,
                active_working_dot: false,
            }
        );
        assert_eq!(
            classify_agent_status(&working, false, false),
            AgentStatusDisplay {
                label: Cow::Borrowed("Offline"),
                tone: StatusTone::Muted,
                active_working_dot: false,
            }
        );
        assert_eq!(
            classify_agent_status(&working, true, true),
            AgentStatusDisplay {
                label: Cow::Borrowed("Cached"),
                tone: StatusTone::Muted,
                active_working_dot: false,
            }
        );

        let mut unverified_while_working = agent(1, 10, 2, AgentBadge::Working);
        unverified_while_working.unverified_requests = 1;
        assert_eq!(
            classify_agent_status(&unverified_while_working, true, false),
            AgentStatusDisplay {
                label: Cow::Borrowed("Check terminal"),
                tone: StatusTone::Attention,
                active_working_dot: true,
            }
        );

        let mut unverified_idle = agent(1, 10, 3, AgentBadge::Ready);
        unverified_idle.unverified_requests = 1;
        assert_eq!(
            classify_agent_status(&unverified_idle, true, false),
            AgentStatusDisplay {
                label: Cow::Borrowed("Check terminal"),
                tone: StatusTone::Attention,
                active_working_dot: false,
            }
        );

        let mut historical = agent(1, 10, 4, AgentBadge::NeedsInput);
        historical.availability = NormalizedAvailability::Historical;
        assert_eq!(
            classify_agent_status(&historical, true, false).tone,
            StatusTone::Muted
        );
        assert_eq!(
            classify_agent_status(&historical, true, false)
                .label
                .as_ref(),
            "Historical"
        );

        assert_eq!(card_title(None), "Untitled");
        assert_eq!(card_title(Some("   ")), "Untitled");
        assert_eq!(
            card_title(Some(" \u{202e}Fix\x1b[31m\nbug\u{2066} ")),
            "Fix[31mbug"
        );
    }

    #[test]
    fn select_next_waiting_respects_urgency_tiers_filter_and_include_responses() {
        let mut response = agent(1, 10, 1, AgentBadge::ResponseObserved);
        response.response_observed_unix_ms = Some(NOW - MINUTE_MS);
        let mut error = agent(1, 10, 2, AgentBadge::Error);
        error.response_observed_unix_ms = Some(NOW - 2 * MINUTE_MS);
        let mut unverified = agent(1, 10, 3, AgentBadge::Working);
        unverified.unverified_requests = 1;
        let mut input_older = agent(2, 20, 4, AgentBadge::NeedsInput);
        input_older.pending_since_unix_ms = Some(NOW - 10 * MINUTE_MS);
        let mut input_newer = agent(2, 20, 5, AgentBadge::NeedsInput);
        input_newer.pending_since_unix_ms = Some(NOW - 2 * MINUTE_MS);
        let offline_input = agent(3, 30, 6, AgentBadge::NeedsInput);

        let snapshot = AgentSnapshot {
            hosts: vec![
                host(1, "Local", Some(10), HostConnection::Ready),
                host(2, "SSH", Some(20), HostConnection::Ready),
                host(3, "Offline", Some(30), HostConnection::Offline),
            ],
            agents: vec![
                response.clone(),
                error.clone(),
                unverified.clone(),
                input_newer,
                input_older.clone(),
                offline_input,
            ],
            attention: Vec::new(),
            generated_unix_ms: NOW,
        };

        // Highest tier + highest score (older pending request rises faster toward 30m peak).
        assert_eq!(
            select_next_waiting(&snapshot, None, true, NOW).map(|a| a.key),
            Some(input_older.key)
        );

        // Filtered to host 1: unverified beats error beats response.
        assert_eq!(
            select_next_waiting(&snapshot, Some(Uuid::from_u128(1)), true, NOW).map(|a| a.key),
            Some(unverified.key)
        );

        let err_or_resp = AgentSnapshot {
            hosts: vec![host(1, "Local", Some(10), HostConnection::Ready)],
            agents: vec![response.clone(), error.clone()],
            attention: Vec::new(),
            generated_unix_ms: NOW,
        };
        assert_eq!(
            select_next_waiting(&err_or_resp, None, true, NOW).map(|a| a.key),
            Some(error.key)
        );

        let resp_only = AgentSnapshot {
            hosts: vec![host(1, "Local", Some(10), HostConnection::Ready)],
            agents: vec![response.clone()],
            attention: Vec::new(),
            generated_unix_ms: NOW,
        };
        assert_eq!(select_next_waiting(&resp_only, None, false, NOW), None);
        assert_eq!(
            select_next_waiting(&resp_only, None, true, NOW).map(|a| a.key),
            Some(response.key)
        );
    }
}
