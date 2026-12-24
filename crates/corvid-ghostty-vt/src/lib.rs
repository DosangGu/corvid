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

    static PNG_DECODER_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct PngDecoderGuard<'a> {
        _lock: std::sync::MutexGuard<'a, ()>,
    }

    impl<'a> PngDecoderGuard<'a> {
        fn install(decoder: kitty::graphics::RustPngDecoder) -> Self {
            let lock = PNG_DECODER_TEST_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            kitty::graphics::set_png_decoder(Some(Box::new(decoder))).unwrap();
            Self { _lock: lock }
        }
    }

    impl Drop for PngDecoderGuard<'_> {
        fn drop(&mut self) {
            let _ = kitty::graphics::set_png_decoder(Some(Box::new(
                kitty::graphics::RustPngDecoder::new(),
            )));
        }
    }

    fn encode_png(width: u32, height: u32, color: png::ColorType, pixels: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, width, height);
            encoder.set_color(color);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(pixels).unwrap();
        }
        out
    }

    fn encode_base64(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = chunk.get(1).copied().map_or(0, u32::from);
            let b2 = chunk.get(2).copied().map_or(0, u32::from);
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push(if chunk.len() > 1 {
                TABLE[((n >> 6) & 0x3f) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[(n & 0x3f) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    fn transmit_kitty_png(terminal: &mut Terminal, id: u32, png_bytes: &[u8]) {
        let b64 = encode_base64(png_bytes);
        let seq = format!("\x1b_Ga=T,f=100,i={id};{b64}\x1b\\");
        terminal.vt_write(seq.as_bytes());
    }

    #[test]
    fn registers_rust_png_decoder() {
        let _guard = PngDecoderGuard::install(kitty::graphics::RustPngDecoder::new());
    }

    #[test]
    fn decodes_kitty_png_across_worker_threads() {
        let _guard = PngDecoderGuard::install(kitty::graphics::RustPngDecoder::new());
        let expected = [0x10u8, 0x20, 0x30, 0xff, 0xaa, 0xbb, 0xcc, 0x80];
        let png_bytes = encode_png(2, 1, png::ColorType::Rgba, &expected);

        let handle = std::thread::spawn(move || {
            let mut terminal = Terminal::new(TerminalOptions {
                cols: 20,
                rows: 4,
                ..Default::default()
            })
            .unwrap();
            transmit_kitty_png(&mut terminal, 1, &png_bytes);
            let graphics = terminal.kitty_graphics().unwrap();
            let image = graphics.image(1).expect("image decoded on worker thread");
            (
                image.width().unwrap(),
                image.height().unwrap(),
                image.format().unwrap(),
                image.data().unwrap().to_vec(),
            )
        });

        let (width, height, format, data) = handle.join().unwrap();
        assert_eq!(width, 2);
        assert_eq!(height, 1);
        assert_eq!(format, kitty::graphics::ImageFormat::Rgba);
        assert_eq!(data, expected);
    }

    #[test]
    fn expands_grayscale_png_to_rgba8() {
        let _guard = PngDecoderGuard::install(kitty::graphics::RustPngDecoder::new());
        let png_bytes = encode_png(2, 1, png::ColorType::Grayscale, &[0x12, 0xab]);
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 20,
            rows: 4,
            ..Default::default()
        })
        .unwrap();
        transmit_kitty_png(&mut terminal, 2, &png_bytes);

        let graphics = terminal.kitty_graphics().unwrap();
        let image = graphics.image(2).expect("grayscale png decoded");
        assert_eq!(image.width().unwrap(), 2);
        assert_eq!(image.height().unwrap(), 1);
        assert_eq!(image.format().unwrap(), kitty::graphics::ImageFormat::Rgba);
        assert_eq!(
            image.data().unwrap(),
            &[0x12, 0x12, 0x12, 0xff, 0xab, 0xab, 0xab, 0xff]
        );
    }

    #[test]
    fn rejects_png_exceeding_configured_limits() {
        let _guard =
            PngDecoderGuard::install(kitty::graphics::RustPngDecoder::with_limits(8, 8 * 8 * 4));
        let large_png = encode_png(16, 16, png::ColorType::Rgba, &vec![0xffu8; 16 * 16 * 4]);
        let small_png = encode_png(4, 4, png::ColorType::Rgba, &[0x42u8; 4 * 4 * 4]);
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 20,
            rows: 4,
            ..Default::default()
        })
        .unwrap();

        transmit_kitty_png(&mut terminal, 3, &large_png);
        transmit_kitty_png(&mut terminal, 4, &small_png);

        let graphics = terminal.kitty_graphics().unwrap();
        assert!(graphics.image(3).is_none());
        let accepted = graphics.image(4).expect("4x4 png within limits");
        assert_eq!(accepted.width().unwrap(), 4);
        assert_eq!(accepted.height().unwrap(), 4);
    }

    #[test]
    fn cell_summary_matches_individual_getters() {
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 20,
            rows: 4,
            ..Default::default()
        })
        .unwrap();
        terminal.vt_write(b"A\x1b[1;31m\xe4\xb8\xad\x1b[0me\xcc\x81");
        terminal.vt_write(b"\x1b]8;;https://example.com\x1b\\L\x1b]8;;\x1b\\ ");
        terminal.vt_write(b"\x1b[48;2;1;2;3m \x1b[0m");
        for x in 0..8 {
            let reference = terminal
                .grid_ref(terminal::Point::Viewport(terminal::PointCoordinate {
                    x,
                    y: 0,
                }))
                .unwrap();
            let cell = reference.cell().unwrap();
            let summary = cell.summary().unwrap();
            assert_eq!(summary.codepoint, cell.codepoint().unwrap());
            assert_eq!(summary.content_tag, cell.content_tag().unwrap());
            assert_eq!(summary.wide, cell.wide().unwrap());
            assert_eq!(summary.has_styling, cell.has_styling().unwrap());
            assert_eq!(summary.style_id, cell.style_id().unwrap());
            assert_eq!(summary.has_hyperlink, cell.has_hyperlink().unwrap());
        }
    }

    #[test]
    fn rejects_malformed_png_gracefully() {
        let _guard = PngDecoderGuard::install(kitty::graphics::RustPngDecoder::new());
        let mut terminal = Terminal::new(TerminalOptions {
            cols: 20,
            rows: 4,
            ..Default::default()
        })
        .unwrap();
        transmit_kitty_png(&mut terminal, 5, b"\x89PNG\r\n\x1a\ncorrupt-payload");

        let graphics = terminal.kitty_graphics().unwrap();
        assert!(graphics.image(5).is_none());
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
