mod benchmark;
mod qualification;

use std::fmt::Write as _;

fn clipboard_sequence(text: &[u8], terminator: &[u8]) -> Vec<u8> {
    use base64::{Engine, engine::general_purpose::STANDARD};

    let mut sequence = b"\x1b]52;c;".to_vec();
    sequence.extend(STANDARD.encode(text).bytes());
    sequence.extend(terminator);
    sequence
}

#[test]
fn program_status_prefers_a_blocked_child_and_restores_progress_after_reset() {
    let mut terminal = terminal(80, 24);
    terminal.process(b"\x1b]9;4;1;35\x07").unwrap();
    assert_eq!(terminal.program_status().unwrap().progress, Some(35));
    terminal
        .process(b"\x1b]7501;state=idle:app=build\x07")
        .unwrap();
    for bytes in b"\x1b]7501;state=blocked:id=check/tests:kind=auth:msg=c2lnbiBpbg\x1b\\".chunks(3)
    {
        terminal.process(bytes).unwrap();
    }
    let blocked = terminal.program_status().unwrap();
    assert_eq!(
        blocked.phase(),
        corvid_protocol::wire::ProgramPhase::Blocked
    );
    assert_eq!(
        blocked.wait_kind(),
        corvid_protocol::wire::ProgramWaitKind::Auth
    );
    assert_eq!(blocked.message, "sign in");
    assert_eq!(blocked.app, "build");
    terminal
        .process(b"\x1b]9;4;1;80\x07\x1b]7501;state=clear:id=check\x07")
        .unwrap();
    assert_eq!(
        terminal.program_status().unwrap().phase(),
        corvid_protocol::wire::ProgramPhase::Idle
    );

    terminal
        .process(b"\x1b]7501;state=working:id=test\x07\x1b]133;A\x07")
        .unwrap();
    assert_eq!(
        terminal.program_status().unwrap().phase(),
        corvid_protocol::wire::ProgramPhase::Idle
    );
    terminal
        .process(b"\x1b]7501;state=done:id=test\x07\x1b]133;A\x07")
        .unwrap();
    assert_eq!(
        terminal.program_status().unwrap().phase(),
        corvid_protocol::wire::ProgramPhase::Done
    );
    terminal.process(b"\x1bc\x1b]9;4;1;80\x07").unwrap();
    assert_eq!(terminal.program_status().unwrap().progress, Some(80));
}

#[test]
fn program_status_rejects_invalid_reports_and_replies_once_on_complete_queries() {
    let mut terminal = terminal(80, 24);
    assert!(terminal.process(b"\x1b]7501;?").unwrap().is_empty());
    let reply = terminal.process(b"\x1b\\").unwrap();
    assert_eq!(
        reply,
        b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\"
    );
    let mut split_reply = terminal.process(b"\x1b]7501;?\x1b").unwrap();
    split_reply.extend_from_slice(&terminal.process(b"\\").unwrap());
    assert_eq!(
        split_reply,
        b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\"
    );
    terminal.process(b"\x1b]7501;state=done\x07").unwrap();
    terminal
        .process(b"\x1b]7501;state=blocked:id=/bad\x07")
        .unwrap();
    terminal
        .process(b"\x1b]7501;state=blocked:msg=AA==\x07")
        .unwrap();
    terminal.process(b"\x1b]7501;state=blocked\x18").unwrap();
    terminal.process(b"\x1b]7501;state=blocked\x1a").unwrap();
    let oversized = format!("\x1b]7501;state=blocked:msg={}\x07", "A".repeat(4096));
    terminal.process(oversized.as_bytes()).unwrap();
    assert_eq!(
        terminal.program_status().unwrap().phase(),
        corvid_protocol::wire::ProgramPhase::Done
    );
}

