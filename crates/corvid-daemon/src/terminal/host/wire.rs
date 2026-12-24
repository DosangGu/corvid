use anyhow::{Context, Result, ensure};
use compio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use corvid_core::Viewport;
use corvid_protocol::RENDER_LIMIT;
use corvid_protocol::wire::WheelEncoding;
use corvid_vt::input::{Kind, WriteFailure};
use portable_pty::ExitStatus;
use prost::{Enumeration, Message};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::{EVENT_NOTIFY_CAPABILITY, LIVE_MIGRATE_CAPABILITY};

#[derive(Clone, Copy, Debug, Enumeration, PartialEq, Eq)]
#[repr(i32)]
pub(in crate::terminal) enum Operation {
    Hello = 0,
    Poll = 1,
    Resize = 2,
    Keys = 3,
    Paste = 4,
    Fence = 5,
    Preview = 6,
    Render = 7,
    Retain = 8,
    CancelRetain = 9,
    Stop = 10,
    History = 11,
    ShellHistory = 12,
    SetColors = 13,
    SetKittyGraphics = 14,
    GetImage = 15,
    TickAnimations = 16,
    ExportHandoff = 17,
    CommitMigrate = 18,
    AbortMigrate = 19,
    ExportColdSnapshot = 20,
}

#[derive(Clone, Message, PartialEq)]
pub(super) struct Request {
    #[prost(enumeration = "Operation", tag = "1")]
    pub(super) operation: i32,
    #[prost(uint32, tag = "2")]
    pub(super) rows: u32,
    #[prost(uint32, tag = "3")]
    pub(super) cols: u32,
    #[prost(bytes = "vec", tag = "4")]
    pub(super) bytes: Vec<u8>,
    #[prost(bool, tag = "5")]
    pub(super) incremental: bool,
    #[prost(uint32, tag = "6")]
    pub(super) footer_row: u32,
    #[prost(uint32, tag = "7")]
    pub(super) version: u32,
    #[prost(bool, tag = "8")]
    pub(super) clipboard_enabled: bool,
    #[prost(bool, tag = "9")]
    pub(super) clipboard_reset: bool,
    #[prost(message, optional, tag = "10")]
    pub(super) terminal_colors: Option<corvid_protocol::wire::TerminalColors>,
    #[prost(uint32, tag = "11")]
    pub(super) cell_width_px: u32,
    #[prost(uint32, tag = "12")]
    pub(super) cell_height_px: u32,
    #[prost(uint32, tag = "13")]
    pub(super) image_id: u32,
    #[prost(uint64, tag = "14")]
    pub(super) now_ms: u64,
    #[prost(bool, tag = "15")]
    pub(super) allow_file_transfer: bool,
    #[prost(bool, tag = "16")]
    pub(super) fence: bool,
    #[prost(bool, tag = "17")]
    pub(super) include_kitty_images: bool,
    #[prost(uint64, tag = "18")]
    pub(super) max_snapshot_bytes: u64,
}

