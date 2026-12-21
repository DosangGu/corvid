//! Safe Rust API for `libghostty-vt` used inside the Corvid workspace.
//!
//! This crate exposes the slim subset of `libghostty-vt` needed by
//! `corvid-vt`: terminal emulation, render projection, snapshots, Kitty
//! graphics, paste safety, and Unicode width checks.
//!
//! Adapted from `ghostty-vt` 0.9.0 (Apache-2.0) and `libghostty-vt` 0.2.2
//! (MIT OR Apache-2.0).
#![warn(missing_docs)]
#![warn(missing_debug_implementations)]
#![warn(missing_copy_implementations)]
#![allow(
    clippy::missing_errors_doc,
    reason = "underlying C API may return any error outside of expected and
    mitigated situations, and it is not feasible to document them all"
)]

pub use corvid_ghostty_vt_sys as ffi;

pub mod terminal;

pub mod alloc;
pub mod error;
pub mod io;
pub mod kitty;
pub mod paste;
pub mod render;
pub mod screen;
pub mod snapshot;
pub mod style;
pub mod unicode;

#[doc(inline)]
pub use crate::{
    error::Error,
    render::RenderState,
    terminal::{Event, KittyKeyFlags, Options as TerminalOptions, Terminal},
};
pub use ffi::{GHOSTTY_COMMIT, GHOSTTY_VERSION};

