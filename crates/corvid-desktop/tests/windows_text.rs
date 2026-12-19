#[cfg(windows)]
#[allow(dead_code, unused_imports)]
#[path = "../src/error_format.rs"]
mod error_format;

#[cfg(windows)]
#[allow(dead_code)]
#[path = "../src/config/preferences.rs"]
mod preferences;

#[cfg(windows)]
#[allow(dead_code)]
#[path = "../src/config/terminal_fonts.rs"]
mod terminal_fonts;

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui::{font, px};
    use terminal_fonts::{DEFAULT_FONT, FONT_SIZE};

    let outcome: Rc<RefCell<anyhow::Result<()>>> = Rc::new(RefCell::new(Ok(())));
    let inner = Rc::clone(&outcome);
    gpui_platform::application().run(move |cx| {
        let check = (|| -> anyhow::Result<()> {
            let text = cx.text_system();
            let ui = text.resolve_font(&font("Segoe UI"));
            let narrow = text.advance(ui, px(15.), 'i')?.width;
            let wide = text.advance(ui, px(15.), 'W')?.width;
            // GPUI's fallback text system invents uniform metrics but paints no glyphs.
            assert!(
                wide > narrow,
                "Windows must use its native DirectWrite text backend"
            );

            assert_eq!(DEFAULT_FONT, "Consolas");
            let terminal = text.resolve_font(&font(DEFAULT_FONT));
            let narrow = text.advance(terminal, FONT_SIZE, 'i')?.width;
            let wide = text.advance(terminal, FONT_SIZE, 'W')?.width;
            assert_eq!(narrow, wide);
            verify_preferences(text)?;
            println!(
                "PASS Windows: DirectWrite native fonts, Consolas default, saved selection, missing-font fallback and clipboard preference"
            );
            Ok(())
        })();
        *inner.borrow_mut() = check;
        cx.quit();
    });
    outcome.replace(Ok(()))
}

#[cfg(windows)]
fn verify_preferences(text: &gpui::TextSystem) -> anyhow::Result<()> {
    use terminal_fonts::{DEFAULT_FONT, TerminalFonts};

    let state = tempfile::tempdir()?;
    let mut fonts = TerminalFonts::load(state.path(), text);
    assert_eq!(fonts.current().as_str(), DEFAULT_FONT);
    assert_eq!(fonts.default_family().as_str(), DEFAULT_FONT);
    assert!(fonts.selected().is_none());
    assert!(fonts.store().allows_clipboard_write());
    let alternate = fonts
        .available()
        .iter()
        .find(|family| family.as_str() != DEFAULT_FONT)
        .expect("Windows provides additional monospaced fonts")
        .clone();

    fonts.apply_clipboard_write_local(false);
    fonts
        .store()
        .update(|preferences| preferences.allow_clipboard_write = false)?;
    fonts.apply_font_local(Some(alternate.clone()))?;
    fonts
        .store()
        .update(|preferences| preferences.font_family = Some(alternate.to_string()))?;
    let mut restored = TerminalFonts::load(state.path(), text);
    assert_eq!(restored.current(), &alternate);
    assert_eq!(restored.selected(), Some(&alternate));
    assert!(!restored.store().allows_clipboard_write());
    restored.apply_font_local(None)?;
    restored
        .store()
        .update(|preferences| preferences.font_family = None)?;
    assert_eq!(
        TerminalFonts::load(state.path(), text).current().as_str(),
        DEFAULT_FONT
    );

    std::fs::write(
        state.path().join("desktop-preferences/terminal.json"),
        r#"{"font_family":"Corvid Missing Font Fixture"}"#,
    )?;
    let fallback = TerminalFonts::load(state.path(), text);
    assert_eq!(fallback.current().as_str(), DEFAULT_FONT);
    assert!(fallback.selected().is_none());
    assert!(fallback.store().allows_clipboard_write());
    Ok(())
}

#[cfg(not(windows))]
fn main() {}
