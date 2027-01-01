use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use corvid_ai_agents::intelligence::{
    AgentBadge, AgentKey, AgentSnapshot, AttentionKey, NormalizedAgent,
};
use corvid_ai_agents::projection::select_next_waiting;
use corvid_plugin_sdk::HostConnection;

use crate::hub::{HubCommand, HubUpdate};
use crate::layout::{
    ActivePress, CapturedSlotTarget, DeckGroupKey, LONG_PRESS_THRESHOLD, LayoutState,
    agent_is_focusable, terminal_target_for_agent,
};
use crate::protocol::{ActionKind, ActionSettings, InboundEvent, LongPressAction, OutboundMessage};
use crate::render::{
    RenderCache, encode_svg_data_uri, render_agent_slot_svg, render_focus_next_svg,
    render_hosts_status_svg, render_queue_page_svg,
};

#[derive(Debug, Default)]
pub struct ControllerEffects {
    pub messages: Vec<OutboundMessage>,
    pub commands: Vec<(String, HubCommand)>,
}

/// Pure, deterministic state machine coordinating Stream Deck events, Hub updates, and SVG output.
#[derive(Debug, Default)]
pub struct StreamDeckController {
    layout: LayoutState,
    render_cache: RenderCache,
    snapshot: Option<AgentSnapshot>,
    snapshot_revision: u64,
    connected: bool,
    assigned_slots: HashMap<String, AgentKey>,
    group_total_pages: HashMap<DeckGroupKey, usize>,
    next_decay_deadline: Option<Instant>,
}