#[test]
fn program_status_query_replies_in_fifo_order_before_da1() {
    let expected_st = format!(
        "\x1bP>|ghostty {} (corvid {})\x1b\\\x1b[?0u\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\\x1b[?6c",
        crate::GHOSTTY_COMPAT_VERSION,
        env!("CARGO_PKG_VERSION")
    );
    let expected_bel = format!(
        "\x1bP>|ghostty {} (corvid {})\x1b\\\x1b[?0u\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x07\x1b[?6c",
        crate::GHOSTTY_COMPAT_VERSION,
        env!("CARGO_PKG_VERSION")
    );

    let mut st_terminal = terminal(80, 24);
    let st_reply = st_terminal
        .process(b"\x1b[>0q\x1b[?u\x1b]7501;?\x1b\\\x1b[c")
        .unwrap();
    assert_eq!(st_reply, expected_st.as_bytes());

    let mut bel_terminal = terminal(80, 24);
    let bel_reply = bel_terminal
        .process(b"\x1b[>0q\x1b[?u\x1b]7501;?\x07\x1b[c")
        .unwrap();
    assert_eq!(bel_reply, expected_bel.as_bytes());

    let mut mid_split_terminal = terminal(80, 24);
    assert!(
        mid_split_terminal
            .process(b"\x1b]7501;")
            .unwrap()
            .is_empty()
    );
    let mid_split_reply = mid_split_terminal.process(b"?\x1b\\\x1b[c").unwrap();
    assert_eq!(
        mid_split_reply,
        b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\\x1b[?6c"
    );

    let mut split_terminal = terminal(80, 24);
    let mut split_reply = split_terminal.process(b"\x1b]7501;?\x1b").unwrap();
    split_reply.extend_from_slice(&split_terminal.process(b"\\\x1b[c").unwrap());
    assert_eq!(
        split_reply,
        b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\\x1b[?6c"
    );
}

#[test]
fn copies_complete_unicode_clipboard_text_across_chunks() {
    let mut terminal = TerminalScreen::new(Viewport::new(40, 5).unwrap()).unwrap();
    terminal.configure_clipboard(true, false);
    let text = "한글 🐦\nsecond line\n".repeat(300);
    for chunk in clipboard_sequence(text.as_bytes(), b"\x1b\\").chunks(7) {
        assert!(terminal.process(chunk).unwrap().is_empty());
    }
    assert_eq!(terminal.take_clipboard().as_deref(), Some(text.as_str()));
    assert!(terminal.take_clipboard().is_none());

    terminal.process(b"\x1b]52;;aGVsbG8=\x07").unwrap();
    assert_eq!(terminal.take_clipboard().as_deref(), Some("hello"));
    terminal.process(b"visible").unwrap();
    assert_eq!(terminal.engine.screen().unwrap().contents(), "visible");
}

#[test]
fn ignores_disabled_invalid_and_stale_clipboard_requests() {
    let mut terminal = TerminalScreen::new(Viewport::new(40, 5).unwrap()).unwrap();
    let valid = b"\x1b]52;c;aGVsbG8=\x07";
    terminal.process(valid).unwrap();
    assert!(terminal.take_clipboard().is_none());
    terminal.configure_clipboard(true, false);
    for invalid in [
        &b"\x1b]52;c;?\x07"[..],
        &b"\x1b]52;p;aGVsbG8=\x07"[..],
        &b"\x1b]52;c;!!!\x07"[..],
        &b"\x1b]52;c;aGVs bG8=\x07"[..],
        &b"\x1b]52;c;aGVsbG8=\x18"[..],
        &b"\x1b]52;c;aGVsbG8=\x1a"[..],
        &b"\x1b]52;c;/w==\x07"[..],
        &b"\x1b]52;c;AA==\x07"[..],
        &b"\x1b]52;c;\x07"[..],
    ] {
        assert!(terminal.process(invalid).unwrap().is_empty());
        assert!(terminal.take_clipboard().is_none());
    }
    terminal.process(&valid[..10]).unwrap();
    terminal.configure_clipboard(true, true);
    terminal.process(&valid[10..]).unwrap();
    assert!(terminal.take_clipboard().is_none());

    terminal.process(b"\x1b]52;c;aGVsbG8=\x1b").unwrap();
    terminal.configure_clipboard(true, true);
    terminal.process(b"\\").unwrap();
    assert!(terminal.take_clipboard().is_none());
    terminal.process(valid).unwrap();
    assert_eq!(terminal.take_clipboard().as_deref(), Some("hello"));

    // libghostty-vt accepts optional base64 padding per Kitty/OSC 52 spec.
    terminal.process(b"\x1b]52;c;aGVsbG8\x07").unwrap();
    assert_eq!(terminal.take_clipboard().as_deref(), Some("hello"));
}

#[test]
fn enforces_clipboard_limit_without_copying_a_truncated_prefix() {
    use corvid_protocol::CLIPBOARD_WRITE_MAX_BYTES;

    let mut terminal = TerminalScreen::new(Viewport::new(40, 5).unwrap()).unwrap();
    terminal.configure_clipboard(true, false);
    for length in [
        CLIPBOARD_WRITE_MAX_BYTES + 1,
        CLIPBOARD_WRITE_MAX_BYTES * 2,
        CLIPBOARD_WRITE_MAX_BYTES,
    ] {
        let text = vec![b'x'; length];
        terminal
            .process(&clipboard_sequence(&text, b"\x07"))
            .unwrap();
        let expected =
            (length == CLIPBOARD_WRITE_MAX_BYTES).then(|| String::from_utf8(text).unwrap());
        assert_eq!(terminal.take_clipboard(), expected);
    }
}

use super::*;
use corvid_protocol::ansi_screen::Decoder;
use std::num::NonZeroU16;
use vt100::{Color, Parser};

fn terminal(cols: u16, rows: u16) -> TerminalScreen {
    TerminalScreen::new(Viewport::new(cols, rows).unwrap()).unwrap()
}

#[test]
fn captures_fragmented_osc_titles_without_changing_terminal_cells() {
    let mut terminal = terminal(80, 24);
    terminal.process(b"content").unwrap();
    for byte in "\x1b]0; 한글; build 🐦 \x07".as_bytes() {
        terminal.process(&[*byte]).unwrap();
    }
    assert_eq!(terminal.title(), " 한글; build 🐦 ");
    assert_eq!(terminal.engine.screen().unwrap().contents(), "content");
    terminal.process(b"\x1b]2;next").unwrap();
    assert_eq!(terminal.title(), " 한글; build 🐦 ");
    terminal.process(b"\x1b\\").unwrap();
    assert_eq!(terminal.title(), "next");
    terminal
        .process(b"\x1b]1;icon only\x07\x1b]52;c;clipboard\x07")
        .unwrap();
    assert_eq!(terminal.title(), "next");
    terminal.process(b"\x1b]2;\x07").unwrap();
    assert_eq!(terminal.title(), "");
}

#[test]
fn renders_fragmented_unicode_with_wide_and_combining_cells() {
    let mut terminal = terminal(80, 24);
    for byte in "한글 e\u{301}".as_bytes() {
        terminal.process(&[*byte]).unwrap();
    }

    let screen = terminal.engine.screen().unwrap();
    assert_eq!(screen.cell(0, 0).unwrap().contents(), "한");
    assert!(screen.cell(0, 1).unwrap().is_wide_continuation());
    assert_eq!(screen.cell(0, 2).unwrap().contents(), "글");
    assert_eq!(screen.cell(0, 5).unwrap().contents(), "e\u{301}");
}

#[test]
fn redraw_reconstructs_grid_colors_and_input_modes() {
    let mut child = terminal(80, 24);
    child.process(b"original\x1b[?1049h\x1b[H").unwrap();
    child
        .process(b"\x1b[38;2;6;7;8m\x1b[48;5;42mA\x1b[?25l\x1b[?1h\x1b=\x1b[?2004h")
        .unwrap();

    let viewport = Viewport::new(80, 24).unwrap();
    let mut outer = Parser::new(viewport.rows, viewport.cols, 0);
    outer.process(b"stale\x1b[2;5r\x1b[?6h");
    let frame = child.redraw(Viewport::new(80, 24).unwrap()).unwrap();
    outer.process(frame.as_bytes());

    let screen = outer.screen();
    let cell = screen.cell(0, 0).unwrap();
    assert_eq!(screen.contents(), "A");
    assert_eq!(cell.fgcolor(), Color::Rgb(6, 7, 8));
    assert_eq!(cell.bgcolor(), Color::Idx(42));
    assert_eq!(screen.cursor_position(), (0, 1));
    assert!(screen.hide_cursor());
    assert!(screen.application_cursor());
    assert!(screen.application_keypad());
    assert!(screen.bracketed_paste());

    child.process(b"\x1b[?1049l").unwrap();
    assert_eq!(child.engine.screen().unwrap().contents(), "original");
}

#[test]
fn redraw_preserves_fragmented_colon_rgb_and_later_sgr_parameters() {
    let viewport = Viewport::new(80, 24).unwrap();
    let mut child = TerminalScreen::new(viewport).unwrap();
    let ansi = b"\x1b[2;38:2::239:229:219;48:2:0:216:226:236;4mA\x1b[38:2::240:230:220;39;22mB";
    for byte in ansi {
        child.process(&[*byte]).unwrap();
    }

    let mut client = Parser::new(viewport.rows, viewport.cols, 0);
    client.process(child.redraw(viewport).unwrap().as_bytes());
    let a = client.screen().cell(0, 0).unwrap();
    assert_eq!(a.contents(), "A");
    assert_eq!(a.fgcolor(), Color::Rgb(239, 229, 219));
    assert_eq!(a.bgcolor(), Color::Rgb(216, 226, 236));
    assert!(a.dim());
    assert!(a.underline());

    let b = client.screen().cell(0, 1).unwrap();
    assert_eq!(b.contents(), "B");
    assert_eq!(b.fgcolor(), Color::Default);
    assert_eq!(b.bgcolor(), a.bgcolor());
    assert!(!b.dim());
}

#[test]
fn rgb_normalization_respects_csi_cancellation_and_osc_titles() {
    let mut screen = terminal(80, 24);
    screen
        .process(b"\x1b[31m\x1b[38:2::239:229:219\x18m\x1b]2;38:2::240:230:220m\x07A")
        .unwrap();

    assert_eq!(screen.title(), "38:2::240:230:220m");
    let snapshot = screen.engine.screen().unwrap();
    assert_eq!(snapshot.contents(), "mA");
    assert_eq!(
        snapshot.cell(0, 1).unwrap().style.fg,
        corvid_protocol::ansi_screen::Color::Indexed(1)
    );
}

#[test]
fn status_row_preserves_pending_wrap_and_drawing_attributes() {
    let mut inner = terminal(12, 4);
    inner
        .process(b"\x1b[?1049h\x1b[31m\x1b[4;1Habcdefghijkl")
        .unwrap();
    let viewport = Viewport::new(12, 5).unwrap();
    let mut outer = Decoder::new(viewport.rows, viewport.cols);
    let footer = (5, "\x1b[0;30;46m\x1b[2KCORVID");
    let full = inner.render(None, viewport, Some(footer)).unwrap();
    outer.process(full.as_bytes());
    assert_eq!(
        outer.screen().cursor_position(),
        inner.engine.screen().unwrap().cursor_position()
    );
    assert_eq!(
        outer.screen().cursor.style.fg,
        corvid_protocol::ansi_screen::Color::Indexed(1)
    );

    let previous = inner.snapshot().unwrap();
    inner.process(b"Z").unwrap();
    let diff = inner.render(Some(&previous), viewport, None).unwrap();
    outer.process(diff.as_bytes());
    let content = inner.engine.screen().unwrap();
    let composed = outer.screen();
    for row in 0..4 {
        for col in 0..12 {
            assert_eq!(
                composed.cell(row, col),
                content.cell(row, col),
                "cell {row},{col}"
            );
        }
    }
    assert_eq!(composed.cell(4, 0).unwrap().contents(), "C");
    assert_eq!(
        composed.cell(4, 11).unwrap().style.bg,
        corvid_protocol::ansi_screen::Color::Indexed(6)
    );
    assert_eq!(composed.cursor_position(), content.cursor_position());
}

#[test]
fn renders_wrapped_rows_and_diffs_inside_a_larger_outer_tty() {
    let viewport = Viewport::new(12, 8).unwrap();
    let mut inner = terminal(8, 4);
    let mut outer = Decoder::new(viewport.rows, viewport.cols);
    let footer = (8, "\x1b[0;30;46m\x1b[2KCORVID");
    outer.process(b"\x1b[6;1Hstale\x1b[1;9Hstale");
    inner
        .process(b"\x1b[31mabcdefghW\x1b[4;6H\x1b[46m\x1b[K")
        .unwrap();
    let frame = inner.render(None, viewport, Some(footer)).unwrap();
    outer.process(frame.as_bytes());

    let previous = inner.snapshot().unwrap();
    assert_eq!(outer.screen().cell(1, 0), previous.0.cell(1, 0));
    assert_eq!(
        outer.screen().cell(3, 8).unwrap().style.bg,
        corvid_protocol::ansi_screen::Color::Default
    );

    inner.process(b"\x1b[0m\x1b[4;1HijklmnopZ").unwrap();
    let frame = inner.render(Some(&previous), viewport, None).unwrap();
    outer.process(frame.as_bytes());

    let expected = inner.engine.screen().unwrap();
    let composed = outer.screen();
    for row in 0..4 {
        for col in 0..8 {
            assert_eq!(composed.cell(row, col), expected.cell(row, col));
        }
        assert!(!composed.cell(row, 8).unwrap().has_contents());
        assert_eq!(
            composed.cell(row, 8).unwrap().style.bg,
            corvid_protocol::ansi_screen::Color::Default
        );
    }
    assert!(!composed.cell(5, 0).unwrap().has_contents());
    assert_eq!(composed.cell(7, 0).unwrap().contents(), "C");
    assert_eq!(composed.cursor_position(), expected.cursor_position());
}

#[test]
fn preserves_wrapped_rows_trailing_spaces_and_wide_spacers_across_render_round_trip() {
    let viewport = Viewport::new(6, 10).unwrap();
    let mut inner = terminal(6, 10);
    inner.process(b"abcdefghi\r\n").unwrap();
    inner.process(b"hello world\r\n").unwrap();
    inner.process(b"\x1b[44mhello world\x1b[0m\r\n").unwrap();
    inner.process("abcde한f\r\n".as_bytes()).unwrap();
    inner.process("abcd\x1b[44m \x1b[0m한f".as_bytes()).unwrap();

    let snapshot = inner.snapshot().unwrap();
    assert_eq!(snapshot.wrapped_rows(), vec![0, 2, 4, 6, 8]);
    let expected = "abcdefghi\nhello world\nhello world\nabcde한f\nabcd 한f";
    assert_eq!(snapshot.contents(), expected);

    let frame = inner.render(None, viewport, None).unwrap();
    let mut client = Decoder::new(viewport.rows, viewport.cols);
    client.process(frame.as_bytes());
    client.set_wrapped_rows(&snapshot.wrapped_rows());
    assert_eq!(client.screen().contents(), expected);
    assert_eq!(client.screen().wrapped_rows(), vec![0, 2, 4, 6, 8]);

    inner.process(b"\x1b[1;1Hshort\x1b[K").unwrap();
    let next_snapshot = inner.snapshot().unwrap();
    let diff = inner.render(Some(&snapshot), viewport, None).unwrap();
    client.process(diff.as_bytes());
    client.set_wrapped_rows(&next_snapshot.wrapped_rows());
    assert!(!client.screen().row_wrapped(0));
    assert_eq!(
        client.screen().contents(),
        "short\nghi\nhello world\nhello world\nabcde한f\nabcd 한f"
    );
}

#[test]
fn scroll_regions_and_erase_preserve_unaffected_rows() {
    let mut terminal = terminal(8, 4);
    terminal
        .process(b"top\r\nsecond\r\nthird\r\nbottom")
        .unwrap();
    terminal.process(b"\x1b[2;3r\x1b[3;1H\nnew").unwrap();
    assert_eq!(
        terminal.engine.screen().unwrap().contents(),
        "top\nthird\nnew\nbottom"
    );

    terminal.process(b"\x1b[2;1H\x1b[K").unwrap();
    assert_eq!(
        terminal.engine.screen().unwrap().contents(),
        "top\n\nnew\nbottom"
    );
}

#[test]
fn replies_to_child_queries_using_the_resized_inner_screen() {
    let mut terminal = terminal(80, 24);
    terminal.resize(Viewport::new(300, 120).unwrap()).unwrap();
    terminal.process(b"\x1b[120;300H\x1b[").unwrap();
    let replies = terminal.process(b"6n\x1b[5n\x1b[c\x1b[18t").unwrap();
    assert_eq!(replies, b"\x1b[120;300R\x1b[0n\x1b[?6c\x1b[8;120;300t");

    terminal.resize(Viewport::new(2, 2).unwrap()).unwrap();
    assert_eq!(terminal.process(b"\x1b[18t").unwrap(), b"\x1b[8;2;2t");
}

#[test]
fn bounds_scrollback_and_long_cell_text_without_replaying_osc() {
    let mut terminal = terminal(10, 2);
    for _ in 0..TERMINAL_HISTORY_MAX_ROWS * 2 {
        terminal.process(b"line\r\n").unwrap();
    }
    assert_eq!(
        terminal.history().unwrap().lines.len(),
        TERMINAL_HISTORY_MAX_ROWS
    );

    terminal.process(b"\x1b[HA").unwrap();
    for _ in 0..8 {
        terminal.process("\u{301}".repeat(4096).as_bytes()).unwrap();
    }
    let screen = terminal.engine.screen().unwrap();
    assert!(screen.cell(0, 0).unwrap().contents().len() <= 96);

    terminal.process(b"\x1b]52;c;").unwrap();
    for _ in 0..128 {
        assert!(terminal.process(&[b'x'; 8192]).unwrap().is_empty());
    }
    terminal.process(b"\x07\x1b[2;1Hvisible").unwrap();
    let redraw = terminal.redraw(Viewport::new(10, 2).unwrap()).unwrap();
    assert!(redraw.contains("visible"));
    assert!(!redraw.contains("\x1b]"));
}

#[test]
fn history_contains_scrolled_rows_in_order_and_preserves_live_screen() {
    let mut terminal = terminal(20, 3);
    for row in 0..10 {
        terminal
            .process(format!("line {row}\r\n").as_bytes())
            .unwrap();
    }
    let live = terminal.engine.screen().unwrap().contents();
    let history = terminal.history().unwrap();
    assert_eq!(
        history.lines,
        (0..10)
            .map(|row| format!("line {row}"))
            .chain(std::iter::once(String::new()))
            .collect::<Vec<_>>()
    );
    assert!(!history.truncated);
    assert_eq!(terminal.engine.screen().unwrap().contents(), live);
}

#[test]
fn live_history_keeps_older_rows_outside_the_render_snapshot() {
    let mut terminal = TerminalScreen::new(Viewport::new(20, 4).unwrap()).unwrap();
    let rows = (0..600)
        .map(|row| format!("turn {row} 한"))
        .collect::<Vec<_>>();
    terminal.process(rows.join("\r\n").as_bytes()).unwrap();
    let history = terminal.history().unwrap();
    assert_eq!(history.lines, rows);
    assert!(!history.truncated);

    terminal
        .process(b"\x1b[?1049h\x1b[3J\x1b[?1000h\x1b[?1006h")
        .unwrap();
    assert_eq!(terminal.wheel_encoding(), WheelEncoding::Sgr);
    assert!(!terminal.history().unwrap().lines.contains(&rows[0]));
    terminal.process(b"\x1b[?1000l\x1b[?1049l").unwrap();
    assert_eq!(terminal.wheel_encoding(), WheelEncoding::Disabled);
    assert_eq!(terminal.history().unwrap().lines, rows);

    terminal.process(b"\x1b[3").unwrap();
    terminal.process(b"Jafter").unwrap();
    assert_eq!(terminal.history().unwrap().lines.len(), 4);
}

#[test]
fn shell_history_observes_prompt_markers_and_terminal_modes() {
    let mut terminal = TerminalScreen::new(Viewport::new(80, 24).unwrap()).unwrap();
    assert!(terminal.allows_shell_history());
    terminal.process(b"\x1b]133;").unwrap();
    terminal.process(b"B\x07").unwrap();
    assert_eq!(terminal.shell_prompt(), Some(true));
    terminal.process(b"\x1b]633;C\x1b\\").unwrap();
    assert!(!terminal.allows_shell_history());
    terminal.process(b"\x1b]633;D;0\x07\x1b]633;A\x07").unwrap();
    assert!(terminal.allows_shell_history());
    terminal.process(b"\x1b[?1049h").unwrap();
    assert!(!terminal.allows_shell_history());
    terminal.process(b"\x1b[?1049l\x1b[?1000h").unwrap();
    assert!(!terminal.allows_shell_history());
    terminal.process(b"\x1b[?1000l").unwrap();
    assert!(terminal.allows_shell_history());
}

#[test]
fn history_preserves_rendition_changes_in_archived_and_recent_rows() {
    let mut terminal = TerminalScreen::new(Viewport::new(30, 4).unwrap()).unwrap();
    for i in 0..301 {
        terminal
            .process(
                format!("row{i:03} \x1b[1;3;4;7;38;2;10;20;30;48;5;12m한글\x1b[0m end\r\n")
                    .as_bytes(),
            )
            .unwrap();
    }
    let history = terminal.history().unwrap();
    for row in [0, 300] {
        let text = &history.lines[row];
        assert_eq!(text, &format!("row{row:03} 한글 end"));
        let mut parser = Parser::new(1.try_into().unwrap(), 30.try_into().unwrap(), 0);
        let mut from = 0;
        for change in history.styles.iter().filter(|s| s.row as usize == row) {
            let next = change.offset as usize;
            parser.process(&text.as_bytes()[from..next]);
            parser.process(format!("\x1b[{}m", change.sgr).as_bytes());
            from = next;
        }
        parser.process(&text.as_bytes()[from..]);
        let color = parser.screen().cell(0, 7).unwrap();
        assert_eq!(color.fgcolor(), vt100::Color::Rgb(10, 20, 30));
        assert_eq!(color.bgcolor(), vt100::Color::Idx(12));
        assert!(color.bold() && color.italic() && color.underline() && color.inverse());
        assert_eq!(
            parser.screen().cell(0, 12).unwrap().fgcolor(),
            vt100::Color::Default
        );
    }
}

#[test]
fn live_history_reports_eviction_and_reset_discards_archived_text() {
    let mut terminal = TerminalScreen::new(Viewport::new(24, 4).unwrap()).unwrap();
    for row in 0..3000 {
        terminal
            .process(format!("row {row}\r\n").as_bytes())
            .unwrap();
    }
    let history = terminal.history().unwrap();
    assert!(history.truncated);
    assert_eq!(history.lines.len(), TERMINAL_HISTORY_MAX_ROWS);
    assert_eq!(
        history.lines[0],
        format!("row {}", 3001 - TERMINAL_HISTORY_MAX_ROWS)
    );
    terminal.process(b"\x1bchello").unwrap();
    let history = terminal.history().unwrap();
    assert!(!history.truncated);
    assert_eq!(history.lines, ["hello", "", "", ""]);
}

#[test]
fn history_limits_large_scrollback_before_encoding() {
    use prost::Message;

    let mut terminal = terminal(400, 30);
    let line = format!("{}\r\n", "x".repeat(400));
    for _ in 0..700 {
        terminal.process(line.as_bytes()).unwrap();
    }
    terminal.process(b"newest").unwrap();
    let history = terminal.history().unwrap();
    assert!(history.truncated);
    assert_eq!(history.lines.last().map(String::as_str), Some("newest"));
    assert!(history.encoded_len() < TERMINAL_HISTORY_MAX_BYTES);
}

#[test]
fn large_colored_wrapped_history_round_trips_through_envelope_decode() {
    use corvid_protocol::decode_envelope;
    use corvid_protocol::history::validate_history;
    use corvid_protocol::wire::Envelope;
    use corvid_protocol::wire::envelope::Body;
    use prost::Message;

    let mut terminal = terminal(20, 24);
    for row in 0..2200 {
        let color = 31 + (row % 6);
        let text = format!("\x1b[{color}mrow {row:04} wrapped text content\x1b[0m\r\n");
        terminal.process(text.as_bytes()).unwrap();
    }
    let history = terminal.history().unwrap();
    assert!(history.lines.len() > 1024);
    assert!(
        history.lines.len() + history.wrapped_rows.len() + history.styles.len() > 1024,
        "expected combined repeated fields to exceed standard preflight limit"
    );
    assert!(validate_history(&history).is_ok());

    let encoded = Envelope {
        protocol_major: 1,
        body: Some(Body::TerminalHistory(history.clone())),
        ..Default::default()
    }
    .encode_to_vec();
    let Some(Body::TerminalHistory(decoded)) = decode_envelope(&encoded).unwrap().body else {
        panic!("expected TerminalHistory body");
    };
    assert!(validate_history(&decoded).is_ok());
    assert_eq!(decoded, history);
}

#[test]
fn full_and_incremental_frames_omit_direction_controls_and_keep_visible_unicode() {
    let mut inner = terminal(80, 24);
    let viewport = Viewport::new(80, 24).unwrap();
    let mut outer = Decoder::new(viewport.rows, viewport.cols);
    let controls = "\u{061c}\u{200e}\u{200f}\u{202a}\u{202b}\u{202c}\u{202d}\u{202e}\u{2066}\u{2067}\u{2068}\u{2069}";
    let marked: String = controls
        .chars()
        .flat_map(|control| ['X', control])
        .collect();
    let text = format!("{marked} 한글 e\u{301} שלום");
    for byte in text.as_bytes() {
        inner.process(&[*byte]).unwrap();
    }

    let full = inner.redraw(viewport).unwrap();
    assert!(!full.contains(|ch| controls.contains(ch)));
    outer.process(full.as_bytes());
    assert_eq!(outer.screen().contents(), "XXXXXXXXXXXX 한글 e\u{301} שלום");
    assert_eq!(
        outer.screen().cursor_position(),
        inner.engine.screen().unwrap().cursor_position()
    );

    let previous = inner.snapshot().unwrap();
    inner
        .process("\x1b[2;1Hvisible\u{202e} update".as_bytes())
        .unwrap();
    let diff = inner.render(Some(&previous), viewport, None).unwrap();
    assert!(!diff.contains('\u{202e}'));
    outer.process(diff.as_bytes());
    assert_eq!(
        outer.screen().contents(),
        "XXXXXXXXXXXX 한글 e\u{301} שלום\nvisible update"
    );
    assert_eq!(
        outer.screen().cursor_position(),
        inner.engine.screen().unwrap().cursor_position()
    );
}

#[test]
fn redraw_fits_the_limit_at_maximum_viewport_with_dense_attributes() {
    let mut terminal = terminal(300, 120);
    let mut row = String::new();
    for col in 0..300 {
        let (intensity, red, green, blue) = if col % 2 == 0 {
            ("1;3;4;7", 123, 234, 145)
        } else {
            ("22;23;24;27", 234, 145, 123)
        };
        write!(
            row,
            "\x1b[{intensity};38;2;{red};{green};{blue};48;2;{blue};{green};{red}mA"
        )
        .unwrap();
        row.push_str(&"\u{301}".repeat(10));
    }

    for line in 1..=120 {
        terminal
            .process(format!("\x1b[{line};1H").as_bytes())
            .unwrap();
        terminal.process(row.as_bytes()).unwrap();
    }

    let frame = terminal.redraw(Viewport::new(300, 120).unwrap()).unwrap();
    let mut outer = Decoder::new(NonZeroU16::new(120).unwrap(), NonZeroU16::new(300).unwrap());
    outer.process(frame.as_bytes());
    let inner = terminal.engine.screen().unwrap();
    for line in 0..120 {
        for col in 0..300 {
            assert_eq!(inner.cell(line, col), outer.screen().cell(line, col));
        }
    }
}

#[test]
fn preserves_osc8_hyperlinks_in_live_frames_and_scrollback_history() {
    let mut terminal = TerminalScreen::new(Viewport::new(24, 3).unwrap()).unwrap();
    terminal
        .process(
            b"\x1b]8;;https://example.test/doc\x1b\\open docs\x1b]8;;\x1b\\ plain\r\nsecond\r\nthird\r\nfourth",
        )
        .unwrap();

    let history = terminal.history().unwrap();
    assert_eq!(history.hyperlinks.len(), 1);
    assert_eq!(history.hyperlinks[0].row, 0);
    assert_eq!(history.hyperlinks[0].start_offset, 0);
    assert_eq!(history.hyperlinks[0].end_offset, 9);
    assert_eq!(history.hyperlinks[0].uri, "https://example.test/doc");

    let mut live = TerminalScreen::new(Viewport::new(24, 3).unwrap()).unwrap();
    live.process(b"\x1b]8;;https://example.test/live\x1b\\click\x1b]8;;\x1b\\")
        .unwrap();
    let frame = live.redraw(Viewport::new(24, 3).unwrap()).unwrap();
    assert!(frame.contains("\x1b]8;;https://example.test/live\x1b\\"));
    assert!(frame.contains("\x1b]8;;\x1b\\"));

    let decoded = ScreenSnapshot::from_ansi(Viewport::new(24, 3).unwrap(), frame.as_bytes(), None);
    assert_eq!(
        decoded
            .cell(0, 0)
            .unwrap()
            .hyperlink()
            .map(|l| l.uri.as_str()),
        Some("https://example.test/live")
    );
    assert_eq!(decoded.cell(0, 5).unwrap().hyperlink(), None);
}

#[test]
fn answers_osc_10_11_and_4_color_queries_and_updates_with_client_colors() {
    let mut terminal = terminal(80, 24);
    let reply = terminal
        .process(b"\x1b]10;?\x07\x1b]11;?\x1b\\\x1b]4;0;?\x07\x1b]4;196;?\x1b\\")
        .unwrap();
    let text = String::from_utf8(reply).unwrap();
    assert!(text.contains("\x1b]10;rgb:d4d4/d4d4/d8d8"), "{text:?}");
    assert!(text.contains("\x1b]11;rgb:1c1c/1c1c/2020"), "{text:?}");
    assert!(text.contains("\x1b]4;0;rgb:0000/0000/0000"), "{text:?}");
    assert!(text.contains("\x1b]4;196;rgb:ffff/0000/0000"), "{text:?}");

    let mut palette = corvid_protocol::DEFAULT_ANSI_PALETTE_16.to_vec();
    palette[0] = 0x11_22_33;
    terminal
        .set_colors(&corvid_protocol::wire::TerminalColors {
            foreground_rgb: Some(0x10_20_30),
            background_rgb: Some(0xf5_f6_f7),
            ansi_palette: palette,
            dark_mode: None,
            cursor_rgb: None,
            extended_palette: Vec::new(),
        })
        .unwrap();

    let updated = terminal
        .process(b"\x1b]10;?\x07\x1b]11;?\x07\x1b]4;0;?\x07")
        .unwrap();
    let updated_text = String::from_utf8(updated).unwrap();
    assert!(
        updated_text.contains("\x1b]10;rgb:1010/2020/3030"),
        "{updated_text:?}"
    );
    assert!(
        updated_text.contains("\x1b]11;rgb:f5f5/f6f6/f7f7"),
        "{updated_text:?}"
    );
    assert!(
        updated_text.contains("\x1b]4;0;rgb:1111/2222/3333"),
        "{updated_text:?}"
    );
}

#[test]
fn tracks_osc7_osc9_9_and_osc633_cwd_and_clears_on_reset() {
    let mut terminal = terminal(80, 24);
    assert_eq!(terminal.reported_directory(), None);

    terminal
        .process(b"\x1b]7;file://prod-box/srv/my%20app\x07")
        .unwrap();
    let reported = terminal.reported_directory().unwrap();
    assert_eq!(reported.host.as_deref(), Some("prod-box"));
    assert_eq!(reported.path, "/srv/my app");

    terminal.process(b"\x1b]9;9;/tmp/win-style\x1b\\").unwrap();
    let reported = terminal.reported_directory().unwrap();
    assert_eq!(reported.host, None);
    assert_eq!(reported.path, "/tmp/win-style");

    terminal
        .process(b"\x1b]633;P;Cwd=/Users/dev/corvid\x07")
        .unwrap();
    let reported = terminal.reported_directory().unwrap();
    assert_eq!(reported.host, None);
    assert_eq!(reported.path, "/Users/dev/corvid");

    terminal.process(b"\x1bc").unwrap();
    assert_eq!(terminal.reported_directory(), None);
}

#[test]
fn distinguishes_mouse_tracking_modes_and_resets_to_none() {
    use corvid_protocol::wire::MouseTrackingMode;

    let mut terminal = terminal(80, 24);
    assert_eq!(terminal.mouse_tracking(), MouseTrackingMode::None);

    terminal.process(b"\x1b[?9h").unwrap();
    assert_eq!(terminal.mouse_tracking(), MouseTrackingMode::X10);

    terminal.process(b"\x1b[?1000h").unwrap();
    assert_eq!(terminal.mouse_tracking(), MouseTrackingMode::Normal);

    terminal.process(b"\x1b[?1002h").unwrap();
    assert_eq!(terminal.mouse_tracking(), MouseTrackingMode::Button);

    terminal.process(b"\x1b[?1003h").unwrap();
    assert_eq!(terminal.mouse_tracking(), MouseTrackingMode::Any);

    terminal
        .process(b"\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?9l")
        .unwrap();
    assert_eq!(terminal.mouse_tracking(), MouseTrackingMode::None);
}

#[test]
fn parses_osc9_777_99_notifications_with_rate_limit_and_non_interference() {
    use corvid_protocol::wire::TerminalNotificationAction;

    let mut terminal = terminal(80, 24);
    // OSC 9;4 progress and OSC 9;9 CWD must not emit notifications.
    terminal
        .process(b"\x1b]9;4;1;45\x07\x1b]9;9;/tmp/work\x1b\\")
        .unwrap();
    assert!(terminal.take_notifications().is_empty());

    // OSC 9 notice + OSC 777 notice.
    terminal
        .process(b"\x1b]9;Build\x07\x07\x1b]777;notify;Tests;All passed\x1b\\")
        .unwrap();
    let notes = terminal.take_notifications();
    assert_eq!(notes.len(), 2);
    assert_eq!(notes[0].title, "Build");
    assert_eq!(notes[0].action(), TerminalNotificationAction::Show);
    assert_eq!(notes[1].title, "Tests");
    assert_eq!(notes[1].body, "All passed");

    // Kitty OSC 99 chunked title + base64 body, then close by id.
    terminal
        .process(b"\x1b]99;i=job1:d=0:p=title;Deploy \x1b\\")
        .unwrap();
    assert!(terminal.take_notifications().is_empty());
    terminal
        .process(b"\x1b]99;i=job1:d=1:p=body:e=1;b2s=\x1b\\")
        .unwrap();
    let notes = terminal.take_notifications();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].id, "job1");
    assert_eq!(notes[0].title, "Deploy");
    assert_eq!(notes[0].body, "ok");

    terminal.process(b"\x1b]99;i=job1:p=close;\x07").unwrap();
    let notes = terminal.take_notifications();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].id, "job1");
    assert_eq!(notes[0].action(), TerminalNotificationAction::Close);

    // Kitty OSC 99 capability query (p=?) replies without emitting a notification.
    assert_eq!(
        terminal.process(b"\x1b]99;i=q_1:p=?;\x1b\\").unwrap(),
        b"\x1b]99;i=q_1:p=?;p=title,body,close,?:e=0,1\x1b\\"
    );
    assert_eq!(
        terminal.process(b"\x1b]99;p=?;\x07").unwrap(),
        b"\x1b]99;p=?;p=title,body,close,?:e=0,1\x1b\\"
    );
    assert_eq!(
        terminal.process(b"\x1b]99;i=q$1:p=?;\x07").unwrap(),
        b"\x1b]99;i=q1:p=?;p=title,body,close,?:e=0,1\x1b\\"
    );
    assert!(terminal.take_notifications().is_empty());

    // Rate limit caps burst shows at 5 within 10s; ESC c clears pending state.
    for index in 0..8 {
        let seq = format!("\x1b]9;msg-{index}\x07");
        terminal.process(seq.as_bytes()).unwrap();
    }
    assert_eq!(terminal.take_notifications().len(), 2);
    terminal
        .process(b"\x1b]99;i=x:d=0:p=title;part\x1b\\")
        .unwrap();
    terminal.process(b"\x1bc").unwrap();
    assert!(terminal.take_notifications().is_empty());
}