#[derive(Message)]
pub(in crate::terminal) struct Response {
    #[prost(bool, tag = "1")]
    pub(in crate::terminal) rejected: bool,
    #[prost(bool, tag = "2")]
    pub(in crate::terminal) changed: bool,
    #[prost(bool, tag = "3")]
    pub(in crate::terminal) paste_pending: bool,
    #[prost(uint32, optional, tag = "4")]
    pub(in crate::terminal) exit_code: Option<u32>,
    #[prost(string, tag = "5")]
    pub(in crate::terminal) signal: String,
    #[prost(uint32, optional, tag = "6")]
    pub(in crate::terminal) pid: Option<u32>,
    #[prost(uint32, tag = "7")]
    pub(super) rows: u32,
    #[prost(uint32, tag = "8")]
    pub(super) cols: u32,
    #[prost(bytes = "vec", tag = "9")]
    pub(super) bytes: Vec<u8>,
    #[prost(uint32, tag = "10")]
    pub(super) version: u32,
    #[prost(uint32, tag = "11")]
    pub(super) failure: u32,
    #[prost(bool, tag = "12")]
    pub(super) partial: bool,
    #[prost(message, optional, tag = "13")]
    pub(super) history: Option<corvid_protocol::wire::TerminalHistory>,
    #[cfg(windows)]
    #[prost(uint64, optional, tag = "14")]
    pub(super) process_created: Option<u64>,
    #[prost(string, tag = "15")]
    pub(in crate::terminal) title: String,
    #[prost(enumeration = "WheelEncoding", tag = "16")]
    pub(super) wheel_encoding: i32,
    #[prost(bool, optional, tag = "17")]
    pub(super) alternate_screen: Option<bool>,
    #[prost(string, optional, tag = "18")]
    pub(in crate::terminal) clipboard: Option<String>,
    #[prost(message, optional, tag = "19")]
    pub(in crate::terminal) program_status: Option<corvid_protocol::wire::ProgramStatus>,
    #[prost(message, optional, tag = "20")]
    pub(in crate::terminal) reported_directory: Option<corvid_protocol::wire::ReportedDirectory>,
    #[prost(enumeration = "corvid_protocol::wire::MouseTrackingMode", tag = "21")]
    pub(super) mouse_tracking: i32,
    #[prost(message, repeated, tag = "22")]
    pub(in crate::terminal) notifications: Vec<corvid_protocol::wire::TerminalNotification>,
    #[prost(message, optional, tag = "23")]
    pub(in crate::terminal) execution_context: Option<corvid_protocol::wire::ExecutionContext>,
    #[prost(message, optional, tag = "24")]
    pub(super) terminal_colors: Option<corvid_protocol::wire::TerminalColors>,
    #[prost(
        enumeration = "corvid_protocol::wire::PointerShape",
        optional,
        tag = "25"
    )]
    pub(super) pointer_shape: Option<i32>,
    #[prost(message, repeated, tag = "26")]
    pub(in crate::terminal) user_vars: Vec<corvid_protocol::wire::UserVar>,
    #[prost(optional, uint32, tag = "27")]
    pub(super) kitty_keyboard_flags: Option<u32>,
    #[prost(optional, bool, tag = "28")]
    pub(super) focus_events: Option<bool>,
    #[prost(message, repeated, tag = "29")]
    pub(super) image_placements: Vec<corvid_protocol::wire::TerminalImagePlacement>,
    #[prost(uint64, tag = "30")]
    pub(super) image_generation: u64,
    #[prost(uint32, tag = "31")]
    pub(super) image_width: u32,
    #[prost(uint32, tag = "32")]
    pub(super) image_height: u32,
    #[prost(bytes = "vec", tag = "33")]
    pub(super) image_png: Vec<u8>,
    #[prost(uint64, optional, tag = "34")]
    pub(super) next_animation_ms: Option<u64>,
    #[prost(string, repeated, tag = "35")]
    pub(super) dnd_accept_mimes: Vec<String>,
    #[prost(message, repeated, tag = "36")]
    pub(in crate::terminal) dnd_requests: Vec<corvid_protocol::wire::TerminalDndRequest>,
    #[prost(message, repeated, tag = "37")]
    pub(in crate::terminal) program_status_transitions: Vec<ProgramStatusTransition>,
    #[prost(optional, bool, tag = "38")]
    pub(super) sgr_pixels_mouse: Option<bool>,
    #[prost(string, tag = "39")]
    pub(in crate::terminal) host_version: String,
    #[prost(string, repeated, tag = "40")]
    pub(in crate::terminal) host_capabilities: Vec<String>,
    #[prost(bytes = "vec", tag = "41")]
    pub(super) handoff_meta: Vec<u8>,
    #[prost(uint32, optional, tag = "42")]
    pub(in crate::terminal) host_pid: Option<u32>,
    #[prost(message, repeated, tag = "43")]
    pub(in crate::terminal) program_resume_events: Vec<ProgramResumeEventWire>,
    #[prost(uint64, tag = "44")]
    pub(super) snapshot_uncompressed_bytes: u64,
    #[prost(bool, tag = "45")]
    pub(super) snapshot_includes_kitty: bool,
    #[prost(uint32, repeated, tag = "46")]
    pub(super) wrapped_rows: Vec<u32>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub(in crate::terminal) struct ProgramResumeEventWire {
    /// 1 = Reported, 2 = Cleared, 3 = Rejected
    #[prost(uint32, tag = "1")]
    pub(in crate::terminal) kind: u32,
    #[prost(uint32, tag = "2")]
    pub(in crate::terminal) pid: u32,
    #[prost(uint64, tag = "3")]
    pub(in crate::terminal) reported_unix_secs: u64,
    #[prost(string, repeated, tag = "4")]
    pub(in crate::terminal) argv: Vec<String>,
    #[prost(string, optional, tag = "5")]
    pub(in crate::terminal) cwd: Option<String>,
}

