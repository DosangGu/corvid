use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, ensure};
use corvid_protocol::wire::{AgentBadge, AttentionReason, ProgramStatus};
use uuid::Uuid;

pub const MAX_SLOTS: u32 = 64;
pub const PRESENTATION_PAGE_SIZE: u32 = 32;
pub const PRESENTATION_ATTENTION_LIMIT: usize = 512;

const MINUTE_MS: u64 = 60_000;
const REQUEST_PEAK_MS: u64 = 30 * MINUTE_MS;

/// Returns current UNIX epoch time in milliseconds.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

/// Canonical identifier for a remote or local agent run within a daemon epoch.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct RunKey {
    pub host: Uuid,
    pub epoch: Uuid,
    pub run: Uuid,
}

impl From<RunKey> for DeckRunKey {
    fn from(value: RunKey) -> Self {
        Self {
            host_id: value.host.to_string(),
            remote_epoch: value.epoch.to_string(),
            agent_run_id: value.run.to_string(),
        }
    }
}

impl TryFrom<&DeckRunKey> for RunKey {
    type Error = anyhow::Error;

    fn try_from(value: &DeckRunKey) -> Result<Self> {
        let key = Self {
            host: Uuid::parse_str(&value.host_id)?,
            epoch: Uuid::parse_str(&value.remote_epoch)?,
            run: Uuid::parse_str(&value.agent_run_id)?,
        };
        ensure!(
            !key.host.is_nil() && !key.epoch.is_nil() && !key.run.is_nil(),
            "nil run key"
        );
        Ok(key)
    }
}

/// String-encoded agent run key projected into the Deck UI and notification ledger.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DeckRunKey {
    pub host_id: String,
    pub remote_epoch: String,
    pub agent_run_id: String,
}

/// Connection health for a projected host catalog entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Link {
    #[default]
    Connecting,
    Online,
    Unavailable,
    Incompatible,
}

/// Connection lifecycle state reported inside a host snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConnectionState {
    #[default]
    Connecting,
    Ready,
    Offline,
    Incompatible,
}

/// Availability of a displayed agent run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RunAvailability {
    #[default]
    CheckNeeded,
    Available,
    Historical,
    Offline,
}

/// UI view state for the primary displayed host.
#[derive(Clone, Default)]
pub struct Display {
    pub link: Link,
    pub snapshot: Option<std::sync::Arc<Snapshot>>,
}

/// Outcome of an asynchronous Deck user action (focus, pin, acknowledge).
#[derive(Clone)]
pub struct Completion {
    pub id: Uuid,
    pub message: String,
    pub failed: bool,
}

/// Projected card metadata for a single agent run.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeckRun {
    pub key: Option<DeckRunKey>,
    pub availability: RunAvailability,
    pub last_badge: AgentBadge,
    pub provider: i32,
    pub provider_id: Option<String>,
    pub pending_requests: u32,
    pub unverified_requests: u32,
    pub unseen_attention: u32,
    pub latest_unseen_attention_id: Option<String>,
    pub last_response_unix_ms: Option<u64>,
    pub last_observed_unix_ms: Option<u64>,
    pub session_title: Option<String>,
    pub program_status: Option<ProgramStatus>,
    pub pending_since_unix_ms: Option<u64>,
    pub new_result_unix_ms: Option<u64>,
}

/// Projected slot entry in a host's Deck grid.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeckSlot {
    pub slot_id: u32,
    pub revision: u64,
    pub pinned: bool,
    pub run: Option<DeckRun>,
}

/// One page of projected slots and queued overflow runs for a host.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeckSlots {
    pub controller_id: String,
    pub connection: ConnectionState,
    pub remote_epoch: Option<String>,
    pub remote_sequence: Option<u64>,
    pub control_generation: Option<String>,
    pub slots: Vec<DeckSlot>,
    pub overflow: Vec<DeckRun>,
    pub overflow_count: u32,
}

