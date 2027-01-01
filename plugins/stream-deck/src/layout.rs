use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use corvid_ai_agents::intelligence::{
    AgentBadge, AgentKey, AgentSnapshot, NormalizedAgent, NormalizedAvailability,
};
use corvid_ai_agents::projection::{ProjectedSlot, project_snapshot};
use corvid_plugin_sdk::TerminalTarget;
use uuid::Uuid;

use crate::protocol::{ActionKind, ActionSettings, Coordinates, LongPressAction, SlotMode};

pub const LAYOUT_COALESCE_WINDOW: Duration = Duration::from_millis(20);
pub const LAYOUT_COALESCE_MAX_WAIT: Duration = Duration::from_millis(50);
pub const LONG_PRESS_THRESHOLD: Duration = Duration::from_millis(500);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeckGroupKey {
    pub device: String,
    pub host_filter: Option<Uuid>,
}

#[derive(Clone, Debug)]
pub struct ActionInstance {
    pub context: String,
    pub device: String,
    pub kind: ActionKind,
    pub coordinates: Coordinates,
    pub settings: ActionSettings,
}

#[derive(Clone, Debug, Default)]
struct DeckGroupState {
    previous_order: Vec<AgentKey>,
    page: usize,
}

#[derive(Clone, Debug)]
pub struct GroupProjection {
    pub capacity: usize,
    pub page: usize,
    pub total_pages: usize,
    /// Slot index (`0..capacity`) -> `(context, Option<ProjectedSlot>)`.
    pub slots: Vec<(String, Option<ProjectedSlot>)>,
    pub overflow_count: usize,
    pub overflow_waiting: usize,
    pub next_decay_unix_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedSlotTarget {
    pub key: AgentKey,
    pub terminal_target: TerminalTarget,
    pub pinned: bool,
    pub latest_unseen_attention_id: Option<String>,
    pub long_press_action: LongPressAction,
}

#[derive(Clone, Debug)]
pub enum ActivePress {
    AgentSlot {
        target: CapturedSlotTarget,
        pressed_at: Instant,
        snapshot_revision: u64,
    },
    QueuePage {
        group: DeckGroupKey,
        pressed_at: Instant,
    },
    FocusNext {
        host_filter: Option<Uuid>,
        include_responses: bool,
        pressed_at: Instant,
    },
}

/// Tracks live Stream Deck action placements, burst coalescing, deck groups, and active presses.
#[derive(Debug, Default)]
pub struct LayoutState {
    instances: BTreeMap<String, ActionInstance>,
    groups: HashMap<DeckGroupKey, DeckGroupState>,
    active_presses: HashMap<String, ActivePress>,
    dirty_since: Option<Instant>,
    coalesce_deadline: Option<Instant>,
}

impl LayoutState {
    pub fn mark_dirty(&mut self, now: Instant) {
        let first = *self.dirty_since.get_or_insert(now);
        let max_deadline = first + LAYOUT_COALESCE_MAX_WAIT;
        let next = (now + LAYOUT_COALESCE_WINDOW).min(max_deadline);
        self.coalesce_deadline = Some(next);
    }

    pub fn coalesce_deadline(&self) -> Option<Instant> {
        self.coalesce_deadline
    }

    pub fn take_dirty_if_due(&mut self, now: Instant) -> bool {
        let Some(deadline) = self.coalesce_deadline else {
            return false;
        };
        if now < deadline {
            return false;
        }
        self.dirty_since = None;
        self.coalesce_deadline = None;
        true
    }

    pub fn upsert_instance(&mut self, instance: ActionInstance, now: Instant) {
        self.instances.insert(instance.context.clone(), instance);
        self.mark_dirty(now);
    }

    pub fn remove_instance(&mut self, context: &str, now: Instant) -> Option<ActionInstance> {
        self.active_presses.remove(context);
        let removed = self.instances.remove(context);
        if removed.is_some() {
            self.mark_dirty(now);
        }
        removed
    }

    pub fn update_settings(
        &mut self,
        context: &str,
        settings: ActionSettings,
        now: Instant,
    ) -> Option<ActionKind> {
        let instance = self.instances.get_mut(context)?;
        let kind = instance.kind;
        instance.settings = settings;
        self.mark_dirty(now);
        Some(kind)
    }