impl StreamDeckController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        match (self.layout.coalesce_deadline(), self.next_decay_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    pub fn handle_inbound(
        &mut self,
        event: InboundEvent,
        now: Instant,
        now_unix_ms: u64,
    ) -> ControllerEffects {
        let mut effects = ControllerEffects::default();
        match event {
            InboundEvent::WillAppear {
                action,
                context,
                device,
                coordinates,
                settings,
            } => {
                let Some(kind) = ActionKind::from_uuid(&action) else {
                    return effects;
                };
                let parsed = ActionSettings::from_value(kind, &settings);
                self.render_cache.invalidate(&context);
                self.layout.upsert_instance(
                    crate::layout::ActionInstance {
                        context,
                        device,
                        kind,
                        coordinates,
                        settings: parsed,
                    },
                    now,
                );
            }
            InboundEvent::WillDisappear { context, .. } => {
                self.render_cache.invalidate(&context);
                self.assigned_slots.remove(&context);
                self.layout.remove_instance(&context, now);
            }
            InboundEvent::DidReceiveSettings {
                context, settings, ..
            } => {
                let Some(kind) = self.layout.instance(&context).map(|inst| inst.kind) else {
                    return effects;
                };
                let parsed = ActionSettings::from_value(kind, &settings);
                self.layout.update_settings(&context, parsed, now);
            }
            InboundEvent::DeviceDidDisconnect { device } => {
                let removed = self.layout.remove_device(&device, now);
                for ctx in removed {
                    self.render_cache.invalidate(&ctx);
                    self.assigned_slots.remove(&ctx);
                }
                self.group_total_pages.retain(|key, _| key.device != device);
            }
            InboundEvent::KeyDown { context, .. } => {
                self.handle_key_down(&context, now, now_unix_ms);
            }
            InboundEvent::KeyUp { context, .. } => {
                self.handle_key_up(&context, now, now_unix_ms, &mut effects);
            }
            InboundEvent::DeviceDidConnect { .. } | InboundEvent::Unknown { .. } => {}
        }
        effects
    }

    pub fn handle_hub_update(
        &mut self,
        update: HubUpdate,
        now: Instant,
        now_unix_ms: u64,
    ) -> ControllerEffects {
        let mut effects = ControllerEffects::default();
        match update {
            HubUpdate::Snapshot(snapshot) => {
                self.snapshot = Some(snapshot);
                self.snapshot_revision = self.snapshot_revision.saturating_add(1);
                self.connected = true;
                self.render_all(now, now_unix_ms, &mut effects.messages);
            }
            HubUpdate::Disconnected => {
                self.connected = false;
                self.next_decay_deadline = None;
                self.assigned_slots.clear();
                self.render_all(now, now_unix_ms, &mut effects.messages);
            }
            HubUpdate::CommandResult { context, ok, error } => {
                if ok {
                    effects.messages.push(OutboundMessage::ShowOk { context });
                } else {
                    effects
                        .messages
                        .push(OutboundMessage::ShowAlert { context });
                    if let Some(message) = error {
                        effects
                            .messages
                            .push(OutboundMessage::LogMessage { message });
                    }
                }
            }
        }
        effects
    }

    pub fn handle_tick(&mut self, now: Instant, now_unix_ms: u64) -> ControllerEffects {
        let mut effects = ControllerEffects::default();
        let layout_due = self.layout.take_dirty_if_due(now);
        let decay_due = self
            .next_decay_deadline
            .is_some_and(|deadline| now >= deadline);
        if layout_due || decay_due {
            if decay_due {
                self.next_decay_deadline = None;
            }
            self.render_all(now, now_unix_ms, &mut effects.messages);
        }
        effects
    }

    fn handle_key_down(&mut self, context: &str, now: Instant, _now_unix_ms: u64) {
        if !self.connected {
            return;
        }
        let Some(instance) = self.layout.instance(context) else {
            return;
        };
        match instance.kind {
            ActionKind::AgentSlot => {
                let Some(&key) = self.assigned_slots.get(context) else {
                    return;
                };
                let Some(agent) = self.find_agent(key) else {
                    return;
                };
                if !agent_is_focusable(agent) {
                    return;
                }
                let long_press_action = match &instance.settings {
                    ActionSettings::AgentSlot(settings) => settings.long_press_action,
                    _ => LongPressAction::Pin,
                };
                let target = CapturedSlotTarget {
                    key,
                    terminal_target: terminal_target_for_agent(agent),
                    pinned: agent.pinned,
                    latest_unseen_attention_id: agent.latest_unseen_attention_id.clone(),
                    long_press_action,
                };
                self.layout.record_press(
                    context.to_owned(),
                    ActivePress::AgentSlot {
                        target,
                        pressed_at: now,
                        snapshot_revision: self.snapshot_revision,
                    },
                );
            }
            ActionKind::QueuePage => {
                let Some(group) = self.layout.group_key_for_instance(context) else {
                    return;
                };
                self.layout.record_press(
                    context.to_owned(),
                    ActivePress::QueuePage {
                        group,
                        pressed_at: now,
                    },
                );
            }
            ActionKind::FocusNext => {
                let (host_filter, include_responses) = match &instance.settings {
                    ActionSettings::FocusNext(settings) => {
                        (settings.host_filter, settings.include_responses)
                    }
                    _ => (None, false),
                };
                self.layout.record_press(
                    context.to_owned(),
                    ActivePress::FocusNext {
                        host_filter,
                        include_responses,
                        pressed_at: now,
                    },
                );
            }
            ActionKind::HostsStatus => {}
        }
    }

    fn handle_key_up(
        &mut self,
        context: &str,
        now: Instant,
        now_unix_ms: u64,
        effects: &mut ControllerEffects,
    ) {
        let Some(press) = self.layout.take_press(context) else {
            if !self.connected
                && self
                    .layout
                    .instance(context)
                    .is_some_and(|inst| inst.kind != ActionKind::HostsStatus)
            {
                effects.messages.push(OutboundMessage::ShowAlert {
                    context: context.to_owned(),
                });
            }
            return;
        };

        if !self.connected {
            effects.messages.push(OutboundMessage::ShowAlert {
                context: context.to_owned(),
            });
            return;
        }

        match press {
            ActivePress::AgentSlot {
                target,
                pressed_at,
                snapshot_revision: _,
            } => {
                // Gesture capture invariant: never redirect a press if compaction replaced this slot.
                if self.assigned_slots.get(context).copied() != Some(target.key) {
                    return;
                }
                let Some(agent) = self.find_agent(target.key) else {
                    return;
                };
                if !agent_is_focusable(agent) {
                    return;
                }
                let elapsed = now.saturating_duration_since(pressed_at);
                if elapsed < LONG_PRESS_THRESHOLD {
                    effects.commands.push((
                        context.to_owned(),
                        HubCommand::FocusTerminal(target.terminal_target),
                    ));
                    return;
                }
                match target.long_press_action {
                    LongPressAction::Pin => {
                        let cmd = if target.pinned {
                            HubCommand::UnpinAgent(target.key)
                        } else {
                            HubCommand::PinAgent(target.key)
                        };
                        effects.commands.push((context.to_owned(), cmd));
                    }
                    LongPressAction::Acknowledge => {
                        let Some(attention_id) = target.latest_unseen_attention_id else {
                            effects.messages.push(OutboundMessage::ShowAlert {
                                context: context.to_owned(),
                            });
                            return;
                        };
                        let attention_key = AttentionKey {
                            host_id: target.key.host_id,
                            epoch: target.key.epoch,
                            terminal_id: target.key.terminal_id,
                            attention_id,
                        };
                        effects.commands.push((
                            context.to_owned(),
                            HubCommand::AcknowledgeAttention(attention_key),
                        ));
                    }
                }
            }
            ActivePress::QueuePage { group, pressed_at } => {
                let elapsed = now.saturating_duration_since(pressed_at);
                if elapsed >= LONG_PRESS_THRESHOLD {
                    self.layout.reset_page(&group);
                } else {
                    let pages = self.group_total_pages.get(&group).copied().unwrap_or(1);
                    self.layout.cycle_page(&group, pages);
                }
                self.render_all(now, now_unix_ms, &mut effects.messages);
            }
            ActivePress::FocusNext {
                host_filter,
                include_responses,
                ..
            } => {
                let target = self
                    .snapshot
                    .as_ref()
                    .and_then(|snapshot| {
                        select_next_waiting(snapshot, host_filter, include_responses, now_unix_ms)
                    })
                    .filter(|agent| agent_is_focusable(agent))
                    .map(terminal_target_for_agent);
                if let Some(target) = target {
                    effects
                        .commands
                        .push((context.to_owned(), HubCommand::FocusTerminal(target)));
                } else {
                    effects.messages.push(OutboundMessage::ShowAlert {
                        context: context.to_owned(),
                    });
                }
            }
        }
    }

    fn find_agent(&self, key: AgentKey) -> Option<&NormalizedAgent> {
        self.snapshot
            .as_ref()?
            .agents
            .iter()
            .find(|agent| agent.key == key)
    }

    fn render_all(&mut self, now: Instant, now_unix_ms: u64, messages: &mut Vec<OutboundMessage>) {
        self.layout.prune_empty_groups();
        let active_groups = self.layout.active_groups();
        self.group_total_pages
            .retain(|key, _| active_groups.contains(key));

        if !self.connected || self.snapshot.is_none() {
            self.assigned_slots.clear();
            self.next_decay_deadline = None;
            let offline_items: Vec<(String, ActionKind)> = self
                .layout
                .instances()
                .map(|inst| (inst.context.clone(), inst.kind))
                .collect();
            for (context, kind) in offline_items {
                let svg = match kind {
                    ActionKind::AgentSlot => render_agent_slot_svg(None, false, None, false),
                    ActionKind::QueuePage => render_queue_page_svg(0, 0, 0, 1, false),
                    ActionKind::FocusNext => render_focus_next_svg(None, 0, false),
                    ActionKind::HostsStatus => render_hosts_status_svg(&[], false),
                };
                self.emit_if_changed(&context, &svg, messages);
            }
            return;
        }

        let snapshot = self.snapshot.clone().expect("checked is_some above");
        let agent_meta: BTreeMap<AgentKey, &str> = snapshot
            .agents
            .iter()
            .map(|agent| (agent.key, agent.provider_display_name.as_str()))
            .collect();
        let ready_host_count = snapshot
            .hosts
            .iter()
            .filter(|host| host.connection == HostConnection::Ready)
            .count();

        let mut next_assigned: HashMap<String, AgentKey> = HashMap::new();
        let mut earliest_decay_unix_ms: Option<u64> = None;

        for group in active_groups {
            let projection = self.layout.project_group(&group, &snapshot, now_unix_ms);
            self.group_total_pages
                .insert(group.clone(), projection.total_pages);
            if let Some(decay_ms) = projection.next_decay_unix_ms {
                earliest_decay_unix_ms =
                    Some(earliest_decay_unix_ms.map_or(decay_ms, |current| current.min(decay_ms)));
            }

            let multi_host = group.host_filter.is_none() && ready_host_count > 1;
            for (context, slot) in projection.slots {
                if let Some(ref occupied) = slot {
                    next_assigned.insert(context.clone(), occupied.key);
                }
                let provider = slot.as_ref().and_then(|s| agent_meta.get(&s.key).copied());
                let svg = render_agent_slot_svg(slot.as_ref(), true, provider, multi_host);
                self.emit_if_changed(&context, &svg, messages);
            }

            let queue_contexts: Vec<String> = self
                .layout
                .instances()
                .filter(|inst| {
                    inst.kind == ActionKind::QueuePage
                        && inst.device == group.device
                        && inst.settings.host_filter() == group.host_filter
                })
                .map(|inst| inst.context.clone())
                .collect();
            let queue_svg = render_queue_page_svg(
                projection.overflow_count,
                projection.overflow_waiting,
                projection.page,
                projection.total_pages,
                true,
            );
            for context in queue_contexts {
                self.emit_if_changed(&context, &queue_svg, messages);
            }
        }

        self.assigned_slots = next_assigned;
        self.next_decay_deadline = earliest_decay_unix_ms.map(|target_ms| {
            let wait_ms = target_ms.saturating_sub(now_unix_ms);
            now + Duration::from_millis(wait_ms)
        });

        let focus_items: Vec<(String, Option<uuid::Uuid>, bool)> = self
            .layout
            .instances()
            .filter_map(|inst| match &inst.settings {
                ActionSettings::FocusNext(settings) if inst.kind == ActionKind::FocusNext => {
                    Some((
                        inst.context.clone(),
                        settings.host_filter,
                        settings.include_responses,
                    ))
                }
                _ => None,
            })
            .collect();
        for (context, host_filter, include_responses) in focus_items {
            let next = select_next_waiting(&snapshot, host_filter, include_responses, now_unix_ms);
            let waiting_count = count_waiting_agents(&snapshot, host_filter, include_responses);
            let svg = render_focus_next_svg(next, waiting_count, true);
            self.emit_if_changed(&context, &svg, messages);
        }

        let host_contexts: Vec<String> = self
            .layout
            .instances()
            .filter(|inst| inst.kind == ActionKind::HostsStatus)
            .map(|inst| inst.context.clone())
            .collect();
        if !host_contexts.is_empty() {
            let svg = render_hosts_status_svg(&snapshot.hosts, true);
            for context in host_contexts {
                self.emit_if_changed(&context, &svg, messages);
            }
        }
    }

    fn emit_if_changed(&mut self, context: &str, svg: &str, messages: &mut Vec<OutboundMessage>) {
        if self.render_cache.should_emit(context, svg) {
            messages.push(OutboundMessage::set_image(
                context.to_owned(),
                encode_svg_data_uri(svg),
            ));
        }
    }
}