/// Single attention item projected from `corvid.ai-agents`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeckAttentionItem {
    pub run: Option<DeckRunKey>,
    pub attention_id: String,
    pub reason: AttentionReason,
    pub created_unix_ms: u64,
    pub provider: i32,
    pub provider_id: Option<String>,
    pub session_title: Option<String>,
}

/// Per-host attention batch delivered to the background notification worker.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeckAttention {
    pub controller_id: String,
    pub connection: ConnectionState,
    pub remote_epoch: Option<String>,
    pub remote_sequence: Option<u64>,
    pub control_generation: Option<String>,
    pub attention: Vec<DeckAttentionItem>,
    pub omitted_count: u32,
}

/// Validated, page-scoped host snapshot rendered by Deck cards and actions.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    pub link: Uuid,
    pub host: Uuid,
    pub page: u32,
    pub data: DeckSlots,
}

impl Snapshot {
    pub fn generation(&self) -> Option<Uuid> {
        if self.data.connection != ConnectionState::Ready {
            return None;
        }
        Uuid::parse_str(self.data.control_generation.as_deref()?).ok()
    }

    pub fn page_count(&self) -> u32 {
        self.data
            .overflow_count
            .div_ceil(PRESENTATION_PAGE_SIZE)
            .max(1)
    }

    pub fn desktop_run_target(&self, run: &DeckRunKey) -> Option<Uuid> {
        self.generation()?;
        self.check_key(run)?;
        if self.data.remote_epoch.as_deref()? != run.remote_epoch {
            return None;
        }
        Uuid::parse_str(&self.data.controller_id).ok()
    }

    pub fn live_key<'a>(&self, run: &'a DeckRun) -> Option<&'a DeckRunKey> {
        let key = run.key.as_ref()?;
        self.check_key(key)?;
        if run.availability != RunAvailability::Available
            || self.data.remote_epoch.as_deref()? != key.remote_epoch
        {
            return None;
        }
        Some(key)
    }

    fn check_key(&self, key: &DeckRunKey) -> Option<()> {
        if Uuid::parse_str(&key.host_id).ok()? != self.host {
            return None;
        }
        Uuid::parse_str(&key.remote_epoch).ok()?;
        Uuid::parse_str(&key.agent_run_id).ok()?;
        Some(())
    }
}

/// Computed priority score and request recency for Deck slot placement.
#[derive(Clone, Copy, Debug, Default)]
pub struct Priority {
    pub score: f64,
    pub recent_request: Option<u64>,
}

impl Priority {
    pub fn for_run(run: &DeckRun, online: bool, now: u64) -> Self {
        if !online || run.availability != RunAvailability::Available {
            return Self::default();
        }
        if run.pending_requests > 0 {
            let Some(since) = run.pending_since_unix_ms else {
                return Self {
                    score: 60.,
                    recent_request: None,
                };
            };
            let age = now.saturating_sub(since);
            let score = if age <= REQUEST_PEAK_MS {
                60. + age as f64 / MINUTE_MS as f64
            } else {
                decay(90., age - REQUEST_PEAK_MS, 90)
            };
            return Self {
                score,
                recent_request: (age <= REQUEST_PEAK_MS).then_some(since),
            };
        }
        let score = run
            .new_result_unix_ms
            .map_or(0., |since| decay(50., now.saturating_sub(since), 30));
        Self {
            score,
            recent_request: None,
        }
    }
}

fn decay(initial: f64, age: u64, half_life_minutes: u64) -> f64 {
    initial * 0.5_f64.powf(age as f64 / (half_life_minutes * MINUTE_MS) as f64)
}

/// Project the existing order into a grid followed by its queue. A strictly
/// higher score can replace an unpinned card. Displaced cards join the tail.
pub fn prioritize<T: Copy>(
    order: &mut Vec<T>,
    capacity: usize,
    now: u64,
    describe: impl Fn(&T, u64) -> (bool, Priority),
) {
    let visible = capacity.min(order.len());
    if visible < order.len() {
        promote(order, visible, now, &describe);
    }
    let waiting: Vec<_> = order[..visible]
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let (pinned, priority) = describe(item, now);
            (!pinned)
                .then_some(priority.recent_request)
                .flatten()
                .map(|time| (index, time, *item))
        })
        .collect();
    let mut sorted = waiting.clone();
    sorted.sort_by_key(|&(_, time, _)| time.min(now));
    for ((slot, _, _), (_, _, item)) in waiting.into_iter().zip(sorted) {
        order[slot] = item;
    }
}

