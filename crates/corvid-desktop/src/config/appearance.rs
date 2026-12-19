use std::path::{Path, PathBuf};

use anyhow::Result;
#[cfg(unix)]
use corvid_protocol::unix::RuntimeDir as Directory;
#[cfg(windows)]
use corvid_protocol::windows::StateDirectory as Directory;
use gpui::{App, Global, KeyDownEvent, Pixels, PromptLevel, Rems, Window, px, rems};
use serde::{Deserialize, Serialize};

use crate::config::terminal_fonts::DEFAULT_FONT_SIZE;

const FILE: &str = "appearance.json";
const BASE_REM: f32 = 16.;
const APP_DEFAULT: u16 = 100;
pub const TERMINAL_SHORTCUTS: &str = if cfg!(target_os = "macos") {
    "Cmd++ / Cmd+− / Cmd+0"
} else {
    "Ctrl++ / Ctrl+− / Ctrl+0"
};

/// A layout length expressed in pixels at the default app scale.
pub fn ui_px(value: f32) -> Rems {
    rems(value / BASE_REM)
}

#[derive(Clone, Copy)]
pub enum Scope {
    App,
    Terminal,
}

impl Scope {
    fn limits(self) -> (u16, u16, u16, u16) {
        match self {
            Self::App => (80, 140, 10, APP_DEFAULT),
            Self::Terminal => (8, 32, 1, DEFAULT_FONT_SIZE),
        }
    }
}

#[derive(Clone, Copy)]
pub enum Change {
    Decrease,
    Reset,
    Increase,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UiTheme {
    #[default]
    NeutralObsidian,
    WarmGraphite,
    CorvidInk,
}

impl UiTheme {
    pub const ALL: [Self; 3] = [Self::NeutralObsidian, Self::WarmGraphite, Self::CorvidInk];

    pub fn label(self) -> &'static str {
        match self {
            Self::NeutralObsidian => "Neutral Obsidian",
            Self::WarmGraphite => "Warm Graphite & Brass",
            Self::CorvidInk => "Corvid Ink",
        }
    }

