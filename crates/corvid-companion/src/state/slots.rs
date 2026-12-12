use std::collections::{BTreeMap, BTreeSet, VecDeque};

use corvid_protocol::ProtocolFault;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::state::priority::{Priority, prioritize};

pub const MAX_SLOTS: u32 = 64;
pub const MAX_TRACKED: usize = 4096;
const MAX_HISTORY: usize = 256;

type Result<T> = std::result::Result<T, ProtocolFault>;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct RunKey {
    pub host: Uuid,
    pub epoch: Uuid,
    pub run: Uuid,
}

impl RunKey {
    fn valid(self) -> bool {
        !self.host.is_nil() && !self.epoch.is_nil() && !self.run.is_nil()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct RunObservation {
    pub created_sequence: Option<u64>,
    pub pane: Option<Uuid>,
    pub navigable: bool,
    pub eligible: bool,
    pub ended: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Slot {
    pub revision: u64,
    pub pinned: bool,
    pub run: Option<RunKey>,
}

impl Slot {
    fn revise(&mut self) -> Result<()> {
        self.revision = self.revision.checked_add(1).ok_or_else(limit)?;
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SlotLayout {
    slots: Vec<Slot>,
    order: Vec<RunKey>,
    suppressed: BTreeSet<RunKey>,
    ended: VecDeque<RunKey>,
    #[serde(default)]
    owners: Vec<OwnedPane>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct OwnedPane {
    run: RunKey,
    pane: Uuid,
}

impl SlotLayout {
    pub fn new(count: u32) -> Result<Self> {
        if !(1..=MAX_SLOTS).contains(&count) {
            return Err(ProtocolFault::new(
                "InvalidMessage",
                "slot count is out of range",
            ));
        }
        Ok(Self {
            slots: vec![
                Slot {
                    revision: 1,
                    pinned: false,
                    run: None
                };
                count as usize
            ],
            order: Vec::new(),
            suppressed: BTreeSet::new(),
            ended: VecDeque::new(),
            owners: Vec::new(),
        })
    }

    pub fn slots(&self) -> &[Slot] {
        &self.slots
    }

    pub fn overflow(&self) -> impl Iterator<Item = RunKey> + '_ {
        let assigned: BTreeSet<_> = self.slots.iter().filter_map(|slot| slot.run).collect();
        self.order
            .iter()
            .copied()
            .filter(move |run| !assigned.contains(run))
    }

    pub fn ended(&self) -> impl Iterator<Item = RunKey> + '_ {
        self.ended.iter().rev().copied()
    }

    pub fn suppressed(&self) -> impl Iterator<Item = RunKey> + '_ {
        self.suppressed.iter().copied()
    }

    pub(crate) fn retired_runs(&self, epoch: Uuid, panes: &BTreeSet<Uuid>) -> BTreeSet<RunKey> {
        self.owners
            .iter()
            .filter(|owner| !panes.contains(&owner.pane))
            .map(|owner| owner.run)
            .chain(
                self.order
                    .iter()
                    .chain(&self.suppressed)
                    .copied()
                    .filter(|run| run.epoch != epoch),
            )
            .collect()
    }

    pub(crate) fn superseded_runs(
        &self,
        runs: &BTreeMap<RunKey, RunObservation>,
    ) -> BTreeSet<RunKey> {
        let mut eligible_by_pane: BTreeMap<Uuid, RunKey> = BTreeMap::new();
        for (&key, obs) in runs {
            if obs.eligible
                && let Some(pane) = obs.pane
            {
                eligible_by_pane.entry(pane).or_insert(key);
            }
        }
        self.owners
            .iter()
            .filter(|owner| {
                eligible_by_pane
                    .get(&owner.pane)
                    .is_some_and(|&replacement| replacement != owner.run)
            })
            .map(|owner| owner.run)
            .collect()
    }

    pub fn exact_slot(&self, id: u32, revision: u64, run: Option<RunKey>) -> Result<&Slot> {
        id.checked_sub(1)
            .and_then(|index| self.slots.get(index as usize))
            .filter(|slot| slot.revision == revision && slot.run == run)
            .ok_or_else(stale)
    }

    pub fn pin(&mut self, id: u32, revision: u64, run: Option<RunKey>, pin: bool) -> Result<()> {
        self.exact_slot(id, revision, run)?;
        let slot = &mut self.slots[(id - 1) as usize];
        if slot.pinned != pin {
            slot.revise()?;
            slot.pinned = pin;
        }
        Ok(())
    }

    pub fn remove(&mut self, run: RunKey) -> Result<()> {
        if !self.order.contains(&run) {
            return Err(stale());
        }
        if self.suppressed.len() == MAX_TRACKED {
            return Err(limit());
        }
        self.order.retain(|key| *key != run);
        self.suppressed.insert(run);
        self.compact()
    }

    pub fn readd(&mut self, run: RunKey) -> Result<()> {
        if !self.suppressed.remove(&run) {
            return Err(stale());
        }
        Ok(())
    }

    pub fn place(&mut self, id: u32, revision: u64, run: RunKey) -> Result<()> {
        self.exact_slot(id, revision, None)?;
        if !self.overflow().any(|key| key == run) {
            return Err(stale());
        }
        self.assign(id as usize - 1, run)
    }

    pub fn reconcile(
        &mut self,
        runs: &BTreeMap<RunKey, RunObservation>,
        removed: &BTreeSet<RunKey>,
    ) -> Result<()> {
        self.reconcile_prioritized(runs, removed, 0, |_| Priority::default())
    }

    pub(crate) fn reconcile_prioritized(
        &mut self,
        runs: &BTreeMap<RunKey, RunObservation>,
        removed: &BTreeSet<RunKey>,
        now: u64,
        priority: impl Fn(&RunKey) -> Priority,
    ) -> Result<()> {
        let mut eligible_by_pane: BTreeMap<Uuid, RunKey> = BTreeMap::new();
        for (&key, obs) in runs {
            if obs.eligible
                && !removed.contains(&key)
                && let Some(pane) = obs.pane
            {
                eligible_by_pane.entry(pane).or_insert(key);
            }
        }
        let mut preserved_slots: Vec<(usize, bool, RunKey)> = Vec::new();
        for (index, slot) in self.slots.iter().enumerate() {
            if let Some(old_key) = slot.run
                && removed.contains(&old_key)
                && let Some(pane) = self
                    .owners
                    .iter()
                    .find(|owner| owner.run == old_key)
                    .map(|owner| owner.pane)
                && let Some(&new_key) = eligible_by_pane.get(&pane)
                && new_key != old_key
            {
                preserved_slots.push((index, slot.pinned, new_key));
            }
        }

        self.retire(removed)?;
        self.admit(runs)?;
        for (index, pinned, new_key) in preserved_slots {
            if self.order.contains(&new_key)
                && !self.slots.iter().any(|slot| slot.run == Some(new_key))
                && let Some(slot) = self.slots.get_mut(index)
                && slot.run.is_none_or(|run| removed.contains(&run))
            {
                slot.revise()?;
                slot.run = Some(new_key);
                slot.pinned = pinned;
            }
        }
        for run in self.order.iter().chain(&self.suppressed) {
            if let Some(pane) = runs.get(run).and_then(|run| run.pane) {
                if let Some(owner) = self.owners.iter_mut().find(|owner| owner.run == *run) {
                    owner.pane = pane;
                } else {
                    self.owners.push(OwnedPane { run: *run, pane });
                }
            }
        }
        self.reorder(now, priority)
    }

    fn retire(&mut self, removed: &BTreeSet<RunKey>) -> Result<()> {
        let ended = |run: &RunKey| removed.contains(run);
        let retired: Vec<_> = self
            .order
            .iter()
            .chain(&self.suppressed)
            .copied()
            .filter(ended)
            .collect();
        for run in &retired {
            if self.ended.len() == MAX_HISTORY {
                self.ended.pop_front();
            }
            self.ended.push_back(*run);
        }
        if !retired.is_empty() {
            self.order.retain(|run| !ended(run));
            self.suppressed.retain(|run| !ended(run));
            self.owners.retain(|owner| !ended(&owner.run));
        }
        Ok(())
    }

    fn admit(&mut self, runs: &BTreeMap<RunKey, RunObservation>) -> Result<()> {
        let tracked: BTreeSet<_> = self.order.iter().chain(&self.ended).copied().collect();
        let mut new: Vec<_> = runs
            .iter()
            .filter_map(|(key, run)| {
                (run.eligible && !tracked.contains(key) && !self.suppressed.contains(key))
                    .then_some((run.created_sequence.unwrap_or(u64::MAX), *key))
            })
            .collect();
        if self.order.len() + new.len() > MAX_TRACKED {
            return Err(limit());
        }
        new.sort_unstable();
        self.order.extend(new.into_iter().map(|(_, key)| key));
        Ok(())
    }

    fn compact(&mut self) -> Result<()> {
        self.reorder(0, |_| Priority::default())
    }

    pub(crate) fn reorder(
        &mut self,
        now: u64,
        priority: impl Fn(&RunKey) -> Priority,
    ) -> Result<()> {
        // Preserve the displayed order, then admit queued runs in arrival order.
        // A pin follows its agent; it cannot reserve a hole in the packed queue.
        let pins: BTreeMap<_, _> = self
            .slots
            .iter()
            .filter_map(|slot| slot.run.map(|run| (run, slot.pinned)))
            .collect();
        let mut order: Vec<_> = self
            .slots
            .iter()
            .filter_map(|slot| slot.run)
            .filter(|run| self.order.contains(run))
            .collect();
        let placed: BTreeSet<_> = order.iter().copied().collect();
        order.extend(
            self.order
                .iter()
                .copied()
                .filter(|run| !placed.contains(run)),
        );
        prioritize(&mut order, self.slots.len(), now, |key, _| {
            (pins.get(key).copied().unwrap_or(false), priority(key))
        });
        for (index, slot) in self.slots.iter_mut().enumerate() {
            let run = order.get(index).copied();
            let pinned = run.and_then(|run| pins.get(&run)).copied().unwrap_or(false);
            if slot.run != run || slot.pinned != pinned {
                slot.revise()?;
                slot.run = run;
                slot.pinned = pinned;
            }
        }
        self.order = order;
        Ok(())
    }

    fn assign(&mut self, index: usize, run: RunKey) -> Result<()> {
        let slot = &mut self.slots[index];
        slot.revise()?;
        slot.run = Some(run);
        Ok(())
    }

    pub(crate) fn validate(&self, count: u32, host: Uuid) -> bool {
        if self.slots.len() != count as usize
            || self.order.len() > MAX_TRACKED
            || self.suppressed.len() > MAX_TRACKED
            || self.ended.len() > MAX_HISTORY
            || self.owners.len() > MAX_TRACKED * 2
        {
            return false;
        }
        let order: BTreeSet<_> = self.order.iter().copied().collect();
        let ended: BTreeSet<_> = self.ended.iter().copied().collect();
        let mut placed = BTreeSet::new();
        order.len() == self.order.len()
            && ended.len() == self.ended.len()
            && order.is_disjoint(&ended)
            && order.is_disjoint(&self.suppressed)
            && ended.is_disjoint(&self.suppressed)
            && self.owners.iter().all(|owner| {
                !owner.pane.is_nil()
                    && (order.contains(&owner.run) || self.suppressed.contains(&owner.run))
            })
            && self
                .owners
                .iter()
                .map(|owner| owner.run)
                .collect::<BTreeSet<_>>()
                .len()
                == self.owners.len()
            && order
                .iter()
                .chain(&ended)
                .chain(&self.suppressed)
                .all(|run| run.valid() && run.host == host)
            && self.slots.iter().all(|slot| {
                slot.revision != 0
                    && slot
                        .run
                        .is_none_or(|key| order.contains(&key) && placed.insert(key))
            })
    }
}

fn stale() -> ProtocolFault {
    ProtocolFault::new("StaleBinding", "displayed slot or run has changed")
}

fn limit() -> ProtocolFault {
    ProtocolFault::new(
        "LimitExceeded",
        "slot revision or run history limit reached",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persists_pane_ownership_and_only_retires_deleted_layout_members() {
        let key = RunKey {
            host: Uuid::new_v4(),
            epoch: Uuid::new_v4(),
            run: Uuid::new_v4(),
        };
        let pane = Uuid::new_v4();
        let mut layout = SlotLayout::new(2).unwrap();
        let runs = BTreeMap::from([(
            key,
            RunObservation {
                pane: Some(pane),
                created_sequence: Some(1),
                eligible: true,
                navigable: true,
                ended: false,
            },
        )]);
        layout.reconcile(&runs, &BTreeSet::new()).unwrap();
        let mut restored: SlotLayout =
            serde_json::from_slice(&serde_json::to_vec(&layout).unwrap()).unwrap();
        // Even after agent history is pruned, a retained pane keeps the card.
        let removed = restored.retired_runs(key.epoch, &BTreeSet::from([pane]));
        restored.reconcile(&BTreeMap::new(), &removed).unwrap();
        assert_eq!(restored.slots()[0].run, Some(key));
        let removed = restored.retired_runs(key.epoch, &BTreeSet::new());
        restored.reconcile(&BTreeMap::new(), &removed).unwrap();
        assert!(restored.slots().iter().all(|slot| slot.run.is_none()));
        assert_eq!(restored.ended().collect::<Vec<_>>(), [key]);
    }

    #[test]
    fn retires_previous_epoch_slots_queue_and_suppression_before_new_runs_arrive() {
        let host = Uuid::new_v4();
        let old_epoch = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let old_keys = [1, 2, 3].map(|id| RunKey {
            host,
            epoch: old_epoch,
            run: Uuid::from_u128(id),
        });
        let [pinned, queued, suppressed] = old_keys;
        let panes = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        let observation = |index: usize| RunObservation {
            pane: Some(panes[index]),
            created_sequence: Some(index as u64),
            eligible: true,
            navigable: true,
            ended: false,
        };
        let old_runs = BTreeMap::from([
            (pinned, observation(0)),
            (queued, observation(1)),
            (suppressed, observation(2)),
        ]);
        let mut layout = SlotLayout::new(1).unwrap();
        layout.reconcile(&old_runs, &BTreeSet::new()).unwrap();
        let old_revision = layout.slots()[0].revision;
        layout.pin(1, old_revision, Some(pinned), true).unwrap();
        let pinned_revision = layout.slots()[0].revision;
        layout.remove(suppressed).unwrap();
        layout.owners.retain(|owner| owner.run != queued);
        let mut restored: SlotLayout =
            serde_json::from_slice(&serde_json::to_vec(&layout).unwrap()).unwrap();
        assert_eq!(restored.overflow().collect::<Vec<_>>(), [queued]);
        assert_eq!(restored.suppressed().collect::<Vec<_>>(), [suppressed]);

        let panes = BTreeSet::from(panes);
        assert!(restored.retired_runs(old_epoch, &panes).is_empty());
        let removed = restored.retired_runs(epoch, &panes);
        restored.reconcile(&BTreeMap::new(), &removed).unwrap();
        assert_eq!(restored.slots()[0].run, None);
        assert!(!restored.slots()[0].pinned);
        assert!(restored.overflow().next().is_none());
        assert!(restored.suppressed().next().is_none());
        assert_eq!(restored.ended().collect::<BTreeSet<_>>(), removed);
        assert_eq!(removed, BTreeSet::from(old_keys));
        assert!(restored.owners.is_empty());

        let first = RunKey { epoch, ..pinned };
        let second = RunKey { epoch, ..queued };
        let mut runs = BTreeMap::from([(first, old_runs[&pinned])]);
        let removed = restored.retired_runs(epoch, &panes);
        restored.reconcile(&runs, &removed).unwrap();
        assert_eq!(restored.slots()[0].run, Some(first));
        assert!(!restored.slots()[0].pinned);
        assert!(
            restored
                .exact_slot(1, pinned_revision, Some(pinned))
                .is_err()
        );

        let current_revision = restored.slots()[0].revision;
        restored
            .pin(1, current_revision, Some(first), true)
            .unwrap();
        let first_slot = restored.slots()[0].clone();
        runs.insert(second, old_runs[&queued]);
        let removed = restored.retired_runs(epoch, &panes);
        restored.reconcile(&runs, &removed).unwrap();
        assert_eq!(restored.slots()[0], first_slot);
        assert_eq!(restored.overflow().collect::<Vec<_>>(), [second]);
    }

    #[test]
    fn preserves_slot_and_pin_across_epoch_change_for_same_pane() {
        let host = Uuid::new_v4();
        let old_epoch = Uuid::new_v4();
        let new_epoch = Uuid::new_v4();
        let pane_pinned = Uuid::new_v4();
        let pane_closed = Uuid::new_v4();
        let old_pinned = RunKey {
            host,
            epoch: old_epoch,
            run: Uuid::from_u128(1),
        };
        let old_closed = RunKey {
            host,
            epoch: old_epoch,
            run: Uuid::from_u128(2),
        };
        let obs = |pane: Uuid, seq: u64| RunObservation {
            pane: Some(pane),
            created_sequence: Some(seq),
            eligible: true,
            navigable: true,
            ended: false,
        };
        let mut layout = SlotLayout::new(2).unwrap();
        layout
            .reconcile(
                &BTreeMap::from([
                    (old_closed, obs(pane_closed, 1)),
                    (old_pinned, obs(pane_pinned, 2)),
                ]),
                &BTreeSet::new(),
            )
            .unwrap();
        let slot2_rev = layout.slots()[1].revision;
        layout.pin(2, slot2_rev, Some(old_pinned), true).unwrap();

        let new_closed = RunKey {
            host,
            epoch: new_epoch,
            run: Uuid::from_u128(9),
        };
        let new_pinned = RunKey {
            host,
            epoch: new_epoch,
            run: Uuid::from_u128(10),
        };
        let new_runs = BTreeMap::from([
            (new_closed, obs(pane_closed, 1)),
            (new_pinned, obs(pane_pinned, 2)),
        ]);
        let panes = BTreeSet::from([pane_closed, pane_pinned]);
        let removed = layout.retired_runs(new_epoch, &panes);
        layout.reconcile(&new_runs, &removed).unwrap();

        assert!(layout.validate(2, host));
        assert_eq!(layout.slots()[0].run, Some(new_closed));
        assert!(!layout.slots()[0].pinned);
        assert_eq!(layout.slots()[1].run, Some(new_pinned));
        assert!(layout.slots()[1].pinned);
    }

    #[test]
    fn superseded_runs_retires_stale_owner_and_preserves_slot_for_same_pane_replacement() {
        let host = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let pane = Uuid::new_v4();
        let old_key = RunKey {
            host,
            epoch,
            run: Uuid::from_u128(1),
        };
        let new_key = RunKey {
            host,
            epoch,
            run: Uuid::from_u128(2),
        };
        let obs = |seq| RunObservation {
            pane: Some(pane),
            created_sequence: Some(seq),
            eligible: true,
            navigable: true,
            ended: false,
        };

        let mut layout = SlotLayout::new(2).unwrap();
        layout
            .reconcile(&BTreeMap::from([(old_key, obs(1))]), &BTreeSet::new())
            .unwrap();
        let old_revision = layout.slots()[0].revision;
        layout.pin(1, old_revision, Some(old_key), true).unwrap();
        let pinned_revision = layout.slots()[0].revision;

        // Even after old_key is pruned from runs, a new eligible run on the same pane
        // supersedes old_key and takes over its exact slot and pin.
        let new_runs = BTreeMap::from([(new_key, obs(2))]);
        let mut removed = layout.retired_runs(epoch, &BTreeSet::from([pane]));
        removed.extend(layout.superseded_runs(&new_runs));
        assert_eq!(removed, BTreeSet::from([old_key]));

        layout.reconcile(&new_runs, &removed).unwrap();
        assert!(layout.validate(2, host));
        assert_eq!(layout.slots()[0].run, Some(new_key));
        assert!(layout.slots()[0].pinned);
        assert!(layout.slots()[0].revision > pinned_revision);
        assert_eq!(layout.ended().collect::<Vec<_>>(), [old_key]);
    }
}