impl ProgramResumeEventWire {
    pub(in crate::terminal) fn from_vt(event: corvid_vt::ProgramResumeEvent) -> Self {
        match event {
            corvid_vt::ProgramResumeEvent::Reported(record) => Self {
                kind: 1,
                pid: record.pid,
                reported_unix_secs: record.reported_unix_secs,
                argv: record.argv,
                cwd: record.cwd,
            },
            corvid_vt::ProgramResumeEvent::Cleared {
                pid,
                reported_unix_secs,
            } => Self {
                kind: 2,
                pid,
                reported_unix_secs,
                argv: Vec::new(),
                cwd: None,
            },
            corvid_vt::ProgramResumeEvent::Rejected {
                pid,
                reported_unix_secs,
            } => Self {
                kind: 3,
                pid,
                reported_unix_secs,
                argv: Vec::new(),
                cwd: None,
            },
        }
    }

    pub(in crate::terminal) fn into_vt(self) -> Option<corvid_vt::ProgramResumeEvent> {
        match self.kind {
            1 => Some(corvid_vt::ProgramResumeEvent::Reported(
                corvid_vt::ProgramResumeRecord {
                    pid: self.pid,
                    reported_unix_secs: self.reported_unix_secs,
                    argv: self.argv,
                    cwd: self.cwd,
                },
            )),
            2 => Some(corvid_vt::ProgramResumeEvent::Cleared {
                pid: self.pid,
                reported_unix_secs: self.reported_unix_secs,
            }),
            3 => Some(corvid_vt::ProgramResumeEvent::Rejected {
                pid: self.pid,
                reported_unix_secs: self.reported_unix_secs,
            }),
            _ => None,
        }
    }
}

#[derive(Clone, PartialEq, prost::Message)]
pub(in crate::terminal) struct ProgramStatusTransition {
    #[prost(message, optional, tag = "1")]
    pub(in crate::terminal) status: Option<corvid_protocol::wire::ProgramStatus>,
}

impl Response {
    pub(in crate::terminal) fn status(&self) -> Option<ExitStatus> {
        self.exit_code.map(|code| {
            if self.signal.is_empty() {
                ExitStatus::with_exit_code(code)
            } else {
                ExitStatus::with_signal(&self.signal)
            }
        })
    }