    pub fn palette(self) -> ThemePalette {
        match self {
            Self::NeutralObsidian => ThemePalette {
                terminal_bg: 0x1c1c20,
                terminal_fg: 0xd4d4d8,
                background: 0x141416,
                panel: 0x18181b,
                active_surface: 0x252529,
                hover_surface: 0x202024,
                border: 0x27272c,
                active_border: 0x3f3f46,
                text: 0xededf0,
                muted: 0x8b8b95,
                accent: 0x6ca9ec,
                attention: 0xeb777d,
                navigation_highlight: 0xe5a93c,
            },
            Self::WarmGraphite => ThemePalette {
                terminal_bg: 0x141312,
                terminal_fg: 0xebe7e0,
                background: 0x171615,
                panel: 0x1d1b19,
                active_surface: 0x2a2723,
                hover_surface: 0x24211e,
                border: 0x2e2b27,
                active_border: 0x47423b,
                text: 0xebe7e0,
                muted: 0x948d83,
                accent: 0xd99b52,
                attention: 0xe06c58,
                navigation_highlight: 0xd99b52,
            },
            Self::CorvidInk => ThemePalette {
                terminal_bg: 0x0e1014,
                terminal_fg: 0xe6eaf0,
                background: 0x111419,
                panel: 0x161920,
                active_surface: 0x212632,
                hover_surface: 0x1c202a,
                border: 0x262c37,
                active_border: 0x3c4557,
                text: 0xe6eaf0,
                muted: 0x8892a2,
                accent: 0x7aa2d4,
                attention: 0xe2a856,
                navigation_highlight: 0xe2a856,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThemePalette {
    pub terminal_bg: u32,
    pub terminal_fg: u32,
    pub background: u32,
    pub panel: u32,
    pub active_surface: u32,
    pub hover_surface: u32,
    pub border: u32,
    pub active_border: u32,
    pub text: u32,
    pub muted: u32,
    pub accent: u32,
    pub attention: u32,
    pub navigation_highlight: u32,
}

impl ThemePalette {
    pub fn terminal_colors(self) -> corvid_protocol::wire::TerminalColors {
        corvid_protocol::wire::TerminalColors {
            foreground_rgb: Some(self.terminal_fg),
            background_rgb: Some(self.terminal_bg),
            ansi_palette: corvid_protocol::DEFAULT_ANSI_PALETTE_16.to_vec(),
            dark_mode: Some(corvid_protocol::terminal_colors_is_dark_rgb(
                self.terminal_bg,
            )),
            cursor_rgb: None,
            extended_palette: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(default)]
struct Sizes {
    app_percent: u16,
    terminal_px: u16,
    theme: UiTheme,
}

impl Default for Sizes {
    fn default() -> Self {
        Self {
            app_percent: APP_DEFAULT,
            terminal_px: DEFAULT_FONT_SIZE,
            theme: UiTheme::default(),
        }
    }
}

impl Sizes {
    fn get_mut(&mut self, scope: Scope) -> &mut u16 {
        match scope {
            Scope::App => &mut self.app_percent,
            Scope::Terminal => &mut self.terminal_px,
        }
    }
}

pub struct Appearance {
    path: PathBuf,
    sizes: Sizes,
}

impl Global for Appearance {}

impl Appearance {
    pub fn load(state: &Path) -> Self {
        let path = state.join("desktop-preferences");
        let mut sizes = Self::read(&path).unwrap_or_else(|error| {
            eprintln!("Could not read Desktop appearance preferences: {error:#}");
            Sizes::default()
        });
        for scope in [Scope::App, Scope::Terminal] {
            let (min, max, _, _) = scope.limits();
            let value = sizes.get_mut(scope);
            *value = (*value).clamp(min, max);
        }
        Self { path, sizes }
    }

    fn read(path: &Path) -> Result<Sizes> {
        if path.try_exists()?
            && let Some(bytes) = Directory::open(path)?.read_private_file(FILE, 4096)?
        {
            return Ok(serde_json::from_slice(&bytes)?);
        }
        Ok(Sizes::default())
    }

    pub fn value(&self, scope: Scope) -> u16 {
        match scope {
            Scope::App => self.sizes.app_percent,
            Scope::Terminal => self.sizes.terminal_px,
        }
    }

    pub fn target(&self, scope: Scope, change: Change) -> u16 {
        let value = self.value(scope);
        let (min, max, step, default) = scope.limits();
        match change {
            Change::Decrease => value.saturating_sub(step).max(min),
            Change::Increase => (value + step).min(max),
            Change::Reset => default,
        }
    }

    pub fn rem_size(&self) -> Pixels {
        px(BASE_REM * self.scale())
    }

    pub fn terminal_size(&self) -> Pixels {
        px(f32::from(self.sizes.terminal_px) * self.scale())
    }

    fn scale(&self) -> f32 {
        f32::from(self.sizes.app_percent) / f32::from(APP_DEFAULT)
    }

    fn save(&mut self, scope: Scope, value: u16) -> Result<()> {
        let mut sizes = self.sizes;
        *sizes.get_mut(scope) = value;
        self.write_sizes(sizes)
    }

    pub fn theme(&self) -> UiTheme {
        self.sizes.theme
    }

    pub fn palette(&self) -> ThemePalette {
        self.sizes.theme.palette()
    }

    pub fn set_theme(&mut self, theme: UiTheme) -> Result<()> {
        let mut sizes = self.sizes;
        sizes.theme = theme;
        self.write_sizes(sizes)
    }

    fn write_sizes(&mut self, sizes: Sizes) -> Result<()> {
        let directory = Directory::create_all(&self.path)?;
        directory.replace_private_file(FILE, &serde_json::to_vec(&sizes)?)?;
        self.sizes = sizes;
        Ok(())
    }
}

pub fn adjust(scope: Scope, change: Change, window: &mut Window, cx: &mut App) {
    let appearance = cx.global::<Appearance>();
    let target = appearance.target(scope, change);
    if target == appearance.value(scope) {
        return;
    }
    match cx.global_mut::<Appearance>().save(scope, target) {
        Ok(()) => cx.refresh_windows(),
        Err(error) => {
            drop(window.prompt(
                PromptLevel::Warning,
                "Could not save the appearance settings",
                Some(&crate::error_format::format_desktop_error(&error)),
                &["OK"],
                cx,
            ));
        }
    }
}

pub fn terminal_shortcut(event: &KeyDownEvent, window: &mut Window, cx: &mut App) -> bool {
    let Some(change) = terminal_change(&event.keystroke) else {
        return false;
    };
    if !event.is_held {
        adjust(Scope::Terminal, change, window, cx);
    }
    cx.stop_propagation();
    true
}

fn terminal_change(key: &gpui::Keystroke) -> Option<Change> {
    let modifiers = key.modifiers;
    let primary = if cfg!(target_os = "macos") {
        modifiers.platform && !modifiers.control
    } else {
        modifiers.control && !modifiers.platform
    };
    if !primary || modifiers.alt || modifiers.function {
        return None;
    }
    match (key.key.as_str(), modifiers.shift) {
        ("+" | "=" | "add", _) => Some(Change::Increase),
        ("-" | "subtract", false) => Some(Change::Decrease),
        ("0", false) => Some(Change::Reset),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Keystroke, Modifiers};

    #[test]
    fn zoom_leaves_shifted_minus_and_other_terminal_input_unclaimed() {
        let primary = Modifiers {
            control: !cfg!(target_os = "macos"),
            platform: cfg!(target_os = "macos"),
            ..Modifiers::default()
        };
        let key = |name: &str, modifiers| Keystroke {
            key: name.into(),
            modifiers,
            key_char: None,
        };
        assert!(terminal_change(&key("_", primary)).is_none());
        let shifted = Modifiers {
            shift: true,
            ..primary
        };
        assert!(terminal_change(&key("-", shifted)).is_none());
        assert!(matches!(
            terminal_change(&key("+", shifted)),
            Some(Change::Increase)
        ));
        let alt = Modifiers {
            alt: true,
            ..primary
        };
        assert!(terminal_change(&key("-", alt)).is_none());
    }

    #[test]
    fn restores_app_and_terminal_sizes_and_resets_them_independently() -> Result<()> {
        let state = tempfile::tempdir()?;
        let mut appearance = Appearance::load(state.path());
        appearance.save(Scope::App, 120)?;
        appearance.save(Scope::Terminal, 20)?;

        let mut reopened = Appearance::load(state.path());
        assert_eq!(reopened.value(Scope::App), 120);
        assert_eq!(reopened.value(Scope::Terminal), 20);
        assert_eq!(reopened.terminal_size(), px(24.));

        let default = reopened.target(Scope::Terminal, Change::Reset);
        reopened.save(Scope::Terminal, default)?;
        assert_eq!(reopened.value(Scope::App), 120);
        assert_eq!(reopened.terminal_size(), px(18.));
        Ok(())
    }

    #[test]
    fn persists_theme_choice_and_defaults_legacy_files_to_neutral_obsidian() -> Result<()> {
        let state = tempfile::tempdir()?;
        let mut appearance = Appearance::load(state.path());
        assert_eq!(appearance.theme(), UiTheme::NeutralObsidian);

        appearance.set_theme(UiTheme::WarmGraphite)?;
        let reopened = Appearance::load(state.path());
        assert_eq!(reopened.theme(), UiTheme::WarmGraphite);
        assert_eq!(reopened.palette().terminal_bg, 0x141312);

        std::fs::write(
            state.path().join("desktop-preferences/appearance.json"),
            r#"{"app_percent":110,"terminal_px":16}"#,
        )?;
        let legacy = Appearance::load(state.path());
        assert_eq!(legacy.theme(), UiTheme::NeutralObsidian);
        assert_eq!(legacy.value(Scope::App), 110);
        Ok(())
    }
}
