//! Residual OSC/CSI sidecar parsers supplementing `libghostty-vt` callbacks.
//!
//! Handles sequences not yet exposed through the pinned `libghostty-vt` C ABI
//! (`OSC 99`, `OSC 3008`, `OSC 72`, `OSC 1337`, `OSC 22`, `CSI # P/Q/R` color
//! stack, and the `OSC 7501` `session=`/`session_b64=` extension hint) while
//! leaving core VT parsing, `OSC 7501`, `OSC 9;4`, `OSC 52`, `OSC 133`/`633`,
//! `OSC 7577`, and `RIS` with `libghostty-vt`.

// TODO: Retire remaining residual OSC/CSI sidecars once libghostty-vt exposes C callbacks and stack state
// `libghostty-vt 1.1.0` now owns SGR colon-RGB, `OSC 7501`, `OSC 9;4`, `OSC 52`, `OSC 133`, `OSC 633`, `OSC 7577`, and `RIS`.
// Remaining sidecars stay here until upstream exposes C ABI callbacks for `OSC 99`, `OSC 3008`, `OSC 72`, and `OSC 1337` (`SetUserVar`/`SetMark`/`AddAnnotation`), stack/unset semantics for `OSC 22`, and `CSI # P/Q/R` color stack handling.
pub(crate) mod colors;
mod context;
mod dnd;
mod framer;
mod notifications;
mod pointer;
pub(crate) mod program_resume;
pub(crate) mod program_status;
pub(crate) mod shell_markers;
mod user_vars;

use colors::{ColorStackCommand, ColorStackHandoff};
use context::{ContextStack, Event as ContextEvent};
use dnd::{DndState, Event as DndEvent};
use notifications::{Event as NotificationEvent, Notifications};
use pointer::{Event as PointerEvent, PointerStack};
use program_resume::ProgramResumeHandoff;
pub(super) use shell_markers::ShellMarker;
use user_vars::{Event as UserVarEvent, UserVars};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct NormalizerHandoff {
    pub program_status: Option<corvid_protocol::wire::ProgramStatus>,
    pub execution_context: Option<corvid_protocol::wire::ExecutionContext>,
    pub color_stack: ColorStackHandoff,
    pub pointer_shape: Option<corvid_protocol::wire::PointerShape>,
    pub user_vars: Vec<corvid_protocol::wire::UserVar>,
    pub dnd_accept_mimes: Vec<String>,
    pub program_resume: ProgramResumeHandoff,
}

#[derive(Default)]
pub(super) struct Normalizer {
    parser: vte::Parser,
    notifications: Notifications,
    context: ContextStack,
    pointer: PointerStack,
    user_vars: UserVars,
    dnd: DndState,
    pending_st_marker: Option<ShellMarker>,
    pending_st_color_stack: Option<ColorStackCommand>,
}