fn count_waiting_agents(
    snapshot: &AgentSnapshot,
    host_filter: Option<uuid::Uuid>,
    include_responses: bool,
) -> usize {
    snapshot
        .agents
        .iter()
        .filter(|agent| {
            let host_matches = snapshot.hosts.iter().any(|host| {
                host.host_id == agent.key.host_id
                    && host.connection == HostConnection::Ready
                    && host.epoch == Some(agent.key.epoch)
                    && host_filter.is_none_or(|filter| host.host_id == filter)
            });
            host_matches
                && agent_is_focusable(agent)
                && (agent.pending_requests > 0
                    || agent.unverified_requests > 0
                    || agent.badge == AgentBadge::NeedsInput
                    || agent.badge == AgentBadge::Error
                    || (include_responses && agent.badge == AgentBadge::ResponseObserved))
        })
        .count()
}

#[cfg(test)]
mod tests {
    use corvid_ai_agents::intelligence::{NormalizedAvailability, now_unix_ms};
    use corvid_ai_agents::projection::{DECAY_TICK_MS, MINUTE_MS};
    use corvid_plugin_sdk::HostInfo;
    use uuid::Uuid;

    use super::*;
    use crate::protocol::{ACTION_AGENT_SLOT, ACTION_FOCUS_NEXT, ACTION_QUEUE_PAGE, Coordinates};