#[test]
fn tracks_osc3008_execution_context_stack_and_resets_safely() {
    let mut terminal = terminal(80, 24);
    assert_eq!(terminal.execution_context(), None);

    terminal
        .process(b"\x1b]3008;start=ssh1;type=ssh;user=dev;hostname=prod-box\x07")
        .unwrap();
    terminal
        .process(b"\x1b]3008;start=ctr1;type=container;container=api\x1b\\")
        .unwrap();
    let ctx = terminal.execution_context().unwrap();
    assert_eq!(ctx.entries.len(), 2);
    assert_eq!(ctx.entries[0].host.as_deref(), Some("prod-box"));
    assert_eq!(ctx.entries[1].container.as_deref(), Some("api"));

    terminal.process(b"\x1b]3008;end=unknown\x07").unwrap();
    assert_eq!(terminal.execution_context().unwrap().entries.len(), 2);

    terminal.process(b"\x1b]3008;end=ssh1\x07").unwrap();
    assert_eq!(terminal.execution_context(), None);

    terminal
        .process(b"\x1b]3008;start=c1;type=container;container=db\x07\x1bc")
        .unwrap();
    assert_eq!(terminal.execution_context(), None);
}

#[test]
fn tracks_dynamic_osc_10_11_4_writes_and_resets() {
    let mut terminal = terminal(80, 24);
    assert_eq!(terminal.effective_colors(), None);

    terminal
        .set_colors(&corvid_protocol::wire::TerminalColors {
            foreground_rgb: Some(0x102030),
            background_rgb: Some(0x405060),
            ansi_palette: vec![0x010203; 16],
            dark_mode: None,
            cursor_rgb: None,
            extended_palette: Vec::new(),
        })
        .unwrap();
    assert_eq!(terminal.effective_colors(), None);

    terminal
        .process(b"\x1b]10;rgb:aa00/bb00/cc00\x07\x1b]11;#112233\x1b\\\x1b]4;1;#ff0000\x07\x1b]12;#ff8800\x07")
        .unwrap();
    let effective = terminal.effective_colors().unwrap();
    assert_eq!(effective.foreground_rgb, Some(0xa9bacb));
    assert_eq!(effective.background_rgb, Some(0x112233));
    assert_eq!(effective.cursor_rgb, Some(0xff8800));
    assert_eq!(effective.ansi_palette[1], 0xff0000);
    assert_eq!(effective.ansi_palette[0], 0x010203);
    assert_eq!(
        terminal.process(b"\x1b]10;?\x07").unwrap(),
        b"\x1b]10;rgb:a9a9/baba/cbcb\x07"
    );

    terminal.process(b"\x1b]10;rgb:aaaa/bbbb/cccc\x07").unwrap();
    assert_eq!(
        terminal.effective_colors().unwrap().foreground_rgb,
        Some(0xaabbcc)
    );

    let cursor_reply = String::from_utf8(terminal.process(b"\x1b]12;?\x07").unwrap()).unwrap();
    assert!(
        cursor_reply.contains("\x1b]12;rgb:ffff/8888/0000"),
        "{cursor_reply:?}"
    );

    terminal
        .process(b"\x1b]110\x07\x1b]111\x07\x1b]112\x07\x1b]104;1\x07")
        .unwrap();
    assert_eq!(terminal.effective_colors(), None);

    terminal.process(b"\x1b]10;#abcdef\x07\x1bc").unwrap();
    assert_eq!(terminal.effective_colors(), None);
}

#[test]
fn tracks_osc_22_pointer_shape_stack_and_resets() {
    use corvid_protocol::wire::PointerShape;

    let mut terminal = terminal(80, 24);
    assert_eq!(terminal.pointer_shape(), None);

    terminal.process(b"\x1b]22;pointer\x07").unwrap();
    assert_eq!(terminal.pointer_shape(), Some(PointerShape::Pointer));

    terminal.process(b"\x1b]22;>wait\x07").unwrap();
    assert_eq!(terminal.pointer_shape(), Some(PointerShape::Wait));

    terminal.process(b"\x1b]22;unknown-shape\x07").unwrap();
    assert_eq!(terminal.pointer_shape(), Some(PointerShape::Wait));

    terminal.process(b"\x1b]22;<\x07").unwrap();
    assert_eq!(terminal.pointer_shape(), Some(PointerShape::Pointer));

    terminal.process(b"\x1b]22;\x07").unwrap();
    assert_eq!(terminal.pointer_shape(), None);

    terminal.process(b"\x1b]22;crosshair\x07\x1bc").unwrap();
    assert_eq!(terminal.pointer_shape(), None);
}