    pub(in crate::terminal) fn write_failure(&self) -> Option<WriteFailure> {
        let kind = match self.failure {
            1 => Kind::Keys,
            2 => Kind::Paste,
            3 => Kind::Reply,
            _ => return None,
        };
        Some(WriteFailure {
            kind,
            partial: self.partial,
        })
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone, Message)]
struct TerminalHandoffWire {
    #[prost(uint32, tag = "1")]
    cols: u32,
    #[prost(uint32, tag = "2")]
    rows: u32,
    #[prost(uint32, tag = "3")]
    cell_width_px: u32,
    #[prost(uint32, tag = "4")]
    cell_height_px: u32,
    #[prost(bool, tag = "5")]
    kitty_enabled: bool,
    #[prost(bool, tag = "6")]
    kitty_allow_file_transfer: bool,
    #[prost(bool, optional, tag = "7")]
    current_dark_mode: Option<bool>,
    #[prost(string, tag = "8")]
    title: String,
    #[prost(message, optional, tag = "9")]
    reported_directory: Option<corvid_protocol::wire::ReportedDirectory>,
    #[prost(bool, optional, tag = "10")]
    prompt_phase: Option<bool>,
    #[prost(message, optional, tag = "11")]
    program_status: Option<corvid_protocol::wire::ProgramStatus>,
    #[prost(message, optional, tag = "12")]
    execution_context: Option<corvid_protocol::wire::ExecutionContext>,
    #[prost(message, optional, tag = "13")]
    base_colors: Option<corvid_protocol::wire::TerminalColors>,
    // Retained for backward-compatible wire decoding; active color overrides come from Ghostty snapshot.
    #[prost(message, optional, tag = "14")]
    effective_colors: Option<corvid_protocol::wire::TerminalColors>,
    #[prost(
        enumeration = "corvid_protocol::wire::PointerShape",
        optional,
        tag = "15"
    )]
    pointer_shape: Option<i32>,
    #[prost(message, repeated, tag = "16")]
    user_vars: Vec<corvid_protocol::wire::UserVar>,
    #[prost(string, repeated, tag = "17")]
    dnd_accept_mimes: Vec<String>,
    #[prost(uint32, tag = "18")]
    child_pid: u32,
    #[prost(uint64, optional, tag = "19")]
    child_birth: Option<u64>,
    #[prost(bool, tag = "20")]
    has_pidfd: bool,
    #[prost(uint64, tag = "21")]
    snapshot_len: u64,
    #[prost(string, optional, tag = "22")]
    program_resume_token: Option<String>,
    #[prost(message, repeated, tag = "23")]
    program_resume_records: Vec<ProgramResumeRecordWire>,
    #[prost(message, repeated, tag = "24")]
    program_resume_last_times: Vec<ProgramResumeLastTimeWire>,
    #[prost(uint32, tag = "25")]
    color_stack_depth: u32,
    #[prost(message, repeated, tag = "26")]
    color_stack_entries: Vec<ColorStackEntryWire>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone, Message)]
struct ColorStackEntryWire {
    #[prost(uint32, tag = "1")]
    slot: u32,
    #[prost(uint32, optional, tag = "2")]
    foreground_rgb: Option<u32>,
    #[prost(uint32, optional, tag = "3")]
    background_rgb: Option<u32>,
    #[prost(uint32, optional, tag = "4")]
    cursor_rgb: Option<u32>,
    #[prost(message, repeated, tag = "5")]
    palette_overrides: Vec<corvid_protocol::wire::PaletteOverride>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone, Message)]
struct ProgramResumeRecordWire {
    #[prost(uint32, tag = "1")]
    pid: u32,
    #[prost(uint64, tag = "2")]
    reported_unix_secs: u64,
    #[prost(string, repeated, tag = "3")]
    argv: Vec<String>,
    #[prost(string, optional, tag = "4")]
    cwd: Option<String>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone, Message)]