    fn make_host(host_id: Uuid, epoch: Uuid, label: &str) -> HostInfo {
        HostInfo {
            host_id,
            label: label.to_owned(),
            connection: HostConnection::Ready,
            epoch: Some(epoch),
            sequence: 1,
        }
    }

    fn make_agent(
        host_id: Uuid,
        epoch: Uuid,
        title: &str,
        badge: AgentBadge,
        pending_requests: u32,
        pending_since_unix_ms: Option<u64>,
        pinned: bool,
    ) -> NormalizedAgent {
        let terminal_id = Uuid::new_v4();
        NormalizedAgent {
            key: AgentKey {
                host_id,
                epoch,
                terminal_id,
            },
            terminal_id,
            workspace_id: Uuid::new_v4(),
            tab_id: Uuid::new_v4(),
            pane_id: Uuid::new_v4(),
            provider_id: "claude".to_owned(),
            provider_display_name: "Claude".to_owned(),
            icon_hint: None,
            accent_color: None,
            availability: NormalizedAvailability::Available,
            badge,
            pending_requests,
            unverified_requests: 0,
            unseen_attention: u32::from(pending_requests > 0),
            latest_unseen_attention_id: (pending_requests > 0).then(|| "attn-1".to_owned()),
            terminal_available: true,
            session_title: Some(title.to_owned()),
            last_observed_unix_ms: Some(100),
            pending_since_unix_ms,
            response_observed_unix_ms: None,
            program_resume: None,
            pinned,
            priority_score: 1.0,
        }
    }