pub(crate) fn sys_set<T>(opt: ffi::SysOption::Type, val: *const T) -> error::Result<()> {
    let result = unsafe { ffi::ghostty_sys_set(opt, val.cast()) };
    error::from_result(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_pinned_libghostty_vt_1_1_0_version() {
        assert_eq!(GHOSTTY_VERSION, "1.1.0");
        assert_eq!(ffi::VT_VERSION, c"1.1.0");
    }

    #[test]
    fn writes_text_and_projects_dirty_rows_via_render_state() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 20,
            rows: 4,
            ..Default::default()
        })
        .unwrap();
        terminal.vt_write(b"hello corvid");

        let mut render = RenderState::new().unwrap();
        let mut rows = render::RowIterator::new().unwrap();
        let snap = render.update(&terminal).unwrap();
        let mut row_iter = rows.update(&snap).unwrap();
        let mut saw_dirty = false;
        while let Some((index, _row)) = row_iter.next_dirty() {
            if index == 0 {
                saw_dirty = true;
            }
        }
        assert!(saw_dirty);
        snap.clean().unwrap();
    }

    #[test]
    fn round_trips_snapshot_encode_and_decode() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 20,
            rows: 4,
            ..Default::default()
        })
        .unwrap();
        terminal.vt_write(b"snapshot line");

        let mut encoded = Vec::new();
        snapshot::encode_to(&terminal, &mut encoded).unwrap();
        assert!(!encoded.is_empty());

        let restored = snapshot::Decoder::new(&encoded[..])
            .unwrap()
            .decode()
            .unwrap();
        assert_eq!(restored.cols().unwrap(), 20);
        assert_eq!(restored.rows().unwrap(), 4);
    }

    #[test]
    fn checks_paste_safety_and_1_1_0_skin_tone_grapheme_width() {
        assert!(paste::is_safe("plain text"));
        assert!(!paste::is_safe("bad\x1b[201~text"));
        assert_eq!(unicode::grapheme_width(&['\u{261D}', '\u{1F3FB}']), (2, 2));
    }

    #[test]
    fn registers_rust_png_decoder() {
        kitty::graphics::set_png_decoder(Some(Box::new(kitty::graphics::RustPngDecoder::new())))
            .unwrap();
    }

    #[test]
    fn emits_native_program_status_query_report_and_reset_events() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 40,
            rows: 4,
            ..Default::default()
        })
        .unwrap();
        terminal.vt_write(
            b"\x1b]7501;?\x1b\\\x1b]7501;?\x07\x1b]7501;state=blocked:kind=permission:app=claude:msg=QXBwbHk/\x07\x1bc",
        );
        let events: Vec<Event> = terminal.events().collect();
        assert_eq!(
            events,
            vec![
                Event::PtyWrite(
                    b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\".to_vec()
                ),
                Event::PtyWrite(
                    b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x07".to_vec()
                ),
                Event::ProgramStatus(terminal::ProgramStatusReport {
                    state: terminal::ProgramStatusState::Blocked,
                    kind: terminal::ProgramStatusKind::Permission,
                    progress: None,
                    id: String::new(),
                    app: "claude".into(),
                    title: String::new(),
                    message: "Apply?".into(),
                }),
                Event::ProgressReport {
                    state: terminal::ProgressState::Remove,
                    progress: None,
                },
                Event::ProgramStatus(terminal::ProgramStatusReport {
                    state: terminal::ProgramStatusState::Clear,
                    kind: terminal::ProgramStatusKind::None,
                    progress: None,
                    id: String::new(),
                    app: String::new(),
                    title: String::new(),
                    message: String::new(),
                }),
                Event::Reset,
            ]
        );
    }

    #[test]
    fn emits_semantic_prompt_and_unknown_sequence_events() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 40,
            rows: 4,
            ..Default::default()
        })
        .unwrap();
        terminal.set_unknown_max_bytes(16).unwrap();
        terminal.vt_write(
            b"\x1b]133;A\x07\x1b]133;A;k=c\x07\x1b]133;B\x07\x1b]133;C\x07\x1b]133;D;7\x07\
              \x1b]633;P;Cwd=/tmp\x07\
              \x1b]7577;pid=123:time=456:argv=bHM=\x1b\\\
              \x1b]633;cancelled\x18",
        );
        let events: Vec<Event> = terminal.events().collect();
        assert_eq!(
            events,
            vec![
                Event::SemanticPrompt(terminal::SemanticPromptEvent {
                    kind: terminal::SemanticPromptKind::PromptStart,
                    prompt_kind: terminal::SemanticPromptPromptKind::Primary,
                    exit_code: None,
                    command: String::new(),
                    error: String::new(),
                }),
                Event::SemanticPrompt(terminal::SemanticPromptEvent {
                    kind: terminal::SemanticPromptKind::PromptStart,
                    prompt_kind: terminal::SemanticPromptPromptKind::Continuation,
                    exit_code: None,
                    command: String::new(),
                    error: String::new(),
                }),
                Event::SemanticPrompt(terminal::SemanticPromptEvent {
                    kind: terminal::SemanticPromptKind::InputStart,
                    prompt_kind: terminal::SemanticPromptPromptKind::Primary,
                    exit_code: None,
                    command: String::new(),
                    error: String::new(),
                }),
                Event::SemanticPrompt(terminal::SemanticPromptEvent {
                    kind: terminal::SemanticPromptKind::OutputStart,
                    prompt_kind: terminal::SemanticPromptPromptKind::Primary,
                    exit_code: None,
                    command: String::new(),
                    error: String::new(),
                }),
                Event::SemanticPrompt(terminal::SemanticPromptEvent {
                    kind: terminal::SemanticPromptKind::CommandEnd,
                    prompt_kind: terminal::SemanticPromptPromptKind::Primary,
                    exit_code: Some(7),
                    command: String::new(),
                    error: String::new(),
                }),
                Event::UnknownSequence(terminal::UnknownSequence::Osc {
                    truncated: false,
                    content: b"633;P;Cwd=/tmp".to_vec(),
                    terminator: terminal::OscTerminator::Bel,
                }),
                Event::UnknownSequence(terminal::UnknownSequence::Osc {
                    truncated: true,
                    content: b"7577;pid=123:tim".to_vec(),
                    terminator: terminal::OscTerminator::St,
                }),
            ]
        );
    }

    #[test]
    fn observer_reads_mid_burst_cursor_and_tracked_grid_refs() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 20,
            rows: 6,
            ..Default::default()
        })
        .unwrap();
        let mut captured = Vec::new();
        terminal.vt_write_with_observer(
            b"\x1b]133;A\x07$ \x1b]133;C\x07\r\nout\r\n\x1b]133;D;0\x07",
            |view, event| {
                if let Event::SemanticPrompt(sp) = event {
                    let x = view.cursor_x().unwrap();
                    let y = view.cursor_y().unwrap();
                    let tracked = view
                        .track_grid_ref(terminal::Point::Active(terminal::PointCoordinate {
                            x,
                            y: u32::from(y),
                        }))
                        .unwrap();
                    let point = tracked
                        .point(terminal::PointSpace::Screen)
                        .unwrap()
                        .unwrap();
                    captured.push((sp.kind, point.x, point.y));
                }
            },
        );
        assert_eq!(
            captured,
            vec![
                (terminal::SemanticPromptKind::PromptStart, 0, 0),
                (terminal::SemanticPromptKind::OutputStart, 2, 0),
                (terminal::SemanticPromptKind::CommandEnd, 0, 2),
            ]
        );
        assert!(!terminal.has_events());
    }

    #[test]
    fn reports_memory_usage_and_scrollback_compression() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 100,
            rows: 30,
            max_scrollback: 8 * 1024 * 1024,
        })
        .unwrap();
        let line = b"a repeated line in the scrollback buffer\r\n".repeat(2600);
        terminal.vt_write(&line);

        let before = terminal.memory_usage().unwrap();
        assert!(before.primary_pages > 1);
        assert!(before.primary_virtual_bytes >= before.primary_resident_bytes);

        #[cfg(all(
            target_pointer_width = "64",
            any(target_os = "linux", target_os = "macos", windows)
        ))]
        assert!(before.compression_supported);

        let result = terminal.compress(terminal::CompressionMode::Full).unwrap();
        let after = terminal.memory_usage().unwrap();
        if before.compression_supported {
            assert_eq!(result, terminal::CompressionResult::Complete);
            assert!(after.primary_compressed_pages > 0);
            assert!(after.primary_compressed_bytes > 0);
            assert!(after.primary_resident_bytes < before.primary_resident_bytes);
            assert!(after.primary_resident_bytes < after.primary_virtual_bytes);
        } else {
            assert_eq!(result, terminal::CompressionResult::Unsupported);
            assert_eq!(after.primary_compressed_pages, 0);
        }
    }
}