#[test]
fn tracks_osc_1337_marks_annotations_and_user_vars() {
    let mut terminal = terminal(40, 6);
    terminal
        .process(b"line0\r\n\x1b]1337;SetMark\x07line1\r\n\x1b]1337;AddAnnotation=deploy step\x07line2\r\n")
        .unwrap();
    let history = terminal.history().unwrap();
    assert_eq!(history.marks.len(), 2);
    assert_eq!(history.marks[0].row, 1);
    assert_eq!(history.marks[0].label, None);
    assert_eq!(history.marks[1].row, 2);
    assert_eq!(history.marks[1].label.as_deref(), Some("deploy step"));

    terminal
        .process(
            b"\x1b]1337;SetUserVar=git_branch=bWFpbg==\x07\x1b]1337;SetUserVar=venv=LnZlbnY=\x07",
        )
        .unwrap();
    let vars = terminal.user_vars();
    assert_eq!(vars.len(), 2);
    assert_eq!(vars[0].key, "git_branch");
    assert_eq!(vars[0].value, "main");
    assert_eq!(vars[1].key, "venv");
    assert_eq!(vars[1].value, ".venv");

    // Invalid base64 or control chars are ignored; empty value deletes key.
    terminal
        .process(b"\x1b]1337;SetUserVar=git_branch=YQpi\x07\x1b]1337;SetUserVar=venv=\x07")
        .unwrap();
    let vars = terminal.user_vars();
    assert_eq!(vars.len(), 1);
    assert_eq!(vars[0].key, "git_branch");
    assert_eq!(vars[0].value, "main");

    // ESC c resets marks and user_vars.
    terminal.process(b"\x1bc").unwrap();
    assert!(terminal.history().unwrap().marks.is_empty());
    assert!(terminal.user_vars().is_empty());
}

#[test]
fn tracks_synchronized_output_render_hold_with_timeout_and_decrqm_replies() {
    let mut terminal = terminal(40, 10);
    let now = std::time::Instant::now();
    assert!(!terminal.is_render_held(now));

    // DECRQM query for Mode 2026 (initially reset -> status 2).
    let reply = terminal.process(b"\x1b[?2026$p").unwrap();
    assert_eq!(reply, b"\x1b[?2026;2$y");

    // Enable Mode 2026 -> render is held, and DECRQM reports set (status 1).
    terminal.process(b"\x1b[?2026hframe-1").unwrap();
    assert!(terminal.render_hold_deadline().is_some());
    assert!(terminal.is_render_held(std::time::Instant::now()));
    assert_eq!(
        terminal.process(b"\x1b[?2026$p").unwrap(),
        b"\x1b[?2026;1$y"
    );

    // Disable Mode 2026 -> render hold releases.
    terminal.process(b"\x1b[?2026l").unwrap();
    assert!(terminal.render_hold_deadline().is_none());
    assert!(!terminal.is_render_held(std::time::Instant::now()));

    // Safety timeout releases a stalled Mode 2026 hold after 1 second.
    terminal.process(b"\x1b[?2026h").unwrap();
    assert!(terminal.render_hold_deadline().is_some());
    let future = std::time::Instant::now() + std::time::Duration::from_secs(2);
    assert!(!terminal.is_render_held(future));
    assert!(terminal.render_hold_deadline().is_none());
    assert_eq!(
        terminal.process(b"\x1b[?2026$p").unwrap(),
        b"\x1b[?2026;2$y"
    );
}

#[test]
fn answers_xtgettcap_queries_for_terminfo_name_and_capabilities() {
    let mut terminal = terminal(40, 10);
    // Query TN ("544E") -> 787465726D2D323536636F6C6F72 ("xterm-256color")
    let tn = terminal.process(b"\x1bP+q544E\x1b\\").unwrap();
    assert_eq!(tn, b"\x1bP1+r544E=787465726D2D323536636F6C6F72\x1b\\");

    // Query RGB ("524742") -> supported
    let rgb = terminal.process(b"\x1bP+q524742\x1b\\").unwrap();
    assert!(rgb.starts_with(b"\x1bP1+r524742"));
    assert!(rgb.ends_with(b"\x1b\\"));

    // Unknown capability ("7a7a7a") produces no reply (or 0+r).
    let unknown = terminal.process(b"\x1bP+q7a7a7a\x1b\\").unwrap();
    assert!(unknown.is_empty() || unknown.starts_with(b"\x1bP0+r"));
}

#[test]
fn preserves_extended_sgr_styles_in_snapshots_and_redraws() {
    use corvid_protocol::ansi_screen::{Color as ScreenColor, UnderlineStyle};

    let viewport = Viewport::new(40, 5).unwrap();
    let mut terminal = TerminalScreen::new(viewport).unwrap();
    terminal
        .process(b"\x1b[4:3;58:2::255:100:50;9;53;5mA\x1b[0m\x1b[4:2mB\x1b[24;29;55;25mC")
        .unwrap();

    let snap = terminal.snapshot().unwrap();
    let a = snap.cell(0, 0).unwrap();
    assert_eq!(a.style.underline, UnderlineStyle::Curly);
    assert_eq!(a.style.underline_color, ScreenColor::Rgb(255, 100, 50));
    assert!(a.style.strikethrough);
    assert!(a.style.overline);
    assert!(a.style.blink);

    let b = snap.cell(0, 1).unwrap();
    assert_eq!(b.style.underline, UnderlineStyle::Double);
    assert!(!b.style.strikethrough);

    let c = snap.cell(0, 2).unwrap();
    assert_eq!(c.style.underline, UnderlineStyle::None);

    let frame = terminal.redraw(viewport).unwrap();
    let decoded = ScreenSnapshot::from_ansi(viewport, frame.as_bytes(), None);
    assert_eq!(decoded.cell(0, 0).unwrap().style, a.style);
    assert_eq!(decoded.cell(0, 1).unwrap().style, b.style);
    assert_eq!(decoded.cell(0, 2).unwrap().style, c.style);
}

#[test]
fn preserves_cursor_visual_style_blink_and_osc12_color() {
    use corvid_protocol::ansi_screen::CursorShape;

    let viewport = Viewport::new(20, 5).unwrap();
    let mut terminal = TerminalScreen::new(viewport).unwrap();
    assert_eq!(
        terminal.snapshot().unwrap().screen().cursor.shape,
        CursorShape::Bar
    );
    terminal
        .process(b"\x1b[5 q\x1b]12;#112233\x07hello")
        .unwrap();

    let snap = terminal.snapshot().unwrap();
    assert_eq!(snap.screen().cursor.shape, CursorShape::Bar);
    assert!(snap.screen().cursor.blinking);
    assert_eq!(snap.screen().cursor.color, Some((0x11, 0x22, 0x33)));

    let frame = terminal.redraw(viewport).unwrap();
    let decoded = ScreenSnapshot::from_ansi(viewport, frame.as_bytes(), None);
    assert_eq!(decoded.screen().cursor.shape, CursorShape::Bar);
    assert!(decoded.screen().cursor.blinking);
    assert_eq!(decoded.screen().cursor.color, Some((0x11, 0x22, 0x33)));

    terminal.process(b"\x1b[4 q\x1b]112\x07").unwrap();
    let snap2 = terminal.snapshot().unwrap();
    assert_eq!(snap2.screen().cursor.shape, CursorShape::Underline);
    assert!(!snap2.screen().cursor.blinking);
    assert_eq!(snap2.screen().cursor.color, None);

    terminal.process(b"\x1b[2 q").unwrap();
    assert_eq!(
        terminal.snapshot().unwrap().screen().cursor.shape,
        CursorShape::Block
    );

    terminal.process(b"\x1b[0 q").unwrap();
    assert_eq!(
        terminal.snapshot().unwrap().screen().cursor.shape,
        CursorShape::Bar
    );
}

#[test]
fn supports_grapheme_cluster_mode_2027_and_reverse_video_mode_5() {
    let viewport = Viewport::new(20, 4).unwrap();
    let mut terminal = TerminalScreen::new(viewport).unwrap();

    // Mode 2027 (grapheme cluster) DECRQM query & toggle.
    terminal.process(b"\x1b[?2027h").unwrap();
    assert_eq!(
        terminal.process(b"\x1b[?2027$p").unwrap(),
        b"\x1b[?2027;1$y"
    );
    terminal.process("👩\u{200d}💻X".as_bytes()).unwrap();
    let snap = terminal.snapshot().unwrap();
    assert_eq!(snap.cell(0, 0).unwrap().contents(), "👩\u{200d}💻");
    assert!(snap.cell(0, 1).unwrap().is_wide_continuation());
    assert_eq!(snap.cell(0, 2).unwrap().contents(), "X");

    // Mode 5 (reverse video) propagates across snapshots and ANSI redraws.
    terminal.process(b"\x1b[?5h").unwrap();
    let rev_snap = terminal.snapshot().unwrap();
    assert!(rev_snap.screen().reverse_video);
    let frame = terminal.redraw(viewport).unwrap();
    let decoded = ScreenSnapshot::from_ansi(viewport, frame.as_bytes(), None);
    assert!(decoded.screen().reverse_video);

    terminal.process(b"\x1b[?5l").unwrap();
    let normal_snap = terminal.snapshot().unwrap();
    assert!(!normal_snap.screen().reverse_video);
    let diff = terminal.render(Some(&rev_snap), viewport, None).unwrap();
    let mut outer = corvid_protocol::ansi_screen::Decoder::new(viewport.rows, viewport.cols);
    outer.process(frame.as_bytes());
    outer.process(diff.as_bytes());
    assert!(!outer.screen().reverse_video);
}

#[test]
fn tracks_kitty_keyboard_flags_queries_and_paste_safety() {
    let mut terminal = terminal(20, 4);
    assert_eq!(terminal.kitty_keyboard_flags(), 0);
    assert_eq!(terminal.process(b"\x1b[?u").unwrap(), b"\x1b[?0u");

    terminal.process(b"\x1b[>5u").unwrap();
    assert_eq!(terminal.kitty_keyboard_flags(), 5);
    assert_eq!(terminal.process(b"\x1b[?u").unwrap(), b"\x1b[?5u");

    terminal.process(b"\x1b[<u").unwrap();
    assert_eq!(terminal.kitty_keyboard_flags(), 0);

    assert!(is_safe_paste("hello world"));
    assert!(!is_safe_paste("rm -rf /\n"));
    assert!(!is_safe_paste("abc\x1b[201~def"));
}

#[test]
fn tracks_focus_event_mode_1004() {
    let mut terminal = terminal(20, 4);
    assert!(!terminal.focus_events());
    terminal.process(b"\x1b[?1004h").unwrap();
    assert!(terminal.focus_events());
    assert_eq!(
        terminal.process(b"\x1b[?1004$p").unwrap(),
        b"\x1b[?1004;1$y"
    );
    terminal.process(b"\x1b[?1004l").unwrap();
    assert!(!terminal.focus_events());
}

#[test]
fn tracks_color_scheme_2031_in_band_resize_2048_and_mouse_modes() {
    let mut terminal = terminal(20, 4);
    assert!(!terminal.color_scheme_report());
    terminal.process(b"\x1b[?2031h").unwrap();
    assert!(terminal.color_scheme_report());
    assert_eq!(terminal.process(b"\x1b[?996n").unwrap(), b"\x1b[?997;1n");
    assert_eq!(
        terminal.set_color_scheme(false),
        Some(b"\x1b[?997;2n".as_slice())
    );
    assert_eq!(terminal.set_color_scheme(false), None);
    assert_eq!(terminal.process(b"\x1b[?996n").unwrap(), b"\x1b[?997;2n");
    assert_eq!(
        terminal
            .set_colors(&corvid_protocol::wire::TerminalColors {
                background_rgb: Some(0x111111),
                ..Default::default()
            })
            .unwrap(),
        b"\x1b[?997;1n"
    );

    terminal.process(b"\x1b[?2048h").unwrap();
    let resize_reply = terminal.resize(Viewport::new(40, 12).unwrap()).unwrap();
    assert_eq!(resize_reply, b"\x1b[48;12;40;0;0t");

    assert!(terminal.alt_scroll());
    assert!(!terminal.urxvt_mouse());
    assert!(!terminal.sgr_pixels_mouse());
    terminal
        .process(b"\x1b[?1007l\x1b[?1015h\x1b[?1016h")
        .unwrap();
    assert!(!terminal.alt_scroll());
    assert!(terminal.urxvt_mouse());
    assert!(terminal.sgr_pixels_mouse());
    terminal
        .process(b"\x1b[?1007h\x1b[?1015l\x1b[?1016l")
        .unwrap();
    assert!(terminal.alt_scroll());
    assert!(!terminal.urxvt_mouse());
    assert!(!terminal.sgr_pixels_mouse());
}

