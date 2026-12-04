use std::collections::BTreeSet;

use corvid_core::layout::Location;
use corvid_protocol::wire::{AgentList, ProgramStatus, TerminalNotification};
use uuid::Uuid;

use crate::osc_agents::OscAgents;
use crate::provider_registry::ProviderRegistry;
use crate::publication::Projection;

#[derive(Default)]
pub(crate) struct Agents {
    osc: OscAgents,
}

impl Agents {
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn with_providers(providers: ProviderRegistry) -> Self {
        Self {
            osc: OscAgents::with_providers(providers),
        }
    }
    pub(crate) fn pending_input_panes(&self) -> BTreeSet<Uuid> {
        self.osc.pending_input_panes().collect()
    }

    pub(crate) fn take_projections(&mut self) -> impl Iterator<Item = Projection> + '_ {
        self.osc.take_projections()
    }

    pub(crate) fn inventory(&self) -> AgentList {
        AgentList {
            agents: self.osc.inventory().collect(),
        }
    }

    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn acknowledge(&mut self, run: Uuid, attention: Uuid) -> Option<u64> {
        self.osc.acknowledge(run, attention)
    }

    pub(crate) fn focus_terminal(&self, run: Uuid) -> Option<Uuid> {
        self.osc.focus_terminal(run)
    }

    pub(crate) fn relocate_terminal(&mut self, terminal: Uuid, location: Location) {
        self.osc.relocate_terminal(terminal, location);
    }

    pub(crate) fn record_program_status(
        &mut self,
        terminal_id: Uuid,
        location: Location,
        status: Option<&ProgramStatus>,
    ) {
        self.osc
            .record_program_status(terminal_id, location, status);
    }

    pub(crate) fn record_terminal_notifications(
        &mut self,
        terminal_id: Uuid,
        location: Location,
        notifications: &[TerminalNotification],
    ) -> bool {
        self.osc
            .record_terminal_notifications(terminal_id, location, notifications, None, false)
    }

    pub(crate) fn record_terminal_input(&mut self, terminal_id: Uuid) -> bool {
        self.osc.record_terminal_input(terminal_id, None)
    }

    pub(crate) fn retire_osc_terminal(&mut self, terminal_id: Uuid) {
        self.osc.retire_terminal(terminal_id);
    }
}
