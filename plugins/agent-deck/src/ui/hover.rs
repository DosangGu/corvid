use std::time::Duration;

use corvid_agent_deck_ui::deck_core::model::DeckRunKey;
use gpui::{Pixels, Point, Task};

pub(super) const HOVER_SHOW_DELAY: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq)]
enum HoverStage {
    Idle,
    Pending {
        key: DeckRunKey,
        anchor: Point<Pixels>,
        generation: u64,
    },
    Visible {
        key: DeckRunKey,
        anchor: Point<Pixels>,
    },
}

pub(super) struct HoverDetail {
    stage: HoverStage,
    generation: u64,
    timer: Option<Task<()>>,
}

impl Default for HoverDetail {
    fn default() -> Self {
        Self {
            stage: HoverStage::Idle,
            generation: 0,
            timer: None,
        }
    }
}

impl HoverDetail {
    pub(super) fn begin(&mut self, key: DeckRunKey, anchor: Point<Pixels>) -> Option<u64> {
        match &mut self.stage {
            HoverStage::Visible { key: current, .. } if *current == key => return None,
            HoverStage::Pending {
                key: current,
                anchor: current_anchor,
                ..
            } if *current == key => {
                *current_anchor = anchor;
                return None;
            }
            _ => {}
        }
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        self.timer = None;
        self.stage = HoverStage::Pending {
            key,
            anchor,
            generation,
        };
        Some(generation)
    }

    pub(super) fn set_timer(&mut self, task: Task<()>) {
        self.timer = Some(task);
    }

    pub(super) fn pending_key(&self, generation: u64) -> Option<&DeckRunKey> {
        match &self.stage {
            HoverStage::Pending {
                key,
                generation: current,
                ..
            } if *current == generation => Some(key),
            _ => None,
        }
    }

    pub(super) fn active_key(&self) -> Option<&DeckRunKey> {
        match &self.stage {
            HoverStage::Idle => None,
            HoverStage::Pending { key, .. } | HoverStage::Visible { key, .. } => Some(key),
        }
    }

    pub(super) fn reveal(&mut self, generation: u64, anchor: Option<Point<Pixels>>) -> bool {
        let HoverStage::Pending {
            key,
            anchor: initial_anchor,
            generation: current,
        } = &self.stage
        else {
            return false;
        };
        if *current != generation {
            return false;
        }
        let key = key.clone();
        let anchor = anchor.unwrap_or(*initial_anchor);
        self.timer = None;
        self.stage = HoverStage::Visible { key, anchor };
        true
    }

    pub(super) fn leave(&mut self, key: &DeckRunKey) -> bool {
        if self.active_key() != Some(key) {
            return false;
        }
        self.clear()
    }

    pub(super) fn dismiss_visible(&mut self) -> bool {
        if matches!(self.stage, HoverStage::Visible { .. }) {
            self.stage = HoverStage::Idle;
            self.timer = None;
            true
        } else {
            false
        }
    }

    pub(super) fn clear(&mut self) -> bool {
        let was_visible = matches!(self.stage, HoverStage::Visible { .. });
        self.timer = None;
        self.stage = HoverStage::Idle;
        was_visible
    }

    pub(super) fn visible(&self) -> Option<(&DeckRunKey, Point<Pixels>)> {
        match &self.stage {
            HoverStage::Visible { key, anchor } => Some((key, *anchor)),
            HoverStage::Idle | HoverStage::Pending { .. } => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, px};

    fn key(terminal: &str) -> DeckRunKey {
        DeckRunKey {
            host_id: "00000000-0000-0000-0000-000000000001".into(),
            remote_epoch: "00000000-0000-0000-0000-000000000002".into(),
            terminal_id: terminal.into(),
        }
    }

    #[test]
    fn pending_timer_transitions_to_visible_only_for_matching_generation() {
        let mut hover = HoverDetail::default();
        let a = key("a");
        let b = key("b");
        let gen_a = hover.begin(a.clone(), point(px(55.), px(85.))).unwrap();
        assert_eq!(hover.pending_key(gen_a), Some(&a));

        let gen_b = hover.begin(b.clone(), point(px(149.), px(85.))).unwrap();
        assert_ne!(gen_a, gen_b);
        assert!(!hover.reveal(gen_a, None));
        assert!(hover.visible().is_none());

        assert!(hover.reveal(gen_b, Some(point(px(152.), px(88.)))));
        assert_eq!(hover.visible(), Some((&b, point(px(152.), px(88.)))));
    }

    #[test]
    fn leaving_old_card_does_not_cancel_new_card_hover() {
        let mut hover = HoverDetail::default();
        let a = key("a");
        let b = key("b");
        let gen_a = hover.begin(a.clone(), point(px(55.), px(85.))).unwrap();
        assert!(hover.reveal(gen_a, None));

        let gen_b = hover.begin(b.clone(), point(px(149.), px(85.))).unwrap();
        assert!(!hover.leave(&a));
        assert_eq!(hover.pending_key(gen_b), Some(&b));
        assert!(hover.reveal(gen_b, None));
        assert_eq!(hover.visible().map(|(k, _)| k), Some(&b));
    }

    #[test]
    fn leaving_before_delay_cancels_pending_reveal() {
        let mut hover = HoverDetail::default();
        let a = key("a");
        let gen_a = hover.begin(a.clone(), point(px(55.), px(85.))).unwrap();
        assert!(!hover.leave(&a));
        assert!(!hover.reveal(gen_a, None));
        assert!(hover.visible().is_none());
    }

    #[test]
    fn dismiss_visible_clears_open_detail_without_dropping_pending_hover() {
        let mut hover = HoverDetail::default();
        let a = key("a");
        let gen_a = hover.begin(a.clone(), point(px(55.), px(85.))).unwrap();
        assert!(!hover.dismiss_visible());
        assert_eq!(hover.pending_key(gen_a), Some(&a));

        assert!(hover.reveal(gen_a, None));
        assert!(hover.dismiss_visible());
        assert!(hover.visible().is_none());
    }

    #[test]
    fn active_key_tracks_both_pending_and_visible_states() {
        let mut hover = HoverDetail::default();
        assert_eq!(hover.active_key(), None);

        let a = key("a");
        let gen_a = hover.begin(a.clone(), point(px(55.), px(85.))).unwrap();
        assert_eq!(hover.active_key(), Some(&a));

        assert!(hover.reveal(gen_a, None));
        assert_eq!(hover.active_key(), Some(&a));

        assert!(hover.clear());
        assert_eq!(hover.active_key(), None);
    }

    #[test]
    fn reentering_same_visible_card_preserves_open_detail() {
        let mut hover = HoverDetail::default();
        let a = key("a");
        let gen_a = hover.begin(a.clone(), point(px(55.), px(85.))).unwrap();
        assert!(hover.reveal(gen_a, None));
        assert_eq!(hover.begin(a.clone(), point(px(60.), px(90.))), None);
        assert_eq!(hover.visible(), Some((&a, point(px(55.), px(85.)))));
    }
}