    fn appear_slot(context: &str, col: u32, settings: serde_json::Value) -> InboundEvent {
        InboundEvent::WillAppear {
            action: ACTION_AGENT_SLOT.to_owned(),
            context: context.to_owned(),
            device: "dev-1".to_owned(),
            coordinates: Coordinates {
                column: col,
                row: 0,
            },
            settings,
        }
    }

    #[test]
    fn gesture_capture_prevents_redirecting_click_after_compaction() {
        let mut ctrl = StreamDeckController::new();
        let t0 = Instant::now();
        let now_ms = now_unix_ms();
        let host = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let agent_a = make_agent(host, epoch, "Alpha", AgentBadge::Ready, 0, None, false);
        let agent_b = make_agent(
            host,
            epoch,
            "Beta",
            AgentBadge::NeedsInput,
            1,
            Some(now_ms),
            false,
        );

        ctrl.handle_inbound(appear_slot("s0", 0, serde_json::json!({})), t0, now_ms);
        ctrl.handle_tick(t0 + Duration::from_millis(25), now_ms);
        ctrl.handle_hub_update(
            HubUpdate::Snapshot(AgentSnapshot {
                hosts: vec![make_host(host, epoch, "local")],
                agents: vec![agent_a.clone()],
                attention: Vec::new(),
                generated_unix_ms: now_ms,
            }),
            t0 + Duration::from_millis(30),
            now_ms,
        );

        // User presses Slot 0 showing Alpha.
        ctrl.handle_inbound(
            InboundEvent::KeyDown {
                action: ACTION_AGENT_SLOT.to_owned(),
                context: "s0".to_owned(),
                device: "dev-1".to_owned(),
            },
            t0 + Duration::from_millis(40),
            now_ms,
        );

        // Beta preempts Slot 0 while key is held down.
        ctrl.handle_hub_update(
            HubUpdate::Snapshot(AgentSnapshot {
                hosts: vec![make_host(host, epoch, "local")],
                agents: vec![agent_a, agent_b],
                attention: Vec::new(),
                generated_unix_ms: now_ms + 10,
            }),
            t0 + Duration::from_millis(50),
            now_ms + 10,
        );

        // Releasing must NOT focus Beta.
        let effects = ctrl.handle_inbound(
            InboundEvent::KeyUp {
                action: ACTION_AGENT_SLOT.to_owned(),
                context: "s0".to_owned(),
                device: "dev-1".to_owned(),
            },
            t0 + Duration::from_millis(80),
            now_ms + 40,
        );
        assert!(effects.commands.is_empty());
    }