#[test]
fn handles_rate_limited_bell_da2_and_xtversion_queries() {
    let mut terminal = terminal(20, 4);
    assert!(!terminal.take_bell());

    terminal.process(b"\x07").unwrap();
    assert!(terminal.take_bell());
    assert!(!terminal.take_bell());

    // Rapid consecutive BEL within cooldown is rate-limited.
    terminal.process(b"\x07").unwrap();
    assert!(!terminal.take_bell());

    assert_eq!(terminal.process(b"\x1b[c").unwrap(), b"\x1b[?6c");
    assert_eq!(terminal.process(b"\x1b[>c").unwrap(), b"\x1b[>1;10;0c");
    let expected_xtversion = format!(
        "\x1bP>|ghostty {} (corvid {})\x1b\\",
        crate::GHOSTTY_COMPAT_VERSION,
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(
        terminal.process(b"\x1b[>0q").unwrap(),
        expected_xtversion.as_bytes()
    );
}

#[test]
fn suppresses_kitty_unicode_placeholder_glyphs() {
    let mut terminal = terminal(20, 4);
    terminal
        .set_kitty_graphics_policy(KittyGraphicsPolicy::remote())
        .unwrap();
    terminal
        .resize_with_cell_size(Viewport::new(20, 4).unwrap(), 8, 16)
        .unwrap();
    terminal
        .process(b"\x1b_Gi=3,a=T,f=32,s=1,v=1,c=2,r=1,U=1;/wAA/w==\x1b\\")
        .unwrap();
    terminal
        .process("\x1b[38;5;3m\u{10EEEE}\u{0305}\u{0305}\u{10EEEE}\x1b[0m".as_bytes())
        .unwrap();

    let placements = terminal.image_placements().unwrap();
    assert_eq!(placements.len(), 1);
    assert_eq!(placements[0].image_id, 3);

    let snapshot = terminal.snapshot().unwrap();
    let contents = snapshot.contents();
    assert!(
        !contents.contains('\u{10EEEE}'),
        "placeholder glyph leaked into screen text: {contents:?}"
    );
}

#[test]
fn supports_kitty_graphics_queries_placements_png_encoding_and_cell_size() {
    let mut terminal = terminal(20, 6);
    terminal
        .set_kitty_graphics_policy(KittyGraphicsPolicy::remote())
        .unwrap();
    let replies = terminal
        .resize_with_cell_size(Viewport::new(20, 6).unwrap(), 8, 16)
        .unwrap();
    assert!(replies.is_empty());
    assert_eq!(terminal.process(b"\x1b[16t").unwrap(), b"\x1b[6;16;8t");
    assert_eq!(terminal.process(b"\x1b[14t").unwrap(), b"\x1b[4;96;160t");

    // Query a=q with 1x1 RGBA pixel (base64 of [255, 0, 0, 255] = "/wAA/w==").
    let query_reply = terminal
        .process(b"\x1b_Gi=1,a=q,f=32,s=1,v=1;/wAA/w==\x1b\\")
        .unwrap();
    assert_eq!(query_reply, b"\x1b_Gi=1;OK\x1b\\");

    // Transmit and display 1x1 RGBA image at cursor.
    terminal
        .process(b"\x1b_Gi=2,a=T,f=32,s=1,v=1,c=2,r=1;/wAA/w==\x1b\\")
        .unwrap();
    let placements = terminal.image_placements().unwrap();
    assert_eq!(placements.len(), 1);
    assert_eq!(placements[0].image_id, 2);
    assert_eq!(placements[0].grid_cols, 2);
    assert_eq!(placements[0].grid_rows, 1);

    let image = terminal.encode_image_png(2).unwrap().unwrap();
    assert!(image.generation > 0);
    assert_eq!((image.width, image.height), (1, 1));
    assert!(image.png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

    // Relative placement anchored to parent placement p=1 on image 2.
    terminal
        .process(b"\x1b_Ga=p,i=2,p=1,c=1,r=1\x1b\\")
        .unwrap();
    terminal
        .process(b"\x1b_Ga=p,i=2,p=2,P=2,Q=1,H=1,V=1,c=1,r=1\x1b\\")
        .unwrap();
    let relative_placements = terminal.image_placements().unwrap();
    assert!(relative_placements.iter().any(|p| p.placement_id == 2));

    // Calling tick_kitty_animations on non-animated image returns None cleanly.
    assert_eq!(terminal.tick_kitty_animations(0).unwrap(), None);
}

#[test]
fn enforces_kitty_graphics_file_transfer_policy() {
    use base64::Engine as _;

    let pid = std::process::id();
    let temp_dir = std::env::temp_dir();
    let allowed_path = temp_dir.join(format!("tty-graphics-protocol-corvid-{pid}-ok.rgba"));
    let denied_path = temp_dir.join(format!("tty-graphics-protocol-corvid-{pid}-deny.rgba"));
    std::fs::write(&allowed_path, [255, 0, 0, 255]).unwrap();
    std::fs::write(&denied_path, [0, 255, 0, 255]).unwrap();

    let denied_b64 =
        base64::engine::general_purpose::STANDARD.encode(denied_path.to_string_lossy().as_bytes());
    let mut remote = terminal(20, 6);
    remote
        .set_kitty_graphics_policy(crate::KittyGraphicsPolicy::remote())
        .unwrap();
    let _ = remote
        .resize_with_cell_size(Viewport::new(20, 6).unwrap(), 8, 16)
        .unwrap();
    let deny_seq = format!("\x1b_Gi=10,a=T,t=t,f=32,s=1,v=1,c=1,r=1;{denied_b64}\x1b\\");
    let _ = remote.process(deny_seq.as_bytes()).unwrap();
    assert!(remote.image_placements().unwrap().is_empty());
    let _ = std::fs::remove_file(&denied_path);

    let allowed_b64 =
        base64::engine::general_purpose::STANDARD.encode(allowed_path.to_string_lossy().as_bytes());
    let mut local = terminal(20, 6);
    local
        .set_kitty_graphics_policy(crate::KittyGraphicsPolicy::local())
        .unwrap();
    let _ = local
        .resize_with_cell_size(Viewport::new(20, 6).unwrap(), 8, 16)
        .unwrap();
    let allow_seq = format!("\x1b_Gi=11,a=T,t=t,f=32,s=1,v=1,c=1,r=1;{allowed_b64}\x1b\\");
    let reply = local.process(allow_seq.as_bytes()).unwrap();
    assert_eq!(
        reply,
        b"\x1b_Gi=11;OK\x1b\\",
        "reply={}",
        String::from_utf8_lossy(&reply)
    );
    let placements = local.image_placements().unwrap();
    assert_eq!(placements.len(), 1);
    assert_eq!(placements[0].image_id, 11);
    assert!(local.encode_image_png(11).unwrap().is_some());
    let _ = std::fs::remove_file(&allowed_path);
}

#[test]
fn tracks_osc72_dnd_registration_requests_and_resets() {
    let mut terminal = terminal(20, 4);
    assert!(terminal.dnd_accept_mimes().is_empty());

    terminal
        .process(b"\x1b]72;t=a;text/uri-list image/png\x1b\\")
        .unwrap();
    assert_eq!(
        terminal.dnd_accept_mimes(),
        vec!["text/uri-list".to_owned(), "image/png".to_owned()]
    );

    terminal.process(b"\x1b]72;t=r:x=2:y=1;\x07").unwrap();
    terminal.process(b"\x1b]72;t=r:o=1;\x1b\\").unwrap();
    let reqs = terminal.take_dnd_requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].mime_index, 2);
    assert_eq!(reqs[0].uri_index, 1);
    assert_eq!(reqs[0].finish_op, None);
    assert_eq!(reqs[1].finish_op, Some(1));
    assert!(terminal.take_dnd_requests().is_empty());

    terminal.process(b"\x1b]72;t=a:o=0;\x1b\\").unwrap();
    assert!(terminal.dnd_accept_mimes().is_empty());

    // Empty t=a registers standard wildcard drops, t=a:x=1 sets remote machine ID without
    // clobbering accept_mimes, and t=A explicitly unregisters.
    terminal.process(b"\x1b]72;t=a;\x1b\\").unwrap();
    assert_eq!(terminal.dnd_accept_mimes(), vec!["*/*".to_owned()]);
    terminal
        .process(b"\x1b]72;t=a:x=1;remote-machine-id\x1b\\")
        .unwrap();
    assert_eq!(terminal.dnd_accept_mimes(), vec!["*/*".to_owned()]);
    terminal.process(b"\x1b]72;t=A;\x1b\\").unwrap();
    assert!(terminal.dnd_accept_mimes().is_empty());

    // Chunked OSC 72 (m=1 / m=0) reassembles MIME lists and parses directory handle Y=.
    terminal
        .process(b"\x1b]72;t=a:m=1;text/uri-list \x1b\\\x1b]72;t=a:m=0;image/png\x1b\\")
        .unwrap();
    assert_eq!(
        terminal.dnd_accept_mimes(),
        vec!["text/uri-list".to_owned(), "image/png".to_owned()]
    );
    terminal.process(b"\x1b]72;t=r:Y=7:x=2;\x1b\\").unwrap();
    let dir_reqs = terminal.take_dnd_requests();
    assert_eq!(dir_reqs.len(), 1);
    assert_eq!(dir_reqs[0].dir_handle, Some(7));
    assert_eq!(dir_reqs[0].mime_index, 2);

    terminal
        .process(b"\x1b]72;t=a;text/plain\x07\x1bc")
        .unwrap();
    assert!(terminal.dnd_accept_mimes().is_empty());
}