fn promote<T>(
    order: &mut Vec<T>,
    visible: usize,
    now: u64,
    describe: &impl Fn(&T, u64) -> (bool, Priority),
) {
    let entries: Vec<_> = order.iter().map(|item| describe(item, now)).collect();
    let mut victims: Vec<_> = (0..visible).filter(|&i| !entries[i].0).collect();
    victims.sort_by(|&a, &b| {
        entries[a]
            .1
            .score
            .total_cmp(&entries[b].1.score)
            .then(b.cmp(&a))
    });
    let mut candidates: Vec<_> = (visible..order.len()).collect();
    candidates.sort_by(|&a, &b| entries[b].1.score.total_cmp(&entries[a].1.score));
    let swaps: Vec<_> = victims
        .into_iter()
        .zip(candidates)
        .take_while(|&(slot, queued)| entries[queued].1.score > entries[slot].1.score)
        .collect();
    if swaps.is_empty() {
        return;
    }
    let mut displaced = vec![None; order.len() - visible];
    for (slot, queued) in swaps {
        order.swap(slot, queued);
        displaced[queued - visible] = Some(slot);
    }
    let queued = order.split_off(visible);
    let mut tail = Vec::new();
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

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 240 * MINUTE_MS;

    fn run(waiting: bool, minutes_ago: u64) -> DeckRun {
        let since = NOW - minutes_ago * MINUTE_MS;
        DeckRun {
            availability: RunAvailability::Available,
            pending_requests: u32::from(waiting),
            pending_since_unix_ms: waiting.then_some(since),
            new_result_unix_ms: (!waiting).then_some(since),
            ..Default::default()
        }
    }

    #[test]
    fn waiting_increases_through_thirty_minutes_then_decays_continuously() {
        let score = |age| Priority::for_run(&run(true, age), true, NOW).score;
        assert_eq!(
            [score(5), score(25), score(30), score(120)],
            [65., 85., 90., 45.]
        );
        assert!(score(29) < score(30));
        assert!(score(31) < score(30));
        assert!(score(31) > score(29));
        assert_eq!(Priority::for_run(&run(false, 60), true, NOW).score, 12.5);
        assert_eq!(Priority::for_run(&run(true, 25), false, NOW).score, 0.);
    }

    #[test]
    fn promotes_new_attention_and_appends_the_displaced_card_after_existing_queue() {
        let mut order = vec!['a', 'b', 'c', 'd', 'e'];
        let priority = |card: &char, now| {
            let score = match card {
                'a' => Priority::for_run(&run(false, 60), true, now),
                'e' => Priority::for_run(&run(true, 0), true, now),
                _ => Priority::default(),
            };
            (*card == 'c', score)
        };
        prioritize(&mut order, 3, NOW, priority);
        assert_eq!(order, ['a', 'e', 'c', 'd', 'b']);
        prioritize(&mut order, 3, NOW, priority);
        assert_eq!(order, ['a', 'e', 'c', 'd', 'b']);
    }

    #[test]
    fn older_waiting_cards_use_earlier_visible_positions_around_pins() {
        let mut order = vec!['a', 'b', 'c', 'd', 'e'];
        prioritize(&mut order, 4, NOW, |card, now| {
            let age = match card {
                'a' => 5,
                'c' => 29,
                'd' => 25,
                'e' => 1,
                _ => return (true, Priority::default()),
            };
            (*card == 'c', Priority::for_run(&run(true, age), true, now))
        });
        assert_eq!(order, ['d', 'b', 'c', 'a', 'e']);
    }
}
