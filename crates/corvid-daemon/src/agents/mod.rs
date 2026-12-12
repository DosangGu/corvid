pub(crate) mod history;
pub(crate) mod osc;
pub(crate) mod program_resume;
pub(crate) mod provider;
pub(crate) mod provider_registry;

use std::collections::BTreeSet;
use std::sync::Arc;

use corvid_core::agent::ProviderId;
use corvid_core::layout::Location;
use corvid_protocol::wire::{AgentList, ProgramStatus, TerminalNotification};
use uuid::Uuid;

use self::osc::OscAgents;
use self::provider_registry::ProviderRegistry;
use crate::sync::publication::Projection;

#[derive(Default)]
pub(crate) struct Agents {
    osc: OscAgents,
}

impl Agents {
    #[cfg_attr(windows, allow(dead_code))]
    pub(crate) fn with_providers(providers: Arc<ProviderRegistry>) -> Self {
        Self {
            osc: OscAgents::with_providers(providers),
        }
    }

    pub(crate) fn providers(&self) -> &ProviderRegistry {
        self.osc.providers()
    }

    pub(crate) fn provider_id_for_terminal(&self, terminal_id: Uuid) -> Option<ProviderId> {
        self.osc.provider_id_for_terminal(terminal_id)
    }

    pub(crate) fn record_session_id(
        &mut self,
        terminal_id: Uuid,
        location: Location,
        provider_id: Option<ProviderId>,
        session_id: Option<String>,
    ) -> bool {
        self.osc
            .record_session_id(terminal_id, location, provider_id, session_id)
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
            .record_terminal_notifications(terminal_id, location, notifications)
    }

    pub(crate) fn record_terminal_input(&mut self, terminal_id: Uuid) -> bool {
        self.osc.record_terminal_input(terminal_id)
    }

    pub(crate) fn retire_osc_terminal(
        &mut self,
        terminal_id: Uuid,
        epoch: Uuid,
    ) -> Option<crate::agents::history::RunRecord> {
        self.osc.retire_terminal(terminal_id, epoch)
    }
}
