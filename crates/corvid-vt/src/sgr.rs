use std::fmt::Write as _;

mod clipboard;
mod colors;
mod context;
mod dnd;
mod framer;
mod notifications;
mod pointer;
pub(crate) mod program_resume;
mod program_status;
mod shell_markers;
mod user_vars;
use clipboard::Clipboard;
use colors::{DynamicColors, Event as ColorEvent};
use context::{ContextStack, Event as ContextEvent};
use dnd::{DndState, Event as DndEvent};
use notifications::{Event as NotificationEvent, Notifications};
use pointer::{Event as PointerEvent, PointerStack};
use program_resume::{Event as ProgramResumeEventKind, ProgramResumeHandoff, ProgramResumes};
use program_status::{Event, Programs};
pub(super) use shell_markers::ShellMarker;
use user_vars::{Event as UserVarEvent, UserVars};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct NormalizerHandoff {
    pub program_status: Option<corvid_protocol::wire::ProgramStatus>,
    pub execution_context: Option<corvid_protocol::wire::ExecutionContext>,
    pub base_colors: Option<corvid_protocol::wire::TerminalColors>,
    pub effective_colors: Option<corvid_protocol::wire::TerminalColors>,
    pub pointer_shape: Option<corvid_protocol::wire::PointerShape>,
    pub user_vars: Vec<corvid_protocol::wire::UserVar>,
    pub dnd_accept_mimes: Vec<String>,
    pub program_resume: ProgramResumeHandoff,
}

#[derive(Default)]
pub(super) struct Normalizer {
    parser: vte::Parser,
    clipboard: Option<Clipboard>,
    programs: Programs,
    program_resumes: ProgramResumes,
    notifications: Notifications,
    context: ContextStack,
    colors: DynamicColors,
    pointer: PointerStack,
    user_vars: UserVars,
    dnd: DndState,
    pending_st_marker: Option<ShellMarker>,
    pending_st_dir: Option<corvid_protocol::wire::ReportedDirectory>,
}

