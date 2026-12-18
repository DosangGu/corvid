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
}