    #[test]
    fn short_press_focuses_and_long_press_pins_or_acknowledges() {
        let mut ctrl = StreamDeckController::new();
        let t0 = Instant::now();
        let now_ms = 1_000_000;
        let host = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let agent = make_agent(
            host,
            epoch,
            "Alpha",
            AgentBadge::NeedsInput,
            1,
            Some(now_ms - MINUTE_MS),
            false,
        );

        ctrl.handle_inbound(
            appear_slot("s0", 0, serde_json::json!({"longPressAction": "pin"})),
            t0,
            now_ms,
        );
        ctrl.handle_inbound(
            appear_slot(
                "s1",
                1,
                serde_json::json!({"longPressAction": "acknowledge"}),
            ),
            t0,
            now_ms,
        );
        let snap = AgentSnapshot {
            hosts: vec![make_host(host, epoch, "local")],
            agents: vec![agent.clone()],
            attention: Vec::new(),
            generated_unix_ms: now_ms,
        };
        let initial = ctrl.handle_hub_update(HubUpdate::Snapshot(snap), t0, now_ms);
        assert_eq!(initial.messages.len(), 2);

        // Decay timer is scheduled for one-shot boundary.
        assert_eq!(ctrl.next_deadline(), Some(t0 + Duration::from_millis(20)));
        let flushed = ctrl.handle_tick(t0 + Duration::from_millis(20), now_ms);
        assert!(flushed.messages.is_empty(), "render cache suppresses dupes");
        assert_eq!(
            ctrl.next_deadline(),
            Some(t0 + Duration::from_millis(20 + DECAY_TICK_MS))
        );

        // Short press focuses exact terminal.
        ctrl.handle_inbound(
            InboundEvent::KeyDown {
                action: ACTION_AGENT_SLOT.to_owned(),
                context: "s0".to_owned(),
                device: "dev-1".to_owned(),
            },
            t0 + Duration::from_millis(30),
            now_ms,
        );
        let short = ctrl.handle_inbound(
            InboundEvent::KeyUp {
                action: ACTION_AGENT_SLOT.to_owned(),
                context: "s0".to_owned(),
                device: "dev-1".to_owned(),
            },
            t0 + Duration::from_millis(130),
            now_ms,
        );
        assert_eq!(
            short.commands,
            vec![(
                "s0".to_owned(),
                HubCommand::FocusTerminal(terminal_target_for_agent(&agent))
            )]
        );

        // Long press on s0 pins.
        ctrl.handle_inbound(
            InboundEvent::KeyDown {
                action: ACTION_AGENT_SLOT.to_owned(),
                context: "s0".to_owned(),
                device: "dev-1".to_owned(),
            },
            t0 + Duration::from_millis(200),
            now_ms,
        );
        let long_pin = ctrl.handle_inbound(
            InboundEvent::KeyUp {
                action: ACTION_AGENT_SLOT.to_owned(),
                context: "s0".to_owned(),
                device: "dev-1".to_owned(),
            },
            t0 + Duration::from_millis(750),
            now_ms,
        );
        assert_eq!(
            long_pin.commands,
            vec![("s0".to_owned(), HubCommand::PinAgent(agent.key))]
        );
    }