#[test]
fn single_pass_parser_preserves_split_st_markers_and_osc633_cwd() {
    let mut screen = terminal(80, 24);
    assert_eq!(screen.shell_prompt(), None);

    // Split OSC 133;A mid-sequence and split ESC \ on OSC 133;C, 1337;SetMark, 133;D.
    screen.process(b"\x1b]133;").unwrap();
    assert_eq!(screen.shell_prompt(), None);
    screen.process(b"A\x1b\\$ ls\x1b]133;").unwrap();
    assert_eq!(screen.shell_prompt(), Some(true));
    screen.process(b"C\x1b").unwrap();
    assert_eq!(screen.shell_prompt(), Some(false));
    screen.process(b"\\\r\nout\r\n").unwrap();
    assert_eq!(screen.shell_prompt(), Some(false));

    screen.process(b"\x1b]1337;SetMark\x1b").unwrap();
    screen.process(b"\\\x1b]133;D;0\x1b").unwrap();
    screen.process(b"\\").unwrap();
    assert_eq!(screen.shell_prompt(), None);

    let history = screen.history().unwrap();
    assert_eq!(history.commands.len(), 1);
    assert!(history.commands[0].finished);
    assert_eq!(history.marks.len(), 1);
    assert_eq!(history.marks[0].row, 2);

    // Combined OSC 633;P;Cwd=... + OSC 7501;? + DA1 in one chunk preserves both directory and FIFO reply order.
    let mut combined = terminal(80, 24);
    let reply = combined
        .process(b"\x1b]633;P;Cwd=/tmp/corvid-work\x07\x1b]7501;?\x1b\\\x1b[c")
        .unwrap();
    assert_eq!(
        combined.reported_directory().map(|dir| dir.path),
        Some("/tmp/corvid-work".to_owned())
    );
    assert_eq!(
        reply,
        b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\\x1b[?6c"
    );
}

#[test]
fn vt_events_preserve_fast_program_status_transitions_and_coalesce_bursts() {
    use corvid_protocol::wire::{ProgramPhase, ProgramWaitKind};

    let mut screen = terminal(80, 24);
    screen
        .process(
            b"\x1b]7501;state=idle:app=claude\x07\
              \x1b]7501;state=working:app=claude\x07\
              \x1b]7501;state=done:app=claude\x07",
        )
        .unwrap();
    let phases: Vec<_> = screen
        .take_vt_events()
        .into_iter()
        .filter_map(|event| match event {
            crate::VtEvent::ProgramStatusChanged(status) => {
                Some(status.map(|item| (item.phase, item.wait_kind)))
            }
            crate::VtEvent::Notification(_) | crate::VtEvent::ProgramResume(_) => None,
        })
        .collect();
    assert_eq!(
        phases,
        vec![
            Some((
                ProgramPhase::Idle as i32,
                ProgramWaitKind::Unspecified as i32
            )),
            Some((
                ProgramPhase::Working as i32,
                ProgramWaitKind::Unspecified as i32
            )),
            Some((
                ProgramPhase::Done as i32,
                ProgramWaitKind::Unspecified as i32
            )),
        ]
    );
    assert!(screen.take_vt_events().is_empty());

    // Blocked -> Working -> Blocked -> clear within a single process() call.
    screen
        .process(
            b"\x1b]7501;state=blocked:kind=permission:app=claude\x07\
              \x1b]7501;state=working:app=claude\x07\
              \x1b]7501;state=blocked:kind=question:app=claude\x07\
              \x1b]7501;state=clear\x07",
        )
        .unwrap();
    let phases: Vec<_> = screen
        .take_vt_events()
        .into_iter()
        .filter_map(|event| match event {
            crate::VtEvent::ProgramStatusChanged(status) => {
                Some(status.map(|item| (item.phase, item.wait_kind)))
            }
            crate::VtEvent::Notification(_) | crate::VtEvent::ProgramResume(_) => None,
        })
        .collect();
    assert_eq!(
        phases,
        vec![
            Some((
                ProgramPhase::Blocked as i32,
                ProgramWaitKind::Permission as i32
            )),
            Some((
                ProgramPhase::Working as i32,
                ProgramWaitKind::Unspecified as i32
            )),
            Some((
                ProgramPhase::Blocked as i32,
                ProgramWaitKind::Question as i32
            )),
            None,
        ]
    );

    // Burst >64 transitions preserves critical Blocked/Done transitions by evicting intermediate Working progress.
    let mut burst = b"\x1b]7501;state=blocked:kind=permission:app=claude\x07".to_vec();
    for pct in 1..=80 {
        burst.extend_from_slice(
            format!("\x1b]7501;state=working:progress={pct}:app=claude\x07").as_bytes(),
        );
    }
    burst.extend_from_slice(b"\x1b]7501;state=done:app=claude\x07");
    screen.process(&burst).unwrap();
    let events: Vec<_> = screen
        .take_vt_events()
        .into_iter()
        .filter_map(|event| match event {
            crate::VtEvent::ProgramStatusChanged(status) => status.map(|item| item.phase),
            crate::VtEvent::Notification(_) | crate::VtEvent::ProgramResume(_) => None,
        })
        .collect();
    assert!(events.len() <= 64);
    assert_eq!(events.first().copied(), Some(ProgramPhase::Blocked as i32));
    assert_eq!(events.last().copied(), Some(ProgramPhase::Done as i32));
}

#[test]
fn osc7501_session_hints_work_across_terminators_and_do_not_leak_from_invalid_reports() {
    use base64::Engine as _;

    let mut screen = terminal(80, 24);
    screen
        .process(b"\x1b]7501;state=working:app=claude:session=ses_bel\x07")
        .unwrap();
    assert_eq!(
        screen.program_status().and_then(|s| s.session_id),
        Some("ses_bel".to_owned())
    );

    let b64 = base64::engine::general_purpose::STANDARD_NO_PAD.encode("ses_split_st");
    let seq = format!("\x1b]7501;state=working:app=codex:session_b64={b64}\x1b\\");
    let (head, tail) = seq.as_bytes().split_at(seq.len() - 1);
    screen.process(head).unwrap();
    screen.process(tail).unwrap();
    assert_eq!(
        screen.program_status().and_then(|s| s.session_id),
        Some("ses_split_st".to_owned())
    );

    // Invalid report carrying session= must not leak onto the next valid report.
    screen
        .process(b"\x1b]7501;id=/bad:state=blocked:session=ses_leak\x07\x1b]7501;state=idle:app=codex\x07")
        .unwrap();
    assert_eq!(screen.program_status().and_then(|s| s.session_id), None);

    // Split-ST invalid report must also clear its hint without leaking.
    screen
        .process(b"\x1b]7501;id=/bad:state=blocked:session=ses_leak2\x1b")
        .unwrap();
    screen
        .process(b"\\\x1b]7501;state=idle:app=codex\x07")
        .unwrap();
    assert_eq!(screen.program_status().and_then(|s| s.session_id), None);

    // Invalid session IDs are dropped while the native OSC 7501 status still applies.
    screen
        .process(b"\x1b]7501;state=done:app=codex:session=bad/id\x07")
        .unwrap();
    let status = screen.program_status().unwrap();
    assert_eq!(status.app, "codex");
    assert_eq!(status.session_id, None);
}

#[test]
fn coalesces_yazi_kgp_old_tiled_placements() {
    use base64::Engine as _;

    let mut terminal = terminal(60, 30);
    terminal
        .set_kitty_graphics_policy(KittyGraphicsPolicy::remote())
        .unwrap();
    terminal
        .resize_with_cell_size(Viewport::new(60, 30).unwrap(), 8, 16)
        .unwrap();

    // Transmit 256x256 RGBA image using Yazi KgpOld chunked a=t,t=d.
    let raw = vec![0x80u8; 256 * 256 * 4];
    let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
    let chunks: Vec<&[u8]> = b64.as_bytes().chunks(4096).collect();
    let last = chunks.len() - 1;
    let mut seq = Vec::new();
    for (idx, chunk) in chunks.iter().enumerate() {
        let m = u8::from(idx < last);
        if idx == 0 {
            seq.extend_from_slice(
                format!("\x1b_Gq=2,a=t,i=1545937,f=32,s=256,v=256,m={m};").as_bytes(),
            );
        } else {
            seq.extend_from_slice(format!("\x1b_Gm={m};").as_bytes());
        }
        seq.extend_from_slice(chunk);
        seq.extend_from_slice(b"\x1b\\");
    }
    terminal.process(&seq).unwrap();

    // Emit 512 1x1-cell placements covering 32x16 cells.
    let mut place_seq = Vec::new();
    for row in 0..16u32 {
        for col in 0..32u32 {
            let p = row * 32 + col + 1;
            let sx = col * 8;
            let sy = row * 16;
            place_seq.extend_from_slice(
                format!(
                    "\x1b[{};{}H\x1b_Gq=2,a=p,i=1545937,p={p},x={sx},y={sy},w=8,h=16,c=1,r=1,z=-1,C=1\x1b\\",
                    row + 1,
                    col + 1
                )
                .as_bytes(),
            );
        }
    }
    terminal.process(&place_seq).unwrap();

    let placements = terminal.image_placements().unwrap();
    assert_eq!(placements.len(), 1);
    assert_eq!(placements[0].image_id, 1545937);
    assert_eq!(placements[0].viewport_col, 0);
    assert_eq!(placements[0].viewport_row, 0);
    assert_eq!(placements[0].grid_cols, 32);
    assert_eq!(placements[0].grid_rows, 16);
    assert_eq!(placements[0].pixel_width, 256);
    assert_eq!(placements[0].pixel_height, 256);
    assert_eq!(placements[0].source_x, 0);
    assert_eq!(placements[0].source_y, 0);
    assert_eq!(placements[0].source_width, 256);
    assert_eq!(placements[0].source_height, 256);
}

#[test]
fn coalesces_partial_edge_tiles_and_preserves_gaps() {
    use base64::Engine as _;

    let mut terminal = terminal(20, 10);
    terminal
        .set_kitty_graphics_policy(KittyGraphicsPolicy::remote())
        .unwrap();
    terminal
        .resize_with_cell_size(Viewport::new(20, 10).unwrap(), 8, 16)
        .unwrap();

    let raw = vec![0xffu8; 20 * 24 * 4];
    let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
    terminal
        .process(format!("\x1b_Gq=2,a=t,i=9,f=32,s=20,v=24;{b64}\x1b\\").as_bytes())
        .unwrap();

    // 20x24 image across 3x2 cells (8x16 cells) with partial right (4px) and bottom (8px) tiles,
    // plus a gapped tile at col 5.
    let seq = concat!(
        "\x1b[1;1H\x1b_Gq=2,a=p,i=9,p=1,x=0,y=0,w=8,h=16,C=1\x1b\\",
        "\x1b[1;2H\x1b_Gq=2,a=p,i=9,p=2,x=8,y=0,w=8,h=16,C=1\x1b\\",
        "\x1b[1;3H\x1b_Gq=2,a=p,i=9,p=3,x=16,y=0,w=4,h=16,C=1\x1b\\",
        "\x1b[2;1H\x1b_Gq=2,a=p,i=9,p=4,x=0,y=16,w=8,h=8,C=1\x1b\\",
        "\x1b[2;2H\x1b_Gq=2,a=p,i=9,p=5,x=8,y=16,w=8,h=8,C=1\x1b\\",
        "\x1b[2;3H\x1b_Gq=2,a=p,i=9,p=6,x=16,y=16,w=4,h=8,C=1\x1b\\",
        "\x1b[1;6H\x1b_Gq=2,a=p,i=9,p=7,x=0,y=0,w=8,h=16,C=1\x1b\\"
    );
    terminal.process(seq.as_bytes()).unwrap();

    let placements = terminal.image_placements().unwrap();
    assert_eq!(placements.len(), 2);
    assert_eq!(
        (
            placements[0].viewport_col,
            placements[0].viewport_row,
            placements[0].grid_cols,
            placements[0].grid_rows,
            placements[0].pixel_width,
            placements[0].pixel_height,
            placements[0].source_width,
            placements[0].source_height
        ),
        (0, 0, 3, 2, 20, 24, 20, 24)
    );
    assert_eq!(
        (placements[1].viewport_col, placements[1].viewport_row),
        (5, 0)
    );
}

#[test]
fn coalesces_occluded_tiled_image_into_minimal_rects() {
    use base64::Engine as _;

    let mut terminal = terminal(20, 10);
    terminal
        .set_kitty_graphics_policy(KittyGraphicsPolicy::remote())
        .unwrap();
    terminal
        .resize_with_cell_size(Viewport::new(20, 10).unwrap(), 8, 16)
        .unwrap();

    let raw = vec![0x40u8; 24 * 48 * 4];
    let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
    terminal
        .process(format!("\x1b_Gq=2,a=t,i=10,f=32,s=24,v=48;{b64}\x1b\\").as_bytes())
        .unwrap();

    // 3x3 grid omitting the center cell (col=1, row=1) -> 4 non-overlapping rectangles:
    // top row (0,0 3x1), middle left (0,1 1x1), middle right (2,1 1x1), bottom row (0,2 3x1).
    let mut seq = String::new();
    let mut p = 1;
    for row in 0..3u32 {
        for col in 0..3u32 {
            if row == 1 && col == 1 {
                continue;
            }
            let sx = col * 8;
            let sy = row * 16;
            seq.push_str(&format!(
                "\x1b[{};{}H\x1b_Gq=2,a=p,i=10,p={p},x={sx},y={sy},w=8,h=16,c=1,r=1,C=1\x1b\\",
                row + 1,
                col + 1
            ));
            p += 1;
        }
    }
    terminal.process(seq.as_bytes()).unwrap();

    let placements = terminal.image_placements().unwrap();
    let rects: Vec<_> = placements
        .iter()
        .map(|pl| {
            (
                pl.viewport_col,
                pl.viewport_row,
                pl.grid_cols,
                pl.grid_rows,
                pl.source_x,
                pl.source_y,
                pl.source_width,
                pl.source_height,
            )
        })
        .collect();
    assert_eq!(
        rects,
        vec![
            (0, 0, 3, 1, 0, 0, 24, 16),
            (0, 1, 1, 1, 0, 16, 8, 16),
            (2, 1, 1, 1, 16, 16, 8, 16),
            (0, 2, 3, 1, 0, 32, 24, 16),
        ]
    );
}

#[test]
fn coalesces_virtual_unicode_placeholder_strips_for_non_divisible_and_centered_images() {
    use base64::Engine as _;

    const DIACRITICS: [char; 10] = [
        '\u{0305}', '\u{030D}', '\u{030E}', '\u{0310}', '\u{0312}', '\u{033D}', '\u{033E}',
        '\u{033F}', '\u{0346}', '\u{034A}',
    ];

    fn run_virtual_case(
        id: u32,
        img_w: u32,
        img_h: u32,
        cols: usize,
        rows: usize,
    ) -> Vec<corvid_protocol::wire::TerminalImagePlacement> {
        let mut terminal = terminal(cols as u16 + 4, rows as u16 + 2);
        terminal
            .set_kitty_graphics_policy(KittyGraphicsPolicy::remote())
            .unwrap();
        terminal
            .resize_with_cell_size(
                Viewport::new(cols as u16 + 4, rows as u16 + 2).unwrap(),
                8,
                17,
            )
            .unwrap();

        let raw = vec![0x80u8; (img_w * img_h * 4) as usize];
        let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
        let header =
            format!("\x1b_Gq=2,a=T,U=1,i={id},p=1,f=32,s={img_w},v={img_h},c={cols},r={rows}");
        let mut seq = Vec::new();
        let chunks: Vec<&[u8]> = b64.as_bytes().chunks(4096).collect();
        for (idx, chunk) in chunks.iter().enumerate() {
            let m = usize::from(idx + 1 < chunks.len());
            if idx == 0 {
                seq.extend_from_slice(format!("{header},m={m};").as_bytes());
            } else {
                seq.extend_from_slice(format!("\x1b_Gm={m};").as_bytes());
            }
            seq.extend_from_slice(chunk);
            seq.extend_from_slice(b"\x1b\\");
        }
        terminal.process(&seq).unwrap();

        let mut grid = format!("\x1b[38;5;{id}m");
        for (row, &row_dia) in DIACRITICS.iter().take(rows).enumerate() {
            grid.push_str(&format!("\x1b[{};1H", row + 1));
            for &col_dia in DIACRITICS.iter().take(cols) {
                grid.push('\u{10EEEE}');
                grid.push(row_dia);
                grid.push(col_dia);
            }
        }
        grid.push_str("\x1b[0m");
        terminal.process(grid.as_bytes()).unwrap();
        terminal.image_placements().unwrap()
    }

    // Landscape non-divisible image (100x67 across 10x6 cells of 8x17):
    // triggers top/bottom letterbox offsets and +/-1px source_y rounding jitter.
    let landscape = run_virtual_case(11, 100, 67, 10, 6);
    assert_eq!(landscape.len(), 1, "landscape placements: {landscape:#?}");
    assert_eq!(
        (
            landscape[0].source_x,
            landscape[0].source_y,
            landscape[0].source_width,
            landscape[0].source_height,
            landscape[0].grid_cols,
            landscape[0].grid_rows,
        ),
        (0, 0, 100, 67, 10, 4)
    );

    // Portrait non-divisible image (67x100 across 10x6 cells of 8x17):
    // triggers horizontal centering (cell_offset_x > 0) on every row.
    let portrait = run_virtual_case(12, 67, 100, 10, 6);
    assert_eq!(portrait.len(), 1, "portrait placements: {portrait:#?}");
    assert_eq!(
        (
            portrait[0].source_x,
            portrait[0].source_y,
            portrait[0].source_width,
            portrait[0].source_height,
            portrait[0].grid_cols,
            portrait[0].grid_rows,
        ),
        (0, 0, 67, 100, 10, 6)
    );
}

#[test]
fn handoff_round_trips_screen_continuation_kitty_graphics_and_sidecars() {
    use base64::Engine as _;

    let viewport = Viewport::new(30, 5).unwrap();
    let mut source = TerminalScreen::new(viewport).unwrap();
    source
        .set_kitty_graphics_policy(crate::KittyGraphicsPolicy::remote())
        .unwrap();
    source.resize_with_cell_size(viewport, 8, 16).unwrap();

    // Populate scrollback + primary text + OSC sidecars + modes + Kitty image.
    source
        .process(b"line1\r\nline2\r\nline3\r\nline4\r\nline5\r\nactive")
        .unwrap();
    source.process(b"\x1b]2;handoff-title\x07").unwrap();
    source.process(b"\x1b]7;file://host/srv/app\x07").unwrap();
    source.process(b"\x1b]133;A\x07").unwrap();
    let msg_b64 = base64::engine::general_purpose::STANDARD.encode("busy");
    source
        .process(format!("\x1b]7501;state=working:app=claude:msg={msg_b64}\x1b\\").as_bytes())
        .unwrap();
    source
        .process(b"\x1b]3008;start=ssh-1;type=ssh;user=alice;host=box\x1b\\")
        .unwrap();
    let val_b64 = base64::engine::general_purpose::STANDARD.encode("v1");
    source
        .process(format!("\x1b]1337;SetUserVar=k={val_b64}\x07").as_bytes())
        .unwrap();
    source.process(b"\x1b]22;pointer\x07").unwrap();
    source.process(b"\x1b]72;t=a;text/plain\x1b\\").unwrap();
    source.process(b"\x1b[?2004h\x1b[=1u").unwrap();
    source
        .process(b"\x1b_Gi=7,a=T,f=32,s=1,v=1,c=2,r=1;/wAA/w==\x1b\\")
        .unwrap();
    // Leave VT parser mid-SGR sequence to verify continuation tracking.
    source.process(b"\x1b[38;2;255;").unwrap();

    let mut snap = Vec::new();
    let handoff = source.export_handoff(&mut snap).unwrap();

    let mut restored = TerminalScreen::from_handoff(snap.as_slice(), handoff).unwrap();
    // Finish the in-flight SGR sequence after restore.
    restored.process(b"0;0mR").unwrap();

    let snapshot = restored.snapshot().unwrap();
    let contents = snapshot.contents();
    assert!(contents.contains("active"), "contents: {contents:?}");
    assert!(contents.contains('R'), "contents: {contents:?}");
    assert!(restored.bracketed_paste());
    assert_eq!(restored.kitty_keyboard_flags(), 1);
    assert_eq!(restored.title(), "handoff-title");
    assert_eq!(
        restored.reported_directory().map(|dir| dir.path),
        Some("/srv/app".to_owned())
    );
    assert_eq!(restored.shell_prompt(), Some(true));
    assert_eq!(
        restored.program_status().map(|s| s.app),
        Some("claude".to_owned())
    );
    assert!(restored.execution_context().is_some());
    assert_eq!(
        restored
            .user_vars()
            .into_iter()
            .map(|v| (v.key, v.value))
            .collect::<Vec<_>>(),
        vec![("k".to_owned(), "v1".to_owned())]
    );
    assert_eq!(
        restored.pointer_shape(),
        Some(corvid_protocol::wire::PointerShape::Pointer)
    );
    assert_eq!(restored.dnd_accept_mimes(), vec!["text/plain".to_owned()]);

    // Verify scrollback history survived.
    let history = restored.history().unwrap();
    assert!(
        history.lines.iter().any(|line| line == "line1"),
        "history: {:?}",
        history.lines
    );

    // Verify Kitty image, placement, PNG encoding, and query reply all survived.
    let placements = restored.image_placements().unwrap();
    assert_eq!(placements.len(), 1);
    assert_eq!(placements[0].image_id, 7);
    assert!(restored.encode_image_png(7).unwrap().is_some());
    assert_eq!(
        restored
            .process(b"\x1b_Gi=8,a=q,f=32,s=1,v=1;/wAA/w==\x1b\\")
            .unwrap(),
        b"\x1b_Gi=8;OK\x1b\\"
    );
    assert_eq!(restored.process(b"\x1b[16t").unwrap(), b"\x1b[6;16;8t");
}

#[test]
fn handoff_preserves_alternate_screen_and_chains_continuation() {
    let viewport = Viewport::new(20, 4).unwrap();
    let mut first = TerminalScreen::new(viewport).unwrap();
    first.process(b"primary\x1b[?1049hALT").unwrap();

    let mut snap1 = Vec::new();
    let handoff1 = first.export_handoff(&mut snap1).unwrap();
    let mut second = TerminalScreen::from_handoff(snap1.as_slice(), handoff1).unwrap();
    assert!(second.alternate_screen());
    assert!(second.snapshot().unwrap().contents().contains("ALT"));

    // Start another mid-sequence after the first restore to verify retain_continuation.
    second.process(b"\x1b]2;re").unwrap();
    let mut snap2 = Vec::new();
    let handoff2 = second.export_handoff(&mut snap2).unwrap();
    let mut third = TerminalScreen::from_handoff(snap2.as_slice(), handoff2).unwrap();
    third.process(b"chained\x07").unwrap();
    assert_eq!(third.title(), "rechained");
}

#[test]
fn handoff_clears_synthetic_program_summary_and_preserves_theme_switch() {
    let viewport = Viewport::new(40, 10).unwrap();
    let mut source = TerminalScreen::new(viewport).unwrap();
    let base = corvid_protocol::wire::TerminalColors {
        foreground_rgb: Some(0x112233),
        background_rgb: Some(0x010203),
        ansi_palette: (0..16).map(|i| i * 0x010101).collect(),
        dark_mode: Some(true),
        cursor_rgb: Some(0xabcdef),
        extended_palette: Vec::new(),
    };
    source.set_colors(&base).unwrap();
    source
        .process(b"\x1b]7501;id=claude-1:state=blocked:kind=permission:app=claude\x07")
        .unwrap();
    source.process(b"\x1b]10;rgb:ff/00/00\x07").unwrap();

    let mut snap = Vec::new();
    let handoff = source.export_handoff(&mut snap).unwrap();
    let mut restored = TerminalScreen::from_handoff(snap.as_slice(), handoff).unwrap();

    // Subsequent named OSC 7501 idle/clear must clear synthetic summary record rather than shadowing id=claude-1.
    restored
        .process(b"\x1b]7501;id=claude-1:state=idle:app=claude\x07")
        .unwrap();
    assert_eq!(
        restored.program_status().map(|s| s.phase),
        Some(corvid_protocol::wire::ProgramPhase::Idle as i32)
    );

    // Changing base theme after handoff must only keep true OSC overrides while updating background/cursor.
    let next_base = corvid_protocol::wire::TerminalColors {
        foreground_rgb: Some(0xfefefe),
        background_rgb: Some(0x202020),
        ansi_palette: (0..16).map(|i| 0x101010 + i).collect(),
        dark_mode: Some(false),
        cursor_rgb: Some(0x123456),
        extended_palette: Vec::new(),
    };
    restored.set_colors(&next_base).unwrap();
    let eff = restored.effective_colors().unwrap();
    assert_eq!(eff.foreground_rgb, Some(0xff0000));
    assert_eq!(eff.background_rgb, Some(0x202020));
    assert_eq!(eff.cursor_rgb, Some(0x123456));
}

#[test]
fn esc_c_interrupting_unclosed_st_osc133_emits_reset_marker() {
    let viewport = Viewport::new(40, 10).unwrap();
    let mut screen = TerminalScreen::new(viewport).unwrap();
    screen
        .process(b"\x1b]133;A\x07\x1b]633;P;Cwd=/tmp\x07")
        .unwrap();
    assert_eq!(screen.shell_prompt(), Some(true));
    assert!(screen.reported_directory().is_some());

    screen.process(b"\x1b]133;C\x1bc").unwrap();
    assert_eq!(screen.shell_prompt(), None);
    assert_eq!(screen.reported_directory(), None);
}

#[test]
fn osc3008_nested_remote_synchronously_downgrades_kitty_file_transfer_in_same_burst() {
    let viewport = Viewport::new(40, 10).unwrap();
    let mut screen = TerminalScreen::new(viewport).unwrap();
    screen
        .set_kitty_graphics_policy(crate::KittyGraphicsPolicy::local())
        .unwrap();
    assert!(
        screen
            .effective_kitty_graphics_policy_for_test()
            .allow_file_transfer
    );

    // Same process() burst: OSC 3008 remote start followed immediately by Kitty t=f query.
    let replies = screen
        .process(b"\x1b]3008;start=1;type=ssh;hostname=prod\x07\x1b_Gi=1,a=q,t=f;/etc/passwd\x1b\\")
        .unwrap();
    assert!(
        !screen
            .effective_kitty_graphics_policy_for_test()
            .allow_file_transfer
    );
    // Remote policy must have blocked t=f before ghostty processed the Kitty query.
    assert!(
        !String::from_utf8_lossy(&replies).contains("OK"),
        "t=f must be blocked synchronously in same burst: {replies:?}"
    );

    // Ending the remote context restores local() allow_file_transfer.
    screen.process(b"\x1b]3008;end=1\x07").unwrap();
    assert!(
        screen
            .effective_kitty_graphics_policy_for_test()
            .allow_file_transfer
    );
}

#[test]
fn osc7577_terminal_screen_handles_chunking_limits_resets_and_handoff() {
    use base64::Engine as _;

    const TOKEN: &str = "dummy-token-replace-me";
    const NOW: u64 = 1_795_543_200;

    let viewport = Viewport::new(40, 10).unwrap();
    let mut screen = TerminalScreen::new(viewport).unwrap();
    screen.set_program_resume_token(Some(TOKEN.to_owned()));
    screen.set_program_resume_clock_for_test(Some(NOW));

    // Query `OSC 7577;?` is reserved and ignored with no reply.
    assert!(screen.process(b"\x1b]7577;?\x1b\\").unwrap().is_empty());
    assert!(screen.take_vt_events().is_empty());

    // 2048-byte portable report split across arbitrary small chunks (exceeds vte's 1 KiB buffer).
    let long_arg = "a".repeat(1400);
    let encoded_prog = base64::engine::general_purpose::STANDARD.encode("claude");
    let encoded_arg = base64::engine::general_purpose::STANDARD.encode(&long_arg);
    let head = format!("pid=4242:time={NOW}:argv={encoded_prog},{encoded_arg}");
    let seq = crate::sgr::program_resume::sign_for_test(&head, TOKEN);
    assert!(seq.len() > 1500 && seq.len() <= 2048);
    for chunk in seq.as_bytes().chunks(7) {
        assert!(screen.process(chunk).unwrap().is_empty());
    }
    assert_eq!(screen.program_resume_records().len(), 1);
    assert_eq!(
        screen.program_resume_records()[0].argv,
        vec!["claude".to_owned(), long_arg]
    );
    assert_eq!(
        screen.take_vt_events(),
        vec![crate::VtEvent::ProgramResume(
            crate::ProgramResumeEvent::Reported(screen.program_resume_records()[0].clone())
        )]
    );

    // Oversized (>4096 bytes) report is ignored without affecting the existing record.
    let huge_arg = base64::engine::general_purpose::STANDARD.encode("z".repeat(3200));
    let huge_head = format!("pid=4242:time={}:argv={encoded_prog},{huge_arg}", NOW + 1);
    let huge_seq = crate::sgr::program_resume::sign_for_test(&huge_head, TOKEN);
    assert!(huge_seq.len() > 4096);
    screen.process(huge_seq.as_bytes()).unwrap();
    assert_eq!(screen.program_resume_records().len(), 1);
    assert!(screen.take_vt_events().is_empty());

    // Untrusted RIS (\x1bc) and OSC 133;A MUST NOT clear accepted OSC 7577 records.
    screen.process(b"\x1bc\x1b]133;A\x07").unwrap();
    assert_eq!(screen.program_resume_records().len(), 1);

    // Live handoff preserves token, records, and monotonic last_time.
    let mut snap = Vec::new();
    let handoff = screen.export_handoff(&mut snap).unwrap();
    assert_eq!(handoff.sidecar.program_resume.token.as_deref(), Some(TOKEN));
    let mut restored = TerminalScreen::from_handoff(snap.as_slice(), handoff).unwrap();
    restored.set_program_resume_clock_for_test(Some(NOW + 2));
    assert_eq!(restored.program_resume_records().len(), 1);

    // Earlier timestamp than preserved last_time (NOW) is still ignored after handoff.
    let stale_head = format!("pid=4242:time={}:clear=1", NOW - 1);
    let stale_seq = crate::sgr::program_resume::sign_for_test(&stale_head, TOKEN);
    restored.process(stale_seq.as_bytes()).unwrap();
    assert_eq!(restored.program_resume_records().len(), 1);

    // Valid clear=1 after handoff clears the record using the preserved token.
    let clear_head = format!("pid=4242:time={}:clear=1", NOW + 2);
    let clear_seq = crate::sgr::program_resume::sign_for_test(&clear_head, TOKEN);
    restored.process(clear_seq.as_bytes()).unwrap();
    assert!(restored.program_resume_records().is_empty());
    assert_eq!(
        restored.take_vt_events(),
        vec![crate::VtEvent::ProgramResume(
            crate::ProgramResumeEvent::Cleared {
                pid: 4242,
                reported_unix_secs: NOW + 2,
            }
        )]
    );
}

#[test]
fn answers_osc_21_multi_color_queries_sets_and_resets() {
    let mut screen = terminal(80, 24);

    let initial_reply = String::from_utf8(
        screen
            .process(b"\x1b]21;foreground=?;background=?;cursor=?;0=?;196=?\x07")
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        initial_reply,
        "\x1b]21;foreground=rgb:d4/d4/d8;background=rgb:1c/1c/20;cursor=;0=rgb:00/00/00;196=rgb:ff/00/00\x07"
    );

    // Mixed set, query, and reset in one ST-terminated sequence preserves order and ST terminator.
    let mixed_reply = String::from_utf8(
        screen
            .process(
                b"\x1b]21;foreground=aliceblue;background=rgbi:0.0/1.0/0.0;cursor=#112233;196=#445566;foreground=?;background=?;cursor=?;196=?;background=;background=?\x1b\\",
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        mixed_reply,
        "\x1b]21;foreground=rgb:f0/f8/ff;background=rgb:00/ff/00;cursor=rgb:11/22/33;196=rgb:44/55/66;background=rgb:1c/1c/20\x1b\\"
    );

    let effective = screen.effective_colors().unwrap();
    assert_eq!(effective.foreground_rgb, Some(0xf0f8ff));
    assert_eq!(effective.background_rgb, None);
    assert_eq!(effective.cursor_rgb, Some(0x112233));
    assert!(effective.ansi_palette.is_empty());
    assert_eq!(
        effective.extended_palette,
        vec![corvid_protocol::wire::PaletteOverride {
            index: 196,
            rgb: 0x445566,
        }]
    );

    // Malformed values and unknown keys are ignored safely without dropping valid overrides.
    assert!(
        screen
            .process(
                "\x1b]21;foreground=#한;256=#112233;selection_foreground=#abcdef\x07".as_bytes()
            )
            .unwrap()
            .is_empty()
    );
    assert_eq!(screen.effective_colors(), Some(effective));

    // Resetting all overridden colors clears effective_colors().
    screen
        .process(b"\x1b]21;196=;cursor=;foreground=\x07")
        .unwrap();
    assert_eq!(screen.effective_colors(), None);
}

#[test]
fn pushes_pops_and_reports_color_stack_via_csi_and_kitty_osc() {
    let mut screen = terminal(80, 24);
    assert_eq!(screen.process(b"\x1b[#R").unwrap(), b"\x1b[0#Q");
    assert!(screen.process(b"\x1b[#Q\x1b]30101\x07").unwrap().is_empty());
    assert_eq!(screen.effective_colors(), None);

    // Push base state (slot 0), then override layer 1, push via Kitty OSC 30001, then override layer 2.
    screen.process(b"\x1b[#P").unwrap();
    assert_eq!(screen.process(b"\x1b[#R").unwrap(), b"\x1b[1#Q");

    screen
        .process(b"\x1b]21;foreground=#112233;background=#223344;cursor=#334455;1=#aa0000;196=#00aa00\x07")
        .unwrap();
    screen.process(b"\x1b]30001\x07").unwrap();
    assert_eq!(screen.process(b"\x1b[#R").unwrap(), b"\x1b[2#Q");

    screen
        .process(b"\x1b]10;#fedcba\x07\x1b]11;#654321\x07\x1b]12;#abcdef\x07\x1b]4;1;#0000ff\x07\x1b]21;196=#998877\x1b\\")
        .unwrap();
    assert_eq!(
        screen.snapshot().unwrap().screen().cursor.color,
        Some((0xab, 0xcd, 0xef))
    );

    // Pop layer 2 via Kitty OSC 30101 (ST) -> restores layer 1 in queries, render state, and effective_colors().
    screen.process(b"\x1b]30101\x1b\\").unwrap();
    assert_eq!(screen.process(b"\x1b[#R").unwrap(), b"\x1b[1#Q");
    assert_eq!(
        screen.process(b"\x1b]21;foreground=?;background=?;cursor=?;1=?;196=?\x07").unwrap(),
        b"\x1b]21;foreground=rgb:11/22/33;background=rgb:22/33/44;cursor=rgb:33/44/55;1=rgb:aa/00/00;196=rgb:00/aa/00\x07"
    );
    assert_eq!(
        screen.process(b"\x1b]12;?\x07").unwrap(),
        b"\x1b]12;rgb:3333/4444/5555\x07"
    );
    assert_eq!(
        screen.snapshot().unwrap().screen().cursor.color,
        Some((0x33, 0x44, 0x55))
    );
    let layer1 = screen.effective_colors().unwrap();
    assert_eq!(layer1.foreground_rgb, Some(0x112233));
    assert_eq!(layer1.background_rgb, Some(0x223344));
    assert_eq!(layer1.cursor_rgb, Some(0x334455));
    assert_eq!(layer1.ansi_palette[1], 0xaa0000);
    assert_eq!(
        layer1.extended_palette,
        vec![corvid_protocol::wire::PaletteOverride {
            index: 196,
            rgb: 0x00aa00,
        }]
    );

    // Pop layer 1 via CSI # Q -> restores defaults cleanly.
    screen.process(b"\x1b[#Q").unwrap();
    assert_eq!(screen.process(b"\x1b[#R").unwrap(), b"\x1b[0#Q");
    assert_eq!(screen.effective_colors(), None);
    assert_eq!(screen.snapshot().unwrap().screen().cursor.color, None);
    assert_eq!(
        screen.process(b"\x1b]21;cursor=?\x07").unwrap(),
        b"\x1b]21;cursor=\x07"
    );

    // Verify 10-slot FIFO overflow: push 11 distinct foregrounds (0x01..=0x0b), so 0x01 is evicted.
    for i in 1u8..=11 {
        let seq = format!("\x1b]21;foreground=#{i:02x}0000\x07\x1b[#P");
        screen.process(seq.as_bytes()).unwrap();
    }
    assert_eq!(screen.process(b"\x1b[#R").unwrap(), b"\x1b[10#Q");
    for expected in (2u8..=11).rev() {
        screen.process(b"\x1b[#Q").unwrap();
        let reply =
            String::from_utf8(screen.process(b"\x1b]21;foreground=?\x07").unwrap()).unwrap();
        assert_eq!(
            reply,
            format!("\x1b]21;foreground=rgb:{expected:02x}/00/00\x07")
        );
    }
    assert_eq!(screen.process(b"\x1b[#R").unwrap(), b"\x1b[0#Q");

    // 1-based explicit slot save/restore (CSI 3 # P / CSI 3 # Q) does not mutate depth or consume slot.
    screen
        .process(b"\x1b]21;foreground=#778899\x07\x1b[3#P")
        .unwrap();
    assert_eq!(screen.process(b"\x1b[#R").unwrap(), b"\x1b[0#Q");
    screen
        .process(b"\x1b]21;foreground=#000000\x07\x1b[3#Q")
        .unwrap();
    assert_eq!(screen.process(b"\x1b[#R").unwrap(), b"\x1b[0#Q");
    assert_eq!(
        screen.process(b"\x1b]21;foreground=?\x07").unwrap(),
        b"\x1b]21;foreground=rgb:77/88/99\x07"
    );
    screen
        .process(b"\x1b]21;foreground=#000000\x07\x1b[3#Q")
        .unwrap();
    assert_eq!(
        screen.process(b"\x1b]21;foreground=?\x07").unwrap(),
        b"\x1b]21;foreground=rgb:77/88/99\x07"
    );
    assert!(screen.process(b"\x1b[11#P\x1b[11#Q").unwrap().is_empty());

    // Push and pop > 48 overridden palette indices (160 indices) to verify batched OSC 21 restore stays within libghostty-vt's buffer limit.
    let mut wide_palette_seq = String::new();
    for idx in 16u8..176u8 {
        wide_palette_seq.push_str(&format!("\x1b]21;{idx}=#{idx:02x}1122\x07"));
    }
    screen.process(wide_palette_seq.as_bytes()).unwrap();
    screen.process(b"\x1b[#P\x1b]104\x07\x1b[#Q").unwrap();
    let restored_wide = screen.effective_colors().unwrap();
    assert_eq!(restored_wide.extended_palette.len(), 160);
    assert_eq!(
        restored_wide.extended_palette.first().copied(),
        Some(corvid_protocol::wire::PaletteOverride {
            index: 16,
            rgb: 0x101122,
        })
    );
    assert_eq!(
        restored_wide.extended_palette.last().copied(),
        Some(corvid_protocol::wire::PaletteOverride {
            index: 175,
            rgb: 0xaf1122,
        })
    );
    assert_eq!(
        screen.process(b"\x1b]21;175=?\x07").unwrap(),
        b"\x1b]21;175=rgb:af/11/22\x07"
    );
}

#[test]
fn color_stack_pop_preserves_theme_switch_and_resets_on_ris_but_not_decstr() {
    let mut screen = terminal(80, 24);
    let dark = corvid_protocol::wire::TerminalColors {
        foreground_rgb: Some(0xeeeeee),
        background_rgb: Some(0x111111),
        ansi_palette: corvid_protocol::DEFAULT_ANSI_PALETTE_16.to_vec(),
        dark_mode: Some(true),
        cursor_rgb: None,
        extended_palette: Vec::new(),
    };
    screen.set_colors(&dark).unwrap();

    // App pushes defaults, overrides fg/bg, then user switches to a light theme before pop.
    screen
        .process(b"\x1b[#P\x1b]21;foreground=#ff0000;background=#00ff00\x07")
        .unwrap();
    let light = corvid_protocol::wire::TerminalColors {
        foreground_rgb: Some(0x222222),
        background_rgb: Some(0xfafafa),
        ansi_palette: corvid_protocol::DEFAULT_ANSI_PALETTE_16.to_vec(),
        dark_mode: Some(false),
        cursor_rgb: None,
        extended_palette: Vec::new(),
    };
    screen.set_colors(&light).unwrap();

    screen.process(b"\x1b[#Q").unwrap();
    assert_eq!(screen.effective_colors(), None);
    assert_eq!(
        screen
            .process(b"\x1b]21;foreground=?;background=?\x07")
            .unwrap(),
        b"\x1b]21;foreground=rgb:22/22/22;background=rgb:fa/fa/fa\x07"
    );

    // DECSTR (CSI ! p) resets palette overrides while keeping dynamic colors and color stack.
    screen
        .process(
            b"\x1b[#P\x1b]21;foreground=#abcdef;cursor=#123456;1=#ff0000;196=#00ff00\x07\x1b[!p",
        )
        .unwrap();
    assert_eq!(screen.process(b"\x1b[#R").unwrap(), b"\x1b[1#Q");
    assert_eq!(
        screen
            .process(b"\x1b]21;foreground=?;cursor=?;1=?;196=?\x07")
            .unwrap(),
        b"\x1b]21;foreground=rgb:ab/cd/ef;cursor=rgb:12/34/56;1=rgb:eb/77/7d;196=rgb:ff/00/00\x07"
    );

    // RIS (ESC c) clears both the color stack and all dynamic/palette overrides.
    screen.process(b"\x1bc").unwrap();
    assert_eq!(screen.process(b"\x1b[#R").unwrap(), b"\x1b[0#Q");
    assert_eq!(screen.effective_colors(), None);
    assert_eq!(
        screen
            .process(b"\x1b]10;?\x07\x1b]21;cursor=?\x07")
            .unwrap(),
        b"\x1b]10;rgb:2222/2222/2222\x07\x1b]21;cursor=\x07"
    );
}

#[test]
fn preserves_osc_21_and_color_stack_fifo_ordering_across_byte_chunks() {
    let mut screen = terminal(80, 24);
    let burst =
        b"\x1b]21;foreground=#102030;foreground=?\x1b\\\x1b]30001\x07\x1b[#R\x1b]30101\x1b\\\x1b[#R\x1b[c";
    let mut replies = Vec::new();
    for byte in burst.chunks(1) {
        replies.extend_from_slice(&screen.process(byte).unwrap());
    }
    assert_eq!(
        String::from_utf8(replies).unwrap(),
        "\x1b]21;foreground=rgb:10/20/30\x1b\\\x1b[1#Q\x1b[0#Q\x1b[?6c"
    );
}

#[test]
fn handoff_preserves_osc_21_extended_palette_and_color_stack() {
    let mut source = terminal(80, 24);
    let base = corvid_protocol::wire::TerminalColors {
        foreground_rgb: Some(0xd4d4d8),
        background_rgb: Some(0x1c1c20),
        ansi_palette: corvid_protocol::DEFAULT_ANSI_PALETTE_16.to_vec(),
        dark_mode: Some(true),
        cursor_rgb: Some(0xaaaaaa),
        extended_palette: Vec::new(),
    };
    source.set_colors(&base).unwrap();
    source
        .process(
            b"\x1b[#P\x1b]21;foreground=#123456;cursor=#654321;1=#aa0000;196=#00bbcc\x07\x1b[#P\x1b]21;foreground=#ffffff;232=#112233\x07",
        )
        .unwrap();

    let mut snap = Vec::new();
    let handoff = source.export_handoff(&mut snap).unwrap();
    let mut restored = TerminalScreen::from_handoff(snap.as_slice(), handoff).unwrap();

    let after_handoff = restored.effective_colors().unwrap();
    assert_eq!(after_handoff.foreground_rgb, Some(0xffffff));
    assert_eq!(after_handoff.cursor_rgb, Some(0x654321));
    assert_eq!(after_handoff.ansi_palette[1], 0xaa0000);
    assert_eq!(
        after_handoff.extended_palette,
        vec![
            corvid_protocol::wire::PaletteOverride {
                index: 196,
                rgb: 0x00bbcc,
            },
            corvid_protocol::wire::PaletteOverride {
                index: 232,
                rgb: 0x112233,
            },
        ]
    );
    assert_eq!(restored.process(b"\x1b[#R").unwrap(), b"\x1b[2#Q");

    restored.process(b"\x1b[#Q").unwrap();
    let popped_once = restored.effective_colors().unwrap();
    assert_eq!(popped_once.foreground_rgb, Some(0x123456));
    assert_eq!(popped_once.cursor_rgb, Some(0x654321));
    assert_eq!(popped_once.ansi_palette[1], 0xaa0000);
    assert_eq!(
        popped_once.extended_palette,
        vec![corvid_protocol::wire::PaletteOverride {
            index: 196,
            rgb: 0x00bbcc,
        }]
    );

    restored.process(b"\x1b[#Q").unwrap();
    assert_eq!(restored.effective_colors(), None);
    assert_eq!(restored.process(b"\x1b[#R").unwrap(), b"\x1b[0#Q");
}

#[test]
fn cold_snapshot_round_trips_styled_scrollback_and_emits_divider() {
    let mut source = terminal(72, 6);
    for line in 0..10 {
        let msg = format!("\x1b[38;2;255;128;64mline-{line}\x1b[0m\r\n");
        source.process(msg.as_bytes()).unwrap();
    }
    let mut bytes = Vec::new();
    let export = source.export_cold_snapshot(&mut bytes, false).unwrap();
    assert_eq!(export.cols, 72);
    assert_eq!(export.rows, 6);
    assert_eq!(export.uncompressed_bytes, bytes.len() as u64);
    assert!(!export.includes_kitty_images);

    let target_viewport = Viewport::new(72, 8).unwrap();
    let mut restored = TerminalScreen::from_cold_snapshot(
        bytes.as_slice(),
        target_viewport,
        crate::KittyGraphicsPolicy::disabled(),
        Some("2026-12-18 07:10 UTC"),
    )
    .unwrap();
    restored.process(b"new-shell$ ready\r\n").unwrap();

    let history = restored.history().unwrap();
    let text = history.lines.join("\n");
    assert!(text.contains("line-0"));
    assert!(text.contains("line-9"));
    assert!(text.contains("Restored scrollback (saved 2026-12-18 07:10 UTC"));
    assert!(text.contains("new-shell$ ready"));
    assert!(text.find("line-9").unwrap() < text.find("Restored scrollback").unwrap());
    assert!(text.find("Restored scrollback").unwrap() < text.find("new-shell$ ready").unwrap());
}

#[test]
fn cold_snapshot_exits_alt_screen_and_clears_sticky_modes_and_continuation() {
    let mut source = terminal(80, 10);
    source.process(b"primary-line-before-tui\r\n").unwrap();
    // Enable sticky dead-process states: alt-screen, mouse tracking, focus events,
    // bracketed paste, Kitty keyboard flags, color stack push, and leave a CSI incomplete.
    source
        .process(
            b"\x1b[#P\x1b]21;foreground=#112233\x07\x1b[?1049h\x1b[?1003h\x1b[?1006h\x1b[?1004h\x1b[?2004h\x1b[?2026h\x1b[>15u\x1b[?1hALT-SCREEN\x1b[38;2;200",
        )
        .unwrap();
    assert!(source.alternate_screen());
    assert!(source.bracketed_paste());
    assert_ne!(source.kitty_keyboard_flags(), 0);
    assert_eq!(source.process(b"\x1b[#R").unwrap(), b"\x1b[1#Q");

    let mut bytes = Vec::new();
    source.export_cold_snapshot(&mut bytes, false).unwrap();

    let mut restored = TerminalScreen::from_cold_snapshot(
        bytes.as_slice(),
        Viewport::new(80, 10).unwrap(),
        crate::KittyGraphicsPolicy::disabled(),
        None,
    )
    .unwrap();
    assert!(!restored.alternate_screen());
    assert!(!restored.bracketed_paste());
    assert_eq!(restored.kitty_keyboard_flags(), 0);
    assert!(!restored.focus_events());
    assert_eq!(
        restored.mouse_tracking(),
        corvid_protocol::wire::MouseTrackingMode::None
    );
    assert_eq!(restored.process(b"\x1b[#R").unwrap(), b"\x1b[0#Q");

    restored.process(b"fresh-prompt$ ").unwrap();
    let visible = restored.snapshot().unwrap().contents();
    assert!(visible.contains("primary-line-before-tui"));
    assert!(visible.contains("Restored scrollback (session ended)"));
    assert!(visible.contains("fresh-prompt$"));
    assert!(!visible.contains("ALT-SCREEN"));
}

#[test]
fn cold_snapshot_strips_kitty_images_when_disabled_and_keeps_when_enabled() {
    let mut source = terminal(40, 6);
    source
        .set_kitty_graphics_policy(crate::KittyGraphicsPolicy::local())
        .unwrap();
    source
        .resize_with_cell_size(Viewport::new(40, 6).unwrap(), 8, 16)
        .unwrap();
    source
        .process(b"img:\x1b_Gi=7,a=T,f=32,s=1,v=1,c=1,r=1;/wAA/w==\x1b\\\r\n")
        .unwrap();
    assert_eq!(source.image_placements().unwrap().len(), 1);

    let mut stripped = Vec::new();
    let export_stripped = source.export_cold_snapshot(&mut stripped, false).unwrap();
    assert!(!export_stripped.includes_kitty_images);

    let restored_stripped = TerminalScreen::from_cold_snapshot(
        stripped.as_slice(),
        Viewport::new(40, 6).unwrap(),
        crate::KittyGraphicsPolicy::local(),
        None,
    )
    .unwrap();
    assert!(restored_stripped.image_placements().unwrap().is_empty());

    let mut kept = Vec::new();
    let export_kept = source.export_cold_snapshot(&mut kept, true).unwrap();
    assert!(export_kept.includes_kitty_images);
    assert!(kept.len() > stripped.len());

    let restored_kept = TerminalScreen::from_cold_snapshot(
        kept.as_slice(),
        Viewport::new(40, 6).unwrap(),
        crate::KittyGraphicsPolicy::local(),
        None,
    )
    .unwrap();
    assert_eq!(restored_kept.image_placements().unwrap().len(), 1);
}

#[test]
fn cold_snapshot_empty_screen_skips_divider_and_narrow_viewport_fits_single_line() {
    let source = terminal(80, 10);
    let mut empty_bytes = Vec::new();
    source
        .export_cold_snapshot(&mut empty_bytes, false)
        .unwrap();
    let empty_restored = TerminalScreen::from_cold_snapshot(
        empty_bytes.as_slice(),
        Viewport::new(80, 10).unwrap(),
        crate::KittyGraphicsPolicy::disabled(),
        Some("2026-12-18 07:10 UTC"),
    )
    .unwrap();
    assert!(
        empty_restored
            .snapshot()
            .unwrap()
            .contents()
            .trim()
            .is_empty()
    );

    let mut non_empty = terminal(24, 6);
    non_empty.process(b"hello\r\n").unwrap();
    let mut narrow_bytes = Vec::new();
    non_empty
        .export_cold_snapshot(&mut narrow_bytes, false)
        .unwrap();
    let narrow_restored = TerminalScreen::from_cold_snapshot(
        narrow_bytes.as_slice(),
        Viewport::new(18, 6).unwrap(),
        crate::KittyGraphicsPolicy::disabled(),
        Some("2026-12-18 07:10 UTC"),
    )
    .unwrap();
    let snap = narrow_restored.snapshot().unwrap();
    let divider_rows: Vec<_> = (0..6u16)
        .filter(|&r| {
            snap.0
                .row(r)
                .unwrap()
                .iter()
                .any(|c| !c.contents().is_empty())
        })
        .collect();
    assert_eq!(divider_rows.len(), 2);
}
