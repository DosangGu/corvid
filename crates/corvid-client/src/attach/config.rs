use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::Path;
use std::str::FromStr;

use anyhow::{Context, Result, bail, ensure};
use corvid_protocol::paths::{StateRole, state_directory};
use serde::Deserialize;

const CONFIG_FILE: &str = "tui-config.json";
const MAX_CONFIG_BYTES: u64 = 16 * 1024;
const MAX_PALETTE_KEYS: usize = 8;

pub const ENV_KEYBOARD_PROTOCOL: &str = "CORVID_TUI_KEYBOARD_PROTOCOL";
pub const ENV_LEADER_KEY: &str = "CORVID_TUI_LEADER_KEY";
pub const ENV_PALETTE_KEYS: &str = "CORVID_TUI_PALETTE_KEYS";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyboardProtocolMode {
    #[default]
    Auto,
    Kitty,
    Legacy,
}

impl FromStr for KeyboardProtocolMode {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "kitty" => Ok(Self::Kitty),
            "legacy" => Ok(Self::Legacy),
            other => bail!("invalid keyboard protocol '{other}' (expected auto, kitty, or legacy)"),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

impl Modifiers {
    pub const NONE: Self = Self {
        ctrl: false,
        shift: false,
        alt: false,
    };

    pub const CTRL: Self = Self {
        ctrl: true,
        shift: false,
        alt: false,
    };

    pub const CTRL_SHIFT: Self = Self {
        ctrl: true,
        shift: true,
        alt: false,
    };