pub(super) enum Output<'a> {
    Chunk(&'a [u8]),
    Reply(&'a [u8]),
    ShellMarker(ShellMarker),
    ColorStack(ColorStackCommand),
    ExecutionContextChanged(Option<corvid_protocol::wire::ExecutionContext>),
    ProgramSessionHint(String),
}

impl Normalizer {
    pub(super) fn process(&mut self, mut bytes: &[u8], mut emit: impl FnMut(Output<'_>)) {
        let mut sgr = Sgr::default();
        while !bytes.is_empty() {
            if self.pending_st_marker.is_some() || self.pending_st_color_stack.is_some() {
                let (first, rest) = bytes.split_at(1);
                let pending_marker = self.pending_st_marker.take();
                let pending_color_stack = self.pending_st_color_stack.take();
                self.parser.advance(&mut sgr, first);
                self.advance_sidecars(first, &mut sgr, &mut emit);
                if first == b"\\" {
                    if let Some(marker) = pending_marker {
                        emit(Output::ShellMarker(marker));
                    }
                    if let Some(cmd) = pending_color_stack {
                        emit(Output::ColorStack(cmd));
                    }
                }
                self.flush_sgr_outputs(&mut sgr, &mut emit);
                bytes = rest;
                continue;
            }
            let consumed = self.parser.advance_until_terminated(&mut sgr, bytes);
            let (chunk, rest) = bytes.split_at(consumed);
            self.advance_sidecars(chunk, &mut sgr, &mut emit);
            self.flush_sgr_outputs(&mut sgr, &mut emit);
            bytes = rest;
        }
    }

    fn flush_sgr_outputs(&mut self, sgr: &mut Sgr, emit: &mut impl FnMut(Output<'_>)) {
        if let Some((marker, awaiting_st)) = sgr.shell_marker.take() {
            if awaiting_st {
                self.pending_st_marker = Some(marker);
            } else {
                emit(Output::ShellMarker(marker));
            }
        }
        if let Some((cmd, awaiting_st)) = sgr.color_stack.take() {
            if awaiting_st {
                self.pending_st_color_stack = Some(cmd);
            } else {
                emit(Output::ColorStack(cmd));
            }
        }
    }

    fn advance_sidecars(&mut self, chunk: &[u8], sgr: &mut Sgr, emit: &mut impl FnMut(Output<'_>)) {
        let (notif_prefix_reply, notif_suffix_reply) = self
            .notifications
            .advance(chunk, sgr.notification_event.take());
        if let Some(reply) = notif_prefix_reply {
            emit(Output::Reply(&reply));
        }
        if self.context.advance(chunk, sgr.context_event.take()) {
            emit(Output::ExecutionContextChanged(self.context.snapshot()));
        }
        self.pointer.advance(chunk, sgr.pointer_event.take());
        self.user_vars.advance(chunk, sgr.user_var_event.take());
        self.dnd.advance(chunk, sgr.dnd_event.take());
        if let Some(session_id) = sgr.session_hint.take() {
            emit(Output::ProgramSessionHint(session_id));
        }
        emit(Output::Chunk(chunk));
        if let Some(reply) = notif_suffix_reply {
            emit(Output::Reply(&reply));
        }
    }

    pub(super) fn push_desktop_notification(&mut self, title: String, body: String) {
        self.notifications
            .push_desktop_notification(title, body, std::time::Instant::now());
    }

    pub(super) fn take_notifications(
        &mut self,
    ) -> Vec<corvid_protocol::wire::TerminalNotification> {
        self.notifications.take()
    }

    pub(super) fn execution_context(&self) -> Option<corvid_protocol::wire::ExecutionContext> {
        self.context.snapshot()
    }

    pub(super) fn pointer_shape(&self) -> Option<corvid_protocol::wire::PointerShape> {
        self.pointer.current()
    }

    pub(super) fn user_vars(&self) -> Vec<corvid_protocol::wire::UserVar> {
        self.user_vars.snapshot()
    }

    pub(super) fn dnd_accept_mimes(&self) -> Vec<String> {
        self.dnd.accept_mimes()
    }

    pub(super) fn take_dnd_requests(&mut self) -> Vec<corvid_protocol::wire::TerminalDndRequest> {
        self.dnd.take_requests()
    }

    pub(super) fn export_handoff(&self) -> NormalizerHandoff {
        NormalizerHandoff {
            program_status: None,
            execution_context: self.context.snapshot(),
            color_stack: ColorStackHandoff::default(),
            pointer_shape: self.pointer.current(),
            user_vars: self.user_vars.snapshot(),
            dnd_accept_mimes: self.dnd.accept_mimes(),
            program_resume: ProgramResumeHandoff::default(),
        }
    }

    pub(super) fn from_handoff(handoff: NormalizerHandoff) -> Self {
        Self {
            context: ContextStack::from_snapshot(handoff.execution_context),
            pointer: PointerStack::from_current(handoff.pointer_shape),
            user_vars: UserVars::from_snapshot(handoff.user_vars),
            dnd: DndState::from_accept_mimes(handoff.dnd_accept_mimes),
            ..Default::default()
        }
    }
}

#[derive(Default)]
struct Sgr {
    notification_event: Option<NotificationEvent>,
    context_event: Option<ContextEvent>,
    pointer_event: Option<PointerEvent>,
    user_var_event: Option<UserVarEvent>,
    dnd_event: Option<DndEvent>,
    shell_marker: Option<(ShellMarker, bool)>,
    color_stack: Option<(ColorStackCommand, bool)>,
    session_hint: Option<String>,
}

impl vte::Perform for Sgr {
    fn csi_dispatch(&mut self, params: &vte::Params, intermediates: &[u8], ignore: bool, c: char) {
        if let Some(command) = ColorStackCommand::from_csi(params, intermediates, ignore, c) {
            self.color_stack = Some((command, false));
        }
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], bell_terminated: bool) {
        self.notification_event = matches!(params, [b"99", ..]).then_some(NotificationEvent::Osc);
        self.context_event = matches!(params, [b"3008", ..]).then_some(ContextEvent::Osc);
        self.pointer_event = matches!(params, [b"22", ..]).then_some(PointerEvent::Osc);
        self.user_var_event =
            matches!(params, [b"1337", rest, ..] if rest.starts_with(b"SetUserVar="))
                .then_some(UserVarEvent::Osc);
        self.dnd_event = matches!(params, [b"72", ..]).then_some(DndEvent::Osc);
        if let [b"7501", payload] = params
            && let Ok(raw) = std::str::from_utf8(payload)
            && (raw.contains("session=") || raw.contains("session_b64="))
            && let Some(session_id) = program_status::parse_osc7501_session(raw)
        {
            // libghostty-vt dispatches OSC on ESC (0x1B) without waiting for `\`,
            // so emit the session hint before forwarding the terminating chunk.
            self.session_hint = Some(session_id);
        }
        if let Some(command) = ColorStackCommand::from_osc(params) {
            self.color_stack = Some((command, !bell_terminated));
        }
        if let Some(marker) = ShellMarker::from_osc(params) {
            self.shell_marker = Some((marker, !bell_terminated));
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], ignore: bool, byte: u8) {
        if !ignore && intermediates.is_empty() && byte == b'c' {
            self.notification_event = Some(NotificationEvent::Reset);
            self.context_event = Some(ContextEvent::Reset);
            self.pointer_event = Some(PointerEvent::Reset);
            self.user_var_event = Some(UserVarEvent::Reset);
            self.dnd_event = Some(DndEvent::Reset);
            self.color_stack = Some((ColorStackCommand::Reset, false));
        }
    }

    fn terminated(&self) -> bool {
        self.notification_event.is_some()
            || self.context_event.is_some()
            || self.pointer_event.is_some()
            || self.user_var_event.is_some()
            || self.dnd_event.is_some()
            || self.shell_marker.is_some()
            || self.color_stack.is_some()
            || self.session_hint.is_some()
    }
}