pub(super) enum Output<'a> {
    Chunk(&'a [u8]),
    Reply(&'a [u8]),
    Directory(corvid_protocol::wire::ReportedDirectory),
    ShellMarker(ShellMarker),
    ExecutionContextChanged(Option<corvid_protocol::wire::ExecutionContext>),
}

impl Normalizer {
    pub(super) fn process(&mut self, mut bytes: &[u8], mut emit: impl FnMut(Output<'_>)) {
        let mut sgr = Sgr {
            capture_clipboard: self.clipboard.is_some(),
            ..Default::default()
        };
        while !bytes.is_empty() {
            if self.pending_st_marker.is_some() || self.pending_st_dir.is_some() {
                let (first, rest) = bytes.split_at(1);
                let pending_marker = self.pending_st_marker.take();
                let pending_dir = self.pending_st_dir.take();
                self.parser.advance(&mut sgr, first);
                self.advance_sidecars(first, &mut sgr, &mut emit);
                if first == b"\\" {
                    if let Some(dir) = pending_dir {
                        emit(Output::Directory(dir));
                    }
                    if let Some(marker) = pending_marker {
                        emit(Output::ShellMarker(marker));
                    }
                }
                if let Some((dir, awaiting_st)) = sgr.reported_directory.take() {
                    if awaiting_st {
                        self.pending_st_dir = Some(dir);
                    } else {
                        emit(Output::Directory(dir));
                    }
                }
                if let Some((marker, awaiting_st)) = sgr.shell_marker.take() {
                    if awaiting_st {
                        self.pending_st_marker = Some(marker);
                    } else {
                        emit(Output::ShellMarker(marker));
                    }
                }
                bytes = rest;
                continue;
            }
            let consumed = self.parser.advance_until_terminated(&mut sgr, bytes);
            let (chunk, rest) = bytes.split_at(consumed);
            self.advance_sidecars(chunk, &mut sgr, &mut emit);
            if let Some((dir, awaiting_st)) = sgr.reported_directory.take() {
                if awaiting_st {
                    self.pending_st_dir = Some(dir);
                } else {
                    emit(Output::Directory(dir));
                }
            }
            if let Some((marker, awaiting_st)) = sgr.shell_marker.take() {
                if awaiting_st {
                    self.pending_st_marker = Some(marker);
                } else {
                    emit(Output::ShellMarker(marker));
                }
            }
            bytes = rest;
        }
    }

    fn advance_sidecars(&mut self, chunk: &[u8], sgr: &mut Sgr, emit: &mut impl FnMut(Output<'_>)) {
        if let Some(clipboard) = &mut self.clipboard {
            clipboard.advance(chunk, std::mem::take(&mut sgr.clipboard_dispatched));
        }
        let (prefix_reply, suffix_reply) = self.programs.advance(chunk, sgr.program_event.take());
        if let Some(reply) = prefix_reply {
            emit(Output::Reply(reply));
        }
        let (notif_prefix_reply, notif_suffix_reply) = self
            .notifications
            .advance(chunk, sgr.notification_event.take());
        if let Some(reply) = notif_prefix_reply {
            emit(Output::Reply(&reply));
        }
        if self.context.advance(chunk, sgr.context_event.take()) {
            emit(Output::ExecutionContextChanged(self.context.snapshot()));
        }
        self.colors.advance(chunk, sgr.color_event.take());
        self.pointer.advance(chunk, sgr.pointer_event.take());
        self.user_vars.advance(chunk, sgr.user_var_event.take());
        self.dnd.advance(chunk, sgr.dnd_event.take());
        self.program_resumes
            .advance(chunk, sgr.program_resume_event.take());
        if let Some(replacement) = sgr.replacement.take() {
            // Feed the prefix without the final 'm'. The replacement's ESC
            // cancels the pending CSI, even when it began in an earlier chunk.
            emit(Output::Chunk(&chunk[..chunk.len() - 1]));
            emit(Output::Chunk(replacement.as_bytes()));
        } else {
            emit(Output::Chunk(chunk));
        }
        if let Some(reply) = suffix_reply {
            emit(Output::Reply(reply));
        }
        if let Some(reply) = notif_suffix_reply {
            emit(Output::Reply(&reply));
        }
    }

    pub(super) fn configure_clipboard(&mut self, enabled: bool, reset: bool) {
        if !enabled {
            self.clipboard = None;
        } else if reset || self.clipboard.is_none() {
            self.clipboard = Some(Clipboard::default());
        }
    }

    pub(super) fn take_clipboard(&mut self) -> Option<String> {
        self.clipboard.as_mut()?.take()
    }

    pub(super) fn program_status(&self) -> Option<corvid_protocol::wire::ProgramStatus> {
        self.programs.summary()
    }

    pub(super) fn take_program_status_transitions(
        &mut self,
    ) -> Vec<Option<corvid_protocol::wire::ProgramStatus>> {
        self.programs.take_transitions()
    }

    pub(super) fn expire_program_status(&mut self) {
        self.programs.expire_active();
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

    pub(super) fn set_base_colors(&mut self, colors: &corvid_protocol::wire::TerminalColors) {
        self.colors.set_base_colors(colors);
    }

    pub(super) fn effective_colors(&self) -> Option<corvid_protocol::wire::TerminalColors> {
        self.colors.effective_colors()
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

    pub(super) fn set_program_resume_token(&mut self, token: Option<String>) {
        self.program_resumes.set_token(token);
    }

    #[cfg(test)]
    pub(super) fn set_program_resume_clock_for_test(&mut self, now_unix_secs: Option<u64>) {
        self.program_resumes.set_clock_for_test(now_unix_secs);
    }

    pub(super) fn program_resume_records(&self) -> Vec<program_resume::ProgramResumeRecord> {
        self.program_resumes.records()
    }

    pub(super) fn take_program_resume_events(&mut self) -> Vec<program_resume::ProgramResumeEvent> {
        self.program_resumes.take_events()
    }

    pub(super) fn export_handoff(&self) -> NormalizerHandoff {
        NormalizerHandoff {
            program_status: self.programs.summary(),
            execution_context: self.context.snapshot(),
            base_colors: self.colors.base_colors(),
            effective_colors: self.colors.effective_colors(),
            pointer_shape: self.pointer.current(),
            user_vars: self.user_vars.snapshot(),
            dnd_accept_mimes: self.dnd.accept_mimes(),
            program_resume: self.program_resumes.export_handoff(),
        }
    }

    pub(super) fn from_handoff(handoff: NormalizerHandoff) -> Self {
        Self {
            programs: Programs::from_summary(handoff.program_status),
            program_resumes: ProgramResumes::from_handoff(handoff.program_resume),
            context: ContextStack::from_snapshot(handoff.execution_context),
            colors: DynamicColors::from_handoff(handoff.base_colors, handoff.effective_colors),
            pointer: PointerStack::from_current(handoff.pointer_shape),
            user_vars: UserVars::from_snapshot(handoff.user_vars),
            dnd: DndState::from_accept_mimes(handoff.dnd_accept_mimes),
            ..Default::default()
        }
    }
}

#[derive(Default)]
struct Sgr {
    replacement: Option<String>,
    capture_clipboard: bool,
    clipboard_dispatched: bool,
    program_event: Option<Event>,
    notification_event: Option<NotificationEvent>,
    context_event: Option<ContextEvent>,
    color_event: Option<ColorEvent>,
    pointer_event: Option<PointerEvent>,
    user_var_event: Option<UserVarEvent>,
    dnd_event: Option<DndEvent>,
    program_resume_event: Option<ProgramResumeEventKind>,
    shell_marker: Option<(ShellMarker, bool)>,
    reported_directory: Option<(corvid_protocol::wire::ReportedDirectory, bool)>,
}

impl vte::Perform for Sgr {
    fn csi_dispatch(&mut self, params: &vte::Params, intermediates: &[u8], ignore: bool, c: char) {
        if c != 'm' || ignore || !intermediates.is_empty() {
            return;
        }
        if !params
            .iter()
            .any(|group| rgb_without_color_space(group).is_some())
        {
            return;
        }

        // Accept ISO colon RGB with an omitted/default color space. Preserve
        // the grouping and order of the other rendition parameters.
        let mut sgr = String::from("\x1b[");
        for (index, group) in params.iter().enumerate() {
            if index != 0 {
                sgr.push(';');
            }
            let rgb = rgb_without_color_space(group);
            let group = rgb.as_ref().map_or(group, |rgb| rgb.as_slice());
            for (index, value) in group.iter().enumerate() {
                if index != 0 {
                    sgr.push(':');
                }
                write!(sgr, "{value}").unwrap();
            }
        }
        sgr.push('m');
        self.replacement = Some(sgr);
    }

    fn osc_dispatch(&mut self, params: &[&[u8]], bell_terminated: bool) {
        self.clipboard_dispatched =
            self.capture_clipboard && params.first() == Some(&b"52".as_slice());
        self.program_event = match params {
            [b"7501", ..] | [b"9", b"4", ..] => Some(Event::Osc),
            [b"133" | b"633", b"A", ..] => Some(Event::Prompt),
            _ => None,
        };
        self.notification_event = matches!(params, [b"99", ..]).then_some(NotificationEvent::Osc);
        self.context_event = matches!(params, [b"3008", ..]).then_some(ContextEvent::Osc);
        self.color_event = matches!(
            params,
            [
                b"10" | b"11" | b"12" | b"4" | b"110" | b"111" | b"112" | b"104",
                ..
            ]
        )
        .then_some(ColorEvent::Osc);
        self.pointer_event = matches!(params, [b"22", ..]).then_some(PointerEvent::Osc);
        self.user_var_event =
            matches!(params, [b"1337", rest, ..] if rest.starts_with(b"SetUserVar="))
                .then_some(UserVarEvent::Osc);
        self.dnd_event = matches!(params, [b"72", ..]).then_some(DndEvent::Osc);
        self.program_resume_event =
            matches!(params, [b"7577", ..]).then_some(ProgramResumeEventKind::Osc);
        if let Some(dir) = shell_markers::cwd_from_osc(params) {
            self.reported_directory = Some((dir, !bell_terminated));
        } else if let Some(marker) = ShellMarker::from_osc(params) {
            self.shell_marker = Some((marker, !bell_terminated));
        }
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], ignore: bool, byte: u8) {
        if !ignore && intermediates.is_empty() && byte == b'c' {
            self.program_event = Some(Event::Reset);
            self.notification_event = Some(NotificationEvent::Reset);
            self.context_event = Some(ContextEvent::Reset);
            self.color_event = Some(ColorEvent::Reset);
            self.pointer_event = Some(PointerEvent::Reset);
            self.user_var_event = Some(UserVarEvent::Reset);
            self.dnd_event = Some(DndEvent::Reset);
            self.program_resume_event = Some(ProgramResumeEventKind::Reset);
            self.shell_marker = Some((ShellMarker::Reset, false));
        }
    }

    fn terminated(&self) -> bool {
        self.replacement.is_some()
            || self.clipboard_dispatched
            || self.program_event.is_some()
            || self.notification_event.is_some()
            || self.context_event.is_some()
            || self.color_event.is_some()
            || self.pointer_event.is_some()
            || self.user_var_event.is_some()
            || self.dnd_event.is_some()
            || self.program_resume_event.is_some()
            || self.shell_marker.is_some()
            || self.reported_directory.is_some()
    }
}

fn rgb_without_color_space(group: &[u16]) -> Option<[u16; 5]> {
    let &[
        channel @ (38 | 48),
        2,
        0,
        r @ 0..=255,
        g @ 0..=255,
        b @ 0..=255,
    ] = group
    else {
        return None;
    };
    Some([channel, 2, r, g, b])
}