    pub const fn any(self) -> bool {
        self.ctrl || self.shift || self.alt
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyCode {
    Char(char),
    Space,
    F(u8),
    Tab,
    Enter,
    Escape,
    Backspace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyBinding {
    pub code: KeyCode,
    pub modifiers: Modifiers,
}

impl KeyBinding {
    pub const DEFAULT_LEADER: Self = Self {
        code: KeyCode::Char(']'),
        modifiers: Modifiers::CTRL,
    };

    pub const DEFAULT_PALETTE: Self = Self {
        code: KeyCode::Char('p'),
        modifiers: Modifiers::CTRL_SHIFT,
    };

    pub fn parse(spec: &str) -> Result<Self> {
        let trimmed = spec.trim();
        ensure!(!trimmed.is_empty(), "keybinding cannot be empty");

        let mut modifiers = Modifiers::NONE;
        let mut key_token = None;
        for part in trimmed.split('+') {
            let token = part.trim();
            ensure!(
                !token.is_empty(),
                "invalid keybinding '{trimmed}': empty segment"
            );
            match token.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => modifiers.ctrl = true,
                "shift" => modifiers.shift = true,
                "alt" | "meta" | "opt" | "option" => modifiers.alt = true,
                _ => {
                    ensure!(
                        key_token.is_none(),
                        "invalid keybinding '{trimmed}': multiple key names"
                    );
                    key_token = Some(token);
                }
            }
        }

        let token =
            key_token.with_context(|| format!("invalid keybinding '{trimmed}': missing key"))?;
        let code = parse_key_code(token, trimmed)?;
        if !matches!(code, KeyCode::F(_)) {
            ensure!(
                modifiers.ctrl || modifiers.alt,
                "keybinding '{trimmed}' must include ctrl or alt (or be F1-F12)"
            );
        }
        Ok(Self { code, modifiers })
    }

    pub fn display_label(&self) -> String {
        let mut parts = Vec::with_capacity(4);
        if self.modifiers.ctrl {
            parts.push("Ctrl".to_owned());
        }
        if self.modifiers.shift {
            parts.push("Shift".to_owned());
        }
        if self.modifiers.alt {
            parts.push("Alt".to_owned());
        }
        let key = match self.code {
            KeyCode::Char(ch) if ch.is_ascii_alphabetic() => ch.to_ascii_uppercase().to_string(),
            KeyCode::Char(ch) => ch.to_string(),
            KeyCode::Space => "Space".to_owned(),
            KeyCode::F(n) => format!("F{n}"),
            KeyCode::Tab => "Tab".to_owned(),
            KeyCode::Enter => "Enter".to_owned(),
            KeyCode::Escape => "Esc".to_owned(),
            KeyCode::Backspace => "Backspace".to_owned(),
        };
        parts.push(key);
        parts.join("+")
    }

    pub fn requires_enhanced_keyboard(&self) -> bool {
        match self.code {
            KeyCode::F(_) => false,
            KeyCode::Char(_) => self.modifiers.ctrl && self.modifiers.shift,
            KeyCode::Space => self.modifiers.shift,
            KeyCode::Tab | KeyCode::Enter | KeyCode::Escape | KeyCode::Backspace => {
                self.modifiers.ctrl || self.modifiers.shift
            }
        }
    }

    pub fn legacy_bytes(&self) -> Option<Vec<u8>> {
        if self.requires_enhanced_keyboard() {
            return None;
        }
        let mut out = Vec::with_capacity(6);
        if self.modifiers.alt {
            out.push(0x1b);
        }
        match self.code {
            KeyCode::F(n) => {
                if self.modifiers.ctrl || self.modifiers.shift || self.modifiers.alt {
                    return None;
                }
                let seq = function_key_primary_seq(n)?;
                out.extend_from_slice(seq);
            }
            KeyCode::Space if self.modifiers.ctrl => out.push(0x00),
            KeyCode::Space => out.push(b' '),
            KeyCode::Tab => out.push(b'\t'),
            KeyCode::Enter => out.push(b'\r'),
            KeyCode::Escape => out.push(0x1b),
            KeyCode::Backspace => out.push(0x7f),
            KeyCode::Char(ch) if self.modifiers.ctrl => {
                let ctrl = ctrl_byte(ch)?;
                out.push(ctrl);
            }
            KeyCode::Char(ch) => {
                let mut buf = [0u8; 4];
                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            }
        }
        Some(out)
    }

    pub fn matches_legacy_bytes(&self, bytes: &[u8]) -> bool {
        if self.requires_enhanced_keyboard() {
            return false;
        }
        if let KeyCode::F(n) = self.code
            && !self.modifiers.any()
        {
            return match n {
                1 => matches!(bytes, b"\x1bOP" | b"\x1b[11~"),
                2 => matches!(bytes, b"\x1bOQ" | b"\x1b[12~"),
                3 => matches!(bytes, b"\x1bOR" | b"\x1b[13~"),
                4 => matches!(bytes, b"\x1bOS" | b"\x1b[14~"),
                _ => self.legacy_bytes().as_deref() == Some(bytes),
            };
        }
        self.legacy_bytes().as_deref() == Some(bytes)
    }
}

impl FromStr for KeyBinding {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        Self::parse(value)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TuiKeybindingOverrides {
    pub keyboard_protocol: Option<KeyboardProtocolMode>,
    pub leader_key: Option<KeyBinding>,
    pub palette_keys: Option<Vec<KeyBinding>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TuiKeybindings {
    pub keyboard_protocol: KeyboardProtocolMode,
    pub leader_key: KeyBinding,
    pub palette_keys: Vec<KeyBinding>,
}

impl Default for TuiKeybindings {
    fn default() -> Self {
        Self {
            keyboard_protocol: KeyboardProtocolMode::Auto,
            leader_key: KeyBinding::DEFAULT_LEADER,
            palette_keys: vec![KeyBinding::DEFAULT_PALETTE],
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTuiConfig {
    keyboard_protocol: Option<KeyboardProtocolMode>,
    leader_key: Option<String>,
    palette_keys: Option<Vec<String>>,
}

#[derive(Default)]
pub(crate) struct EnvOverrides {
    pub(crate) keyboard_protocol: Option<String>,
    pub(crate) leader_key: Option<String>,
    pub(crate) palette_keys: Option<String>,
}

impl EnvOverrides {
    fn from_system() -> Self {
        Self {
            keyboard_protocol: std::env::var(ENV_KEYBOARD_PROTOCOL).ok(),
            leader_key: std::env::var(ENV_LEADER_KEY).ok(),
            palette_keys: std::env::var(ENV_PALETTE_KEYS).ok(),
        }
    }
}

pub fn parse_palette_keys_spec(spec: &str) -> Result<Vec<KeyBinding>> {
    let trimmed = spec.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        return Ok(Vec::new());
    }
    let mut keys = Vec::new();
    for entry in trimmed.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        keys.push(KeyBinding::parse(entry)?);
    }
    ensure!(
        keys.len() <= MAX_PALETTE_KEYS,
        "at most {MAX_PALETTE_KEYS} palette keys are supported"
    );
    Ok(keys)
}

pub fn parse_palette_key_args(args: &[String]) -> Result<Vec<KeyBinding>> {
    if args.len() == 1 && args[0].trim().eq_ignore_ascii_case("none") {
        return Ok(Vec::new());
    }
    let mut keys = Vec::with_capacity(args.len());
    for arg in args {
        ensure!(
            !arg.trim().eq_ignore_ascii_case("none"),
            "'none' cannot be combined with other --palette-key entries"
        );
        keys.push(KeyBinding::parse(arg)?);
    }
    ensure!(
        keys.len() <= MAX_PALETTE_KEYS,
        "at most {MAX_PALETTE_KEYS} palette keys are supported"
    );
    Ok(keys)
}

impl TuiKeybindings {
    pub fn load(overrides: &TuiKeybindingOverrides) -> Result<Self> {
        let file_json = state_directory(StateRole::TuiViews, None)
            .ok()
            .and_then(|dir| read_config_file(&dir.join(CONFIG_FILE)));
        let env = EnvOverrides::from_system();
        Self::resolve(file_json.as_deref(), &env, overrides)
    }

    pub(crate) fn resolve(
        file_json: Option<&str>,
        env: &EnvOverrides,
        overrides: &TuiKeybindingOverrides,
    ) -> Result<Self> {
        let mut config = Self::default();

        if let Some(raw_json) = file_json {
            match parse_config_json(raw_json) {
                Ok(parsed) => {
                    if let Some(mode) = parsed.keyboard_protocol {
                        config.keyboard_protocol = mode;
                    }
                    if let Some(leader) = parsed.leader_key {
                        config.leader_key = leader;
                    }
                    if let Some(palette) = parsed.palette_keys {
                        config.palette_keys = palette;
                    }
                }
                Err(error) => {
                    eprintln!("corvid: ignoring invalid {CONFIG_FILE}: {error}");
                }
            }
        }

        if let Some(raw_mode) = env
            .keyboard_protocol
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            config.keyboard_protocol = raw_mode
                .parse()
                .with_context(|| format!("invalid {ENV_KEYBOARD_PROTOCOL}"))?;
        }
        if let Some(raw_leader) = env.leader_key.as_deref().filter(|s| !s.trim().is_empty()) {
            config.leader_key = KeyBinding::parse(raw_leader)
                .with_context(|| format!("invalid {ENV_LEADER_KEY}"))?;
        }
        if let Some(raw_palette) = env.palette_keys.as_deref().filter(|s| !s.trim().is_empty()) {
            config.palette_keys = parse_palette_keys_spec(raw_palette)
                .with_context(|| format!("invalid {ENV_PALETTE_KEYS}"))?;
        }

        if let Some(mode) = overrides.keyboard_protocol {
            config.keyboard_protocol = mode;
        }
        if let Some(leader) = overrides.leader_key {
            config.leader_key = leader;
        }
        if let Some(palette) = &overrides.palette_keys {
            ensure!(
                palette.len() <= MAX_PALETTE_KEYS,
                "at most {MAX_PALETTE_KEYS} palette keys are supported"
            );
            config.palette_keys.clone_from(palette);
        }

        Ok(config)
    }

    pub fn is_default_leader(&self) -> bool {
        self.leader_key == KeyBinding::DEFAULT_LEADER
    }

    pub fn active_palette_hint(&self, enhanced_keyboard: bool) -> Option<String> {
        self.palette_keys
            .iter()
            .find(|key| enhanced_keyboard || !key.requires_enhanced_keyboard())
            .map(KeyBinding::display_label)
    }
}

struct ParsedConfigFile {
    keyboard_protocol: Option<KeyboardProtocolMode>,
    leader_key: Option<KeyBinding>,
    palette_keys: Option<Vec<KeyBinding>>,
}

fn parse_config_json(raw: &str) -> Result<ParsedConfigFile> {
    let parsed: RawTuiConfig = serde_json::from_str(raw)?;
    let leader_key = parsed
        .leader_key
        .as_deref()
        .map(KeyBinding::parse)
        .transpose()?;
    let palette_keys = parsed
        .palette_keys
        .map(|list| {
            ensure!(
                list.len() <= MAX_PALETTE_KEYS,
                "at most {MAX_PALETTE_KEYS} palette keys are supported"
            );
            list.iter()
                .map(|entry| KeyBinding::parse(entry))
                .collect::<Result<Vec<_>>>()
        })
        .transpose()?;
    Ok(ParsedConfigFile {
        keyboard_protocol: parsed.keyboard_protocol,
        leader_key,
        palette_keys,
    })
}

fn read_config_file(path: &Path) -> Option<String> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return None,
        Err(error) => {
            eprintln!("corvid: could not read {CONFIG_FILE}: {error}");
            return None;
        }
    };
    let mut bytes = Vec::new();
    if let Err(error) = file.take(MAX_CONFIG_BYTES + 1).read_to_end(&mut bytes) {
        eprintln!("corvid: could not read {CONFIG_FILE}: {error}");
        return None;
    }
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        eprintln!("corvid: ignoring {CONFIG_FILE}: file exceeds {MAX_CONFIG_BYTES} bytes");
        return None;
    }
    match String::from_utf8(bytes) {
        Ok(text) => Some(text),
        Err(error) => {
            eprintln!("corvid: ignoring invalid {CONFIG_FILE}: {error}");
            None
        }
    }
}

fn parse_key_code(token: &str, full_spec: &str) -> Result<KeyCode> {
    let lower = token.to_ascii_lowercase();
    match lower.as_str() {
        "space" => return Ok(KeyCode::Space),
        "tab" => return Ok(KeyCode::Tab),
        "enter" | "return" => return Ok(KeyCode::Enter),
        "esc" | "escape" => return Ok(KeyCode::Escape),
        "backspace" | "bs" => return Ok(KeyCode::Backspace),
        _ => {}
    }
    if let Some(rest) = lower.strip_prefix('f')
        && !rest.is_empty()
        && rest.bytes().all(|b| b.is_ascii_digit())
    {
        let num: u8 = rest
            .parse()
            .with_context(|| format!("invalid function key in '{full_spec}'"))?;
        ensure!(
            (1..=12).contains(&num),
            "invalid keybinding '{full_spec}': function keys must be F1-F12"
        );
        return Ok(KeyCode::F(num));
    }
    let mut chars = token.chars();
    let (Some(ch), None) = (chars.next(), chars.next()) else {
        bail!("invalid keybinding '{full_spec}': unknown key '{token}'");
    };
    ensure!(
        ch.is_ascii_graphic(),
        "invalid keybinding '{full_spec}': unsupported key '{token}'"
    );
    Ok(KeyCode::Char(ch.to_ascii_lowercase()))
}

fn function_key_primary_seq(n: u8) -> Option<&'static [u8]> {
    Some(match n {
        1 => b"\x1bOP",
        2 => b"\x1bOQ",
        3 => b"\x1bOR",
        4 => b"\x1bOS",
        5 => b"\x1b[15~",
        6 => b"\x1b[17~",
        7 => b"\x1b[18~",
        8 => b"\x1b[19~",
        9 => b"\x1b[20~",
        10 => b"\x1b[21~",
        11 => b"\x1b[23~",
        12 => b"\x1b[24~",
        _ => return None,
    })
}

pub(crate) fn ctrl_byte(ch: char) -> Option<u8> {
    let lower = ch.to_ascii_lowercase();
    Some(match lower {
        'a'..='z' => (lower as u8) - b'a' + 1,
        '@' | '2' => 0x00,
        '[' | '3' => 0x1b,
        '\\' | '4' => 0x1c,
        ']' | '5' => 0x1d,
        '^' | '6' => 0x1e,
        '_' | '/' | '7' => 0x1f,
        '?' | '8' => 0x7f,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_and_rejects_invalid_keybindings() {
        let palette = KeyBinding::parse("Ctrl+Shift+P").unwrap();
        assert_eq!(palette, KeyBinding::DEFAULT_PALETTE);
        assert_eq!(palette.display_label(), "Ctrl+Shift+P");
        assert!(palette.requires_enhanced_keyboard());
        assert_eq!(palette.legacy_bytes(), None);

        let leader = KeyBinding::parse("ctrl+]").unwrap();
        assert_eq!(leader, KeyBinding::DEFAULT_LEADER);
        assert_eq!(leader.display_label(), "Ctrl+]");
        assert!(!leader.requires_enhanced_keyboard());
        assert_eq!(leader.legacy_bytes(), Some(vec![0x1d]));

        let alt_p = KeyBinding::parse("alt+P").unwrap();
        assert_eq!(alt_p.display_label(), "Alt+P");
        assert!(!alt_p.requires_enhanced_keyboard());
        assert_eq!(alt_p.legacy_bytes(), Some(b"\x1bp".to_vec()));
        assert!(alt_p.matches_legacy_bytes(b"\x1bp"));

        let f1 = KeyBinding::parse("f1").unwrap();
        assert_eq!(f1.display_label(), "F1");
        assert!(f1.matches_legacy_bytes(b"\x1bOP"));
        assert!(f1.matches_legacy_bytes(b"\x1b[11~"));
        assert!(!f1.matches_legacy_bytes(b"\x1bOQ"));

        let ctrl_space = KeyBinding::parse("ctrl+space").unwrap();
        assert_eq!(ctrl_space.display_label(), "Ctrl+Space");
        assert_eq!(ctrl_space.legacy_bytes(), Some(vec![0x00]));

        for bad in [
            "",
            "p",
            "shift+p",
            "ctrl+",
            "ctrl+a+b",
            "f0",
            "f13",
            "ctrl+unknown",
        ] {
            assert!(
                KeyBinding::parse(bad).is_err(),
                "expected '{bad}' to be rejected"
            );
        }
    }

    #[test]
    fn resolves_config_precedence_and_handles_invalid_json_gracefully() {
        let json = r#"{
            "keyboard_protocol": "legacy",
            "leader_key": "ctrl+b",
            "palette_keys": ["alt+p", "f1"]
        }"#;
        let from_file = TuiKeybindings::resolve(
            Some(json),
            &EnvOverrides::default(),
            &TuiKeybindingOverrides::default(),
        )
        .unwrap();
        assert_eq!(from_file.keyboard_protocol, KeyboardProtocolMode::Legacy);
        assert_eq!(from_file.leader_key.display_label(), "Ctrl+B");
        assert_eq!(from_file.palette_keys.len(), 2);

        let env = EnvOverrides {
            keyboard_protocol: Some("kitty".into()),
            leader_key: Some("ctrl+a".into()),
            palette_keys: Some("ctrl+shift+p, alt+k".into()),
        };
        let from_env =
            TuiKeybindings::resolve(Some(json), &env, &TuiKeybindingOverrides::default()).unwrap();
        assert_eq!(from_env.keyboard_protocol, KeyboardProtocolMode::Kitty);
        assert_eq!(from_env.leader_key.display_label(), "Ctrl+A");
        assert_eq!(from_env.palette_keys.len(), 2);
        assert_eq!(
            from_env.active_palette_hint(true).as_deref(),
            Some("Ctrl+Shift+P")
        );
        assert_eq!(
            from_env.active_palette_hint(false).as_deref(),
            Some("Alt+K")
        );

        let cli = TuiKeybindingOverrides {
            keyboard_protocol: Some(KeyboardProtocolMode::Auto),
            leader_key: Some(KeyBinding::parse("ctrl+g").unwrap()),
            palette_keys: Some(Vec::new()),
        };
        let from_cli = TuiKeybindings::resolve(Some(json), &env, &cli).unwrap();
        assert_eq!(from_cli.keyboard_protocol, KeyboardProtocolMode::Auto);
        assert_eq!(from_cli.leader_key.display_label(), "Ctrl+G");
        assert!(from_cli.palette_keys.is_empty());
        assert_eq!(from_cli.active_palette_hint(true), None);

        // Corrupt JSON falls back cleanly without blocking attach.
        let fallback = TuiKeybindings::resolve(
            Some("{not valid json"),
            &EnvOverrides::default(),
            &TuiKeybindingOverrides::default(),
        )
        .unwrap();
        assert_eq!(fallback, TuiKeybindings::default());

        // "none" disables palette shortcuts via env and CLI.
        assert!(parse_palette_keys_spec("none").unwrap().is_empty());
        assert!(
            parse_palette_key_args(&["none".to_owned()])
                .unwrap()
                .is_empty()
        );
        assert!(parse_palette_key_args(&["none".to_owned(), "alt+p".to_owned()]).is_err());

        // Invalid env override fails loudly with actionable context.
        let bad_env = EnvOverrides {
            keyboard_protocol: Some("bogus".into()),
            ..Default::default()
        };
        assert!(
            TuiKeybindings::resolve(None, &bad_env, &TuiKeybindingOverrides::default()).is_err()
        );
    }
}