struct ProgramResumeLastTimeWire {
    #[prost(uint32, tag = "1")]
    pid: u32,
    #[prost(uint64, tag = "2")]
    reported_unix_secs: u64,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn handoff_to_wire(
    handoff: &corvid_vt::TerminalHandoff,
    child_pid: u32,
    child_birth: Option<u64>,
    has_pidfd: bool,
    snapshot_len: u64,
) -> Vec<u8> {
    TerminalHandoffWire {
        cols: handoff.engine.viewport.cols.get().into(),
        rows: handoff.engine.viewport.rows.get().into(),
        cell_width_px: handoff.engine.cell_width_px,
        cell_height_px: handoff.engine.cell_height_px,
        kitty_enabled: handoff.engine.kitty_graphics_policy.enabled,
        kitty_allow_file_transfer: handoff.engine.kitty_graphics_policy.allow_file_transfer,
        current_dark_mode: handoff.engine.current_dark_mode,
        title: handoff.engine.title.clone(),
        reported_directory: handoff.engine.reported_directory.clone(),
        prompt_phase: handoff.engine.prompt_phase,
        program_status: handoff.sidecar.program_status.clone(),
        execution_context: handoff.sidecar.execution_context.clone(),
        base_colors: handoff.engine.base_colors.clone(),
        effective_colors: None,
        pointer_shape: handoff.sidecar.pointer_shape.map(Into::into),
        user_vars: handoff.sidecar.user_vars.clone(),
        dnd_accept_mimes: handoff.sidecar.dnd_accept_mimes.clone(),
        child_pid,
        child_birth,
        has_pidfd,
        snapshot_len,
        program_resume_token: handoff.sidecar.program_resume.token.clone(),
        program_resume_records: handoff
            .sidecar
            .program_resume
            .records
            .iter()
            .map(|record| ProgramResumeRecordWire {
                pid: record.pid,
                reported_unix_secs: record.reported_unix_secs,
                argv: record.argv.clone(),
                cwd: record.cwd.clone(),
            })
            .collect(),
        program_resume_last_times: handoff
            .sidecar
            .program_resume
            .last_times
            .iter()
            .map(|&(pid, reported_unix_secs)| ProgramResumeLastTimeWire {
                pid,
                reported_unix_secs,
            })
            .collect(),
        color_stack_depth: u32::from(handoff.sidecar.color_stack.depth),
        color_stack_entries: handoff
            .sidecar
            .color_stack
            .slots
            .iter()
            .map(|(slot, snapshot)| ColorStackEntryWire {
                slot: u32::from(*slot),
                foreground_rgb: snapshot.foreground_rgb,
                background_rgb: snapshot.background_rgb,
                cursor_rgb: snapshot.cursor_rgb,
                palette_overrides: snapshot
                    .palette_overrides
                    .iter()
                    .map(|&(index, rgb)| corvid_protocol::wire::PaletteOverride {
                        index: u32::from(index),
                        rgb,
                    })
                    .collect(),
            })
            .collect(),
    }
    .encode_to_vec()
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn wire_to_handoff(
    bytes: &[u8],
) -> Result<(corvid_vt::TerminalHandoff, u32, Option<u64>, bool, u64)> {
    let wire = TerminalHandoffWire::decode(bytes)?;
    let size = viewport(wire.cols, wire.rows)?;
    let pointer_shape = wire
        .pointer_shape
        .and_then(|raw| corvid_protocol::wire::PointerShape::try_from(raw).ok());
    let handoff = corvid_vt::TerminalHandoff {
        engine: corvid_vt::GhosttyHandoffMeta {
            viewport: size,
            cell_width_px: wire.cell_width_px,
            cell_height_px: wire.cell_height_px,
            kitty_graphics_policy: corvid_vt::KittyGraphicsPolicy {
                enabled: wire.kitty_enabled,
                allow_file_transfer: wire.kitty_allow_file_transfer,
            },
            current_dark_mode: wire.current_dark_mode,
            title: wire.title,
            reported_directory: wire.reported_directory,
            prompt_phase: wire.prompt_phase,
            base_colors: wire.base_colors,
        },
        sidecar: corvid_vt::NormalizerHandoff {
            program_status: wire.program_status,
            execution_context: wire.execution_context,
            color_stack: corvid_vt::ColorStackHandoff {
                depth: u8::try_from(wire.color_stack_depth).unwrap_or(u8::MAX),
                slots: wire
                    .color_stack_entries
                    .into_iter()
                    .filter_map(|entry| {
                        let slot = u8::try_from(entry.slot).ok()?;
                        let palette_overrides = entry
                            .palette_overrides
                            .into_iter()
                            .filter_map(|item| {
                                u8::try_from(item.index).ok().map(|index| (index, item.rgb))
                            })
                            .collect();
                        Some((
                            slot,
                            corvid_vt::ColorSnapshot {
                                foreground_rgb: entry.foreground_rgb,
                                background_rgb: entry.background_rgb,
                                cursor_rgb: entry.cursor_rgb,
                                palette_overrides,
                            },
                        ))
                    })
                    .collect(),
            },
            pointer_shape,
            user_vars: wire.user_vars,
            dnd_accept_mimes: wire.dnd_accept_mimes,
            program_resume: corvid_vt::ProgramResumeHandoff {
                token: wire.program_resume_token,
                records: wire
                    .program_resume_records
                    .into_iter()
                    .map(|record| corvid_vt::ProgramResumeRecord {
                        pid: record.pid,
                        reported_unix_secs: record.reported_unix_secs,
                        argv: record.argv,
                        cwd: record.cwd,
                    })
                    .collect(),
                last_times: wire
                    .program_resume_last_times
                    .into_iter()
                    .map(|entry| (entry.pid, entry.reported_unix_secs))
                    .collect(),
            },
        },
    };
    Ok((
        handoff,
        wire.child_pid,
        wire.child_birth,
        wire.has_pidfd,
        wire.snapshot_len,
    ))
}

pub(super) fn host_capabilities() -> Vec<String> {
    #[allow(unused_mut)]
    let mut caps = vec![corvid_protocol::KITTY_GRAPHICS_CAPABILITY.to_owned()];
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        caps.push(LIVE_MIGRATE_CAPABILITY.to_owned());
        caps.push(EVENT_NOTIFY_CAPABILITY.to_owned());
    }
    caps
}

pub(super) fn viewport(cols: u32, rows: u32) -> Result<Viewport> {
    Viewport::new(cols.try_into()?, rows.try_into()?).context("invalid terminal host viewport")
}

pub(super) async fn read_message<M: Message + Default>(reader: &mut impl AsyncRead) -> Result<M> {
    let compio::BufResult(result, size) = reader.read_exact([0; 4]).await;
    result?;
    let size = u32::from_be_bytes(size) as usize;
    ensure!(size <= RENDER_LIMIT, "terminal host frame exceeds limit");
    let compio::BufResult(result, bytes) = reader.read_exact(vec![0; size]).await;
    result?;
    Ok(M::decode(bytes.as_slice())?)
}

pub(super) async fn write_message(
    writer: &mut impl AsyncWrite,
    message: impl Message,
) -> Result<()> {
    let size = message.encoded_len();
    ensure!(size <= RENDER_LIMIT, "terminal host frame exceeds limit");
    let mut bytes = Vec::with_capacity(4 + size);
    bytes.extend((size as u32).to_be_bytes());
    message.encode(&mut bytes)?;
    writer.write_all(bytes).await.0?;
    writer.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::super::VERSION;
    use super::*;

    #[compio::test]
    async fn rejects_oversized_frames_before_reading_the_payload() {
        let size = ((RENDER_LIMIT + 1) as u32).to_be_bytes();
        let result = read_message::<Request>(&mut size.as_slice()).await;
        assert!(result.unwrap_err().to_string().contains("exceeds limit"));
    }

    #[compio::test]
    async fn round_trips_the_versioned_terminal_host_request() {
        let mut bytes = [0; 256];
        let mut writer = bytes.as_mut_slice();
        let request = Request {
            operation: Operation::Hello as i32,
            bytes: Uuid::new_v4().as_bytes().to_vec(),
            version: VERSION,
            ..Default::default()
        };
        write_message(&mut writer, request.clone()).await.unwrap();
        let decoded: Request = read_message(&mut bytes.as_slice()).await.unwrap();
        assert_eq!(decoded, request);
    }

    #[compio::test]
    async fn round_trips_program_status_transitions_including_clear() {
        use corvid_protocol::wire::{ProgramPhase, ProgramStatus};

        let mut bytes = [0; 512];
        let mut writer = bytes.as_mut_slice();
        let response = Response {
            program_status_transitions: vec![
                ProgramStatusTransition {
                    status: Some(ProgramStatus {
                        phase: ProgramPhase::Working as i32,
                        app: "claude".to_owned(),
                        osc_7501: true,
                        ..Default::default()
                    }),
                },
                ProgramStatusTransition {
                    status: Some(ProgramStatus {
                        phase: ProgramPhase::Done as i32,
                        app: "claude".to_owned(),
                        osc_7501: true,
                        ..Default::default()
                    }),
                },
                ProgramStatusTransition { status: None },
            ],
            ..Default::default()
        };
        let expected = response.program_status_transitions.clone();
        write_message(&mut writer, response).await.unwrap();
        let decoded: Response = read_message(&mut bytes.as_slice()).await.unwrap();
        assert_eq!(decoded.program_status_transitions, expected);
    }

    #[test]
    fn hello_response_carries_host_version_and_capabilities() {
        let response = Response {
            version: VERSION,
            host_version: env!("CARGO_PKG_VERSION").to_owned(),
            host_capabilities: host_capabilities(),
            ..Default::default()
        };
        let encoded = response.encode_to_vec();
        let decoded = Response::decode(encoded.as_slice()).unwrap();
        assert_eq!(decoded.host_version, env!("CARGO_PKG_VERSION"));
        assert!(
            decoded
                .host_capabilities
                .iter()
                .any(|cap| cap == corvid_protocol::KITTY_GRAPHICS_CAPABILITY)
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn terminal_handoff_wire_round_trips_color_stack_and_handles_legacy_payloads() {
        let base = corvid_protocol::wire::TerminalColors {
            foreground_rgb: Some(0x112233),
            background_rgb: Some(0x010203),
            ansi_palette: corvid_protocol::DEFAULT_ANSI_PALETTE_16.to_vec(),
            dark_mode: Some(true),
            cursor_rgb: Some(0xabcdef),
            extended_palette: Vec::new(),
        };
        let handoff = corvid_vt::TerminalHandoff {
            engine: corvid_vt::GhosttyHandoffMeta {
                viewport: Viewport::new(80, 24).unwrap(),
                cell_width_px: 8,
                cell_height_px: 16,
                kitty_graphics_policy: corvid_vt::KittyGraphicsPolicy::local(),
                current_dark_mode: Some(true),
                title: "test".to_owned(),
                reported_directory: None,
                prompt_phase: None,
                base_colors: Some(base.clone()),
            },
            sidecar: corvid_vt::NormalizerHandoff {
                color_stack: corvid_vt::ColorStackHandoff {
                    depth: 1,
                    slots: vec![(
                        0,
                        corvid_vt::ColorSnapshot {
                            foreground_rgb: Some(0xaa00bb),
                            background_rgb: None,
                            cursor_rgb: Some(0x112233),
                            palette_overrides: vec![(1, 0xff0000), (196, 0x00ff00)],
                        },
                    )],
                },
                ..Default::default()
            },
        };
        let encoded = handoff_to_wire(&handoff, 42, Some(99), true, 128);
        let (decoded, pid, birth, has_pidfd, snap_len) = wire_to_handoff(&encoded).unwrap();
        assert_eq!((pid, birth, has_pidfd, snap_len), (42, Some(99), true, 128));
        assert_eq!(decoded.engine.base_colors, Some(base));
        assert_eq!(decoded.sidecar.color_stack, handoff.sidecar.color_stack);

        let legacy = TerminalHandoffWire {
            cols: 80,
            rows: 24,
            ..Default::default()
        }
        .encode_to_vec();
        let (legacy_decoded, _, _, _, _) = wire_to_handoff(&legacy).unwrap();
        assert_eq!(
            legacy_decoded.sidecar.color_stack,
            corvid_vt::ColorStackHandoff::default()
        );
    }
}