    #[test]
    fn long_press_acknowledges_attention_and_disconnect_blocks_actions() {
        let mut ctrl = StreamDeckController::new();
        let t0 = Instant::now();
        let now_ms = 1_500_000;
        let host = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let agent = make_agent(
            host,
            epoch,
            "NeedsAck",
            AgentBadge::NeedsInput,
            1,
            Some(now_ms - MINUTE_MS),
            false,
        );

        ctrl.handle_inbound(
            appear_slot(
                "s0",
                0,
                serde_json::json!({"longPressAction": "acknowledge"}),
            ),
            t0,
            now_ms,
        );
        ctrl.handle_hub_update(
            HubUpdate::Snapshot(AgentSnapshot {
                hosts: vec![make_host(host, epoch, "local")],
                agents: vec![agent.clone()],
                attention: Vec::new(),
                generated_unix_ms: now_ms,
            }),
            t0,
            now_ms,
        );

        ctrl.handle_inbound(
            InboundEvent::KeyDown {
                action: ACTION_AGENT_SLOT.to_owned(),
                context: "s0".to_owned(),
                device: "dev-1".to_owned(),
            },
            t0 + Duration::from_millis(10),
            now_ms,
        );
        let ack = ctrl.handle_inbound(
            InboundEvent::KeyUp {
                action: ACTION_AGENT_SLOT.to_owned(),
                context: "s0".to_owned(),
                device: "dev-1".to_owned(),
            },
            t0 + Duration::from_millis(550),
            now_ms,
        );
        assert_eq!(
            ack.commands,
            vec![(
                "s0".to_owned(),
                HubCommand::AcknowledgeAttention(AttentionKey {
                    host_id: host,
                    epoch,
                    terminal_id: agent.terminal_id,
                    attention_id: "attn-1".to_owned(),
                })
            )]
        );

        // Disconnecting clears assigned slots, emits an offline image, and blocks focus commands.
        let disc =
            ctrl.handle_hub_update(HubUpdate::Disconnected, t0 + Duration::from_secs(1), now_ms);
        assert_eq!(disc.messages.len(), 1);
        assert!(matches!(disc.messages[0], OutboundMessage::SetImage { .. }));
        ctrl.handle_inbound(
            InboundEvent::KeyDown {
                action: ACTION_AGENT_SLOT.to_owned(),
                context: "s0".to_owned(),
                device: "dev-1".to_owned(),
            },
            t0 + Duration::from_secs(2),
            now_ms,
        );
        let offline_press = ctrl.handle_inbound(
            InboundEvent::KeyUp {
                action: ACTION_AGENT_SLOT.to_owned(),
                context: "s0".to_owned(),
                device: "dev-1".to_owned(),
            },
            t0 + Duration::from_secs(2) + Duration::from_millis(50),
            now_ms,
        );
        assert!(offline_press.commands.is_empty());
        assert!(matches!(
            offline_press.messages.as_slice(),
            [OutboundMessage::ShowAlert { context }] if context == "s0"
        ));
    }