    pub fn remove_device(&mut self, device: &str, now: Instant) -> Vec<String> {
        let removed: Vec<String> = self
            .instances
            .iter()
            .filter(|(_, inst)| inst.device == device)
            .map(|(ctx, _)| ctx.clone())
            .collect();
        for ctx in &removed {
            self.instances.remove(ctx);
            self.active_presses.remove(ctx);
        }
        self.groups.retain(|key, _| key.device != device);
        if !removed.is_empty() {
            self.mark_dirty(now);
        }
        removed
    }

    pub fn instance(&self, context: &str) -> Option<&ActionInstance> {
        self.instances.get(context)
    }

    pub fn instances(&self) -> impl Iterator<Item = &ActionInstance> {
        self.instances.values()
    }

    pub fn record_press(&mut self, context: String, press: ActivePress) {
        self.active_presses.insert(context, press);
    }

    pub fn take_press(&mut self, context: &str) -> Option<ActivePress> {
        self.active_presses.remove(context)
    }

    pub fn group_key_for_instance(&self, context: &str) -> Option<DeckGroupKey> {
        let instance = self.instances.get(context)?;
        Some(DeckGroupKey {
            device: instance.device.clone(),
            host_filter: instance.settings.host_filter(),
        })
    }

    pub fn active_groups(&self) -> BTreeSet<DeckGroupKey> {
        self.instances
            .values()
            .filter(|inst| matches!(inst.kind, ActionKind::AgentSlot | ActionKind::QueuePage))
            .map(|inst| DeckGroupKey {
                device: inst.device.clone(),
                host_filter: inst.settings.host_filter(),
            })
            .collect()
    }

    pub fn cycle_page(&mut self, group: &DeckGroupKey, total_pages: usize) -> usize {
        let pages = total_pages.max(1);
        let state = self.groups.entry(group.clone()).or_default();
        state.page = (state.page + 1) % pages;
        state.page
    }

    pub fn reset_page(&mut self, group: &DeckGroupKey) {
        let state = self.groups.entry(group.clone()).or_default();
        state.page = 0;
    }

    pub fn project_group(
        &mut self,
        group: &DeckGroupKey,
        snapshot: &AgentSnapshot,
        now_unix_ms: u64,
    ) -> GroupProjection {
        let slot_instances: Vec<&ActionInstance> = self
            .instances
            .values()
            .filter(|inst| {
                inst.kind == ActionKind::AgentSlot
                    && inst.device == group.device
                    && inst.settings.host_filter() == group.host_filter
            })
            .collect();
        let assigned = assign_slot_indices(&slot_instances);
        let capacity = assigned.len();

        let state = self.groups.entry(group.clone()).or_default();
        let projected = project_snapshot(
            &state.previous_order,
            snapshot,
            capacity,
            group.host_filter,
            now_unix_ms,
        );
        state.previous_order = projected.order;

        let mut all_slots: Vec<ProjectedSlot> = projected.visible;
        all_slots.extend(projected.overflow);

        let total_pages = if capacity == 0 {
            1
        } else {
            all_slots.len().div_ceil(capacity).max(1)
        };
        state.page = state.page.min(total_pages - 1);
        let page = state.page;

        let overflow_count = all_slots.len().saturating_sub(capacity);
        let overflow_waiting = all_slots
            .iter()
            .skip(capacity)
            .filter(|slot| slot.waiting)
            .count();

        let page_start = page.saturating_mul(capacity);
        let slots: Vec<(String, Option<ProjectedSlot>)> = assigned
            .into_iter()
            .map(|(slot_idx, context)| {
                let slot = all_slots.get(page_start + slot_idx).cloned();
                (context, slot)
            })
            .collect();

        GroupProjection {
            capacity,
            page,
            total_pages,
            slots,
            overflow_count,
            overflow_waiting,
            next_decay_unix_ms: projected.next_decay_unix_ms,
        }
    }

    pub fn prune_empty_groups(&mut self) {
        let active = self.active_groups();
        self.groups.retain(|key, _| active.contains(key));
    }
}

/// Assigns deterministic `0..instances.len()` slot indices within a deck group.
///
/// Manual slots with an in-range, unclaimed `manual_index` keep their index; all remaining slots
/// (Auto or colliding/out-of-range Manual) fill the remaining indices in `(row, column, context)`
/// order.
pub fn assign_slot_indices(instances: &[&ActionInstance]) -> Vec<(usize, String)> {
    let capacity = instances.len();
    if capacity == 0 {
        return Vec::new();
    }

    let mut ordered: Vec<&ActionInstance> = instances.to_vec();
    ordered.sort_by_key(|inst| (inst.coordinates.row, inst.coordinates.column, &inst.context));

    let mut taken: Vec<Option<String>> = vec![None; capacity];
    let mut deferred: Vec<&ActionInstance> = Vec::new();

    for inst in ordered {
        let manual_idx = match &inst.settings {
            ActionSettings::AgentSlot(settings) if settings.slot_mode == SlotMode::Manual => {
                settings.manual_index
            }
            _ => None,
        };
        if let Some(idx) = manual_idx
            && idx < capacity
            && taken[idx].is_none()
        {
            taken[idx] = Some(inst.context.clone());
        } else {
            deferred.push(inst);
        }
    }

    let mut deferred_iter = deferred.into_iter();
    for slot in &mut taken {
        if slot.is_none()
            && let Some(inst) = deferred_iter.next()
        {
            *slot = Some(inst.context.clone());
        }
    }

    taken
        .into_iter()
        .enumerate()
        .filter_map(|(idx, ctx)| ctx.map(|context| (idx, context)))
        .collect()
}

pub fn agent_is_focusable(agent: &NormalizedAgent) -> bool {
    agent.availability == NormalizedAvailability::Available
        && agent.badge != AgentBadge::Ended
        && agent.terminal_available
}

pub fn terminal_target_for_agent(agent: &NormalizedAgent) -> TerminalTarget {
    TerminalTarget {
        host_id: agent.key.host_id,
        epoch: agent.key.epoch,
        terminal_id: agent.terminal_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{AgentSlotSettings, QueuePageSettings};

    fn slot_instance(
        context: &str,
        device: &str,
        row: u32,
        column: u32,
        settings: AgentSlotSettings,
    ) -> ActionInstance {
        ActionInstance {
            context: context.to_owned(),
            device: device.to_owned(),
            kind: ActionKind::AgentSlot,
            coordinates: Coordinates { column, row },
            settings: ActionSettings::AgentSlot(settings),
        }
    }

    #[test]
    fn assigns_auto_slots_row_major_and_honors_manual_indices() {
        let a = slot_instance("a", "d1", 1, 0, AgentSlotSettings::default());
        let b = slot_instance("b", "d1", 0, 2, AgentSlotSettings::default());
        let c = slot_instance(
            "c",
            "d1",
            1,
            2,
            AgentSlotSettings {
                slot_mode: SlotMode::Manual,
                manual_index: Some(0),
                ..AgentSlotSettings::default()
            },
        );
        let d = slot_instance(
            "d",
            "d1",
            0,
            0,
            AgentSlotSettings {
                slot_mode: SlotMode::Manual,
                manual_index: Some(0), // Collision falls back deterministically.
                ..AgentSlotSettings::default()
            },
        );

        let assigned = assign_slot_indices(&[&a, &b, &c, &d]);
        // Both `d` (0, 0) and `c` (1, 2) request manual index 0; row-major order lets `d` claim it.
        assert_eq!(
            assigned,
            vec![
                (0, "d".to_owned()),
                (1, "b".to_owned()),
                (2, "a".to_owned()),
                (3, "c".to_owned()),
            ]
        );
    }

    #[test]
    fn coalesces_will_appear_burst_within_window_and_caps_max_wait() {
        let mut layout = LayoutState::default();
        let t0 = Instant::now();
        layout.upsert_instance(
            slot_instance("s1", "d1", 0, 0, AgentSlotSettings::default()),
            t0,
        );
        assert_eq!(
            layout.coalesce_deadline(),
            Some(t0 + LAYOUT_COALESCE_WINDOW)
        );
        assert!(!layout.take_dirty_if_due(t0 + Duration::from_millis(10)));

        // Subsequent events extend deadline up to max wait from first dirty event.
        layout.upsert_instance(
            slot_instance("s2", "d1", 0, 1, AgentSlotSettings::default()),
            t0 + Duration::from_millis(15),
        );
        assert_eq!(
            layout.coalesce_deadline(),
            Some(t0 + Duration::from_millis(35))
        );

        layout.upsert_instance(
            ActionInstance {
                context: "q1".to_owned(),
                device: "d1".to_owned(),
                kind: ActionKind::QueuePage,
                coordinates: Coordinates { column: 2, row: 0 },
                settings: ActionSettings::QueuePage(QueuePageSettings::default()),
            },
            t0 + Duration::from_millis(40),
        );
        assert_eq!(
            layout.coalesce_deadline(),
            Some(t0 + LAYOUT_COALESCE_MAX_WAIT)
        );
        assert!(layout.take_dirty_if_due(t0 + LAYOUT_COALESCE_MAX_WAIT));
        assert!(layout.coalesce_deadline().is_none());
    }
}