    #[test]
    fn queue_cycles_pages_and_focus_next_respects_filter() {
        let mut ctrl = StreamDeckController::new();
        let t0 = Instant::now();
        let now_ms = 2_000_000;
        let host_a = Uuid::new_v4();
        let epoch_a = Uuid::new_v4();
        let host_b = Uuid::new_v4();
        let epoch_b = Uuid::new_v4();

        let a1 = make_agent(host_a, epoch_a, "A1", AgentBadge::Ready, 0, None, false);
        let a2 = make_agent(host_a, epoch_a, "A2", AgentBadge::Ready, 0, None, false);
        let b1 = make_agent(
            host_b,
            epoch_b,
            "B1",
            AgentBadge::NeedsInput,
            1,
            Some(now_ms),
            false,
        );

        ctrl.handle_inbound(
            appear_slot(
                "s0",
                0,
                serde_json::json!({"hostFilter": host_a.to_string()}),
            ),
            t0,
            now_ms,
        );
        ctrl.handle_inbound(
            InboundEvent::WillAppear {
                action: ACTION_QUEUE_PAGE.to_owned(),
                context: "q0".to_owned(),
                device: "dev-1".to_owned(),
                coordinates: Coordinates { column: 1, row: 0 },
                settings: serde_json::json!({"hostFilter": host_a.to_string()}),
            },
            t0,
            now_ms,
        );
        ctrl.handle_inbound(
            InboundEvent::WillAppear {
                action: ACTION_FOCUS_NEXT.to_owned(),
                context: "n0".to_owned(),
                device: "dev-1".to_owned(),
                coordinates: Coordinates { column: 2, row: 0 },
                settings: serde_json::json!({"hostFilter": host_b.to_string()}),
            },
            t0,
            now_ms,
        );

        ctrl.handle_hub_update(
            HubUpdate::Snapshot(AgentSnapshot {
                hosts: vec![
                    make_host(host_a, epoch_a, "host-a"),
                    make_host(host_b, epoch_b, "host-b"),
                ],
                agents: vec![a1.clone(), a2.clone(), b1.clone()],
                attention: Vec::new(),
                generated_unix_ms: now_ms,
            }),
            t0,
            now_ms,
        );
        assert_eq!(ctrl.assigned_slots.get("s0").copied(), Some(a1.key));

        // Cycling Queue / Page switches Slot 0 to A2.
        ctrl.handle_inbound(
            InboundEvent::KeyDown {
                action: ACTION_QUEUE_PAGE.to_owned(),
                context: "q0".to_owned(),
                device: "dev-1".to_owned(),
            },
            t0 + Duration::from_millis(10),
            now_ms,
        );
        ctrl.handle_inbound(
            InboundEvent::KeyUp {
                action: ACTION_QUEUE_PAGE.to_owned(),
                context: "q0".to_owned(),
                device: "dev-1".to_owned(),
            },
            t0 + Duration::from_millis(50),
            now_ms,
        );
        assert_eq!(ctrl.assigned_slots.get("s0").copied(), Some(a2.key));

        // Focus Next with host_b filter picks B1.
        ctrl.handle_inbound(
            InboundEvent::KeyDown {
                action: ACTION_FOCUS_NEXT.to_owned(),
                context: "n0".to_owned(),
                device: "dev-1".to_owned(),
            },
            t0 + Duration::from_millis(60),
            now_ms,
        );
        let focus = ctrl.handle_inbound(
            InboundEvent::KeyUp {
                action: ACTION_FOCUS_NEXT.to_owned(),
                context: "n0".to_owned(),
                device: "dev-1".to_owned(),
            },
            t0 + Duration::from_millis(100),
            now_ms,
        );
        assert_eq!(
            focus.commands,
            vec![(
                "n0".to_owned(),
                HubCommand::FocusTerminal(terminal_target_for_agent(&b1))
            )]
        );
    }
}
