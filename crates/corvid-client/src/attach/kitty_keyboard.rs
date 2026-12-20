use std::time::{Duration, Instant};

use corvid_core::KEY_LEADER;

use super::config::{KeyBinding, KeyCode, Modifiers, TuiKeybindings, ctrl_byte};

pub(crate) const KITTY_DISAMBIGUATE: u32 = 1;
const LEADER_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct KittyKeyEvent {
    pub(crate) codepoint: u32,
    pub(crate) shifted: Option<u32>,
    pub(crate) base: Option<u32>,
    pub(crate) functional: Option<KeyCode>,
    pub(crate) modifiers: Modifiers,
    pub(crate) super_key: bool,
    pub(crate) event_type: u8,
    pub(crate) text: Option<String>,
}

impl KittyKeyEvent {
    pub(crate) fn matches(&self, binding: &KeyBinding) -> bool {
        if self.super_key || self.modifiers != binding.modifiers {
            return false;
        }
        if let Some(functional) = self.functional {
            return functional == binding.code;
        }
        match binding.code {
            KeyCode::Char(expected) => {
                let candidate = self.base.unwrap_or(self.codepoint);
                char_matches(candidate, expected) || char_matches(self.codepoint, expected)
            }
            KeyCode::Space => self.codepoint == 32,
            KeyCode::Tab => self.codepoint == 9,
            KeyCode::Enter => self.codepoint == 13,
            KeyCode::Escape => self.codepoint == 27,
            KeyCode::Backspace => self.codepoint == 127,
            KeyCode::F(_) => false,
        }
    }
}

fn char_matches(codepoint: u32, expected_lower_ascii: char) -> bool {
    char::from_u32(codepoint)
        .is_some_and(|ch| ch.is_ascii() && ch.to_ascii_lowercase() == expected_lower_ascii)
}

pub(crate) fn parse_kitty_key(bytes: &[u8]) -> Option<KittyKeyEvent> {
    let body = bytes.strip_prefix(b"\x1b[")?;
    let (&final_byte, params) = body.split_last()?;
    if params.is_empty() {
        return None;
    }
    let text = std::str::from_utf8(params).ok()?;
    if final_byte == b'u' {
        return parse_csi_u(text);
    }
    parse_functional_csi(text, final_byte)
}

fn parse_csi_u(params: &str) -> Option<KittyKeyEvent> {
    let mut fields = params.split(';');
    let key_field = fields.next()?;
    let mod_field = fields.next();
    let text_field = fields.next();
    if fields.next().is_some() {
        return None;
    }

    let mut key_parts = key_field.split(':');
    let codepoint: u32 = key_parts.next()?.parse().ok()?;
    let shifted = parse_optional_u32(key_parts.next())?;
    let base = parse_optional_u32(key_parts.next())?;
    if key_parts.next().is_some() {
        return None;
    }

    let (modifiers, super_key, event_type) = parse_mod_and_event(mod_field)?;
    let text = match text_field {
        Some(raw) if !raw.is_empty() => {
            let mut decoded = String::new();
            for part in raw.split(':') {
                let cp: u32 = part.parse().ok()?;
                decoded.push(char::from_u32(cp)?);
            }
            Some(decoded)
        }
        _ => None,
    };

    Some(KittyKeyEvent {
        codepoint,
        shifted,
        base,
        functional: None,
        modifiers,
        super_key,
        event_type,
        text,
    })
}

fn parse_functional_csi(params: &str, final_byte: u8) -> Option<KittyKeyEvent> {
    let mut fields = params.split(';');
    let first: u32 = fields.next()?.parse().ok()?;
    let mod_field = fields.next()?;
    if fields.next().is_some() {
        return None;
    }
    let (modifiers, super_key, event_type) = parse_mod_and_event(Some(mod_field))?;
    let functional = match (first, final_byte) {
        (1, b'P') => Some(KeyCode::F(1)),
        (1, b'Q') => Some(KeyCode::F(2)),
        (1, b'R') => Some(KeyCode::F(3)),
        (1, b'S') => Some(KeyCode::F(4)),
        (11, b'~') => Some(KeyCode::F(1)),
        (12, b'~') => Some(KeyCode::F(2)),
        (13, b'~') => Some(KeyCode::F(3)),
        (14, b'~') => Some(KeyCode::F(4)),
        (15, b'~') => Some(KeyCode::F(5)),
        (17, b'~') => Some(KeyCode::F(6)),
        (18, b'~') => Some(KeyCode::F(7)),
        (19, b'~') => Some(KeyCode::F(8)),
        (20, b'~') => Some(KeyCode::F(9)),
        (21, b'~') => Some(KeyCode::F(10)),
        (23, b'~') => Some(KeyCode::F(11)),
        (24, b'~') => Some(KeyCode::F(12)),
        (1, b'A' | b'B' | b'C' | b'D' | b'H' | b'F') => None,
        (2 | 3 | 5 | 6, b'~') => None,
        _ => return None,
    };
    Some(KittyKeyEvent {
        codepoint: 0,
        shifted: None,
        base: None,
        functional,
        modifiers,
        super_key,
        event_type,
        text: None,
    })
}

fn parse_optional_u32(part: Option<&str>) -> Option<Option<u32>> {
    match part {
        None | Some("") => Some(None),
        Some(value) => value.parse().ok().map(Some),
    }
}

fn parse_mod_and_event(field: Option<&str>) -> Option<(Modifiers, bool, u8)> {
    let Some(field) = field else {
        return Some((Modifiers::NONE, false, 1));
    };
    if field.is_empty() {
        return Some((Modifiers::NONE, false, 1));
    }
    let mut parts = field.split(':');
    let mod_str = parts.next()?;
    let mod_raw: u32 = if mod_str.is_empty() {
        1
    } else {
        mod_str.parse().ok()?
    };
    let event_type: u8 = match parts.next() {
        None | Some("") => 1,
        Some(ev) => ev.parse().ok()?,
    };
    if parts.next().is_some() || mod_raw == 0 {
        return None;
    }
    let bits = mod_raw - 1;
    let modifiers = Modifiers {
        shift: (bits & 1) != 0,
        alt: (bits & 2) != 0,
        ctrl: (bits & 4) != 0,
    };
    let super_key = (bits & 8) != 0;
    Some((modifiers, super_key, event_type))
}

pub(crate) fn downgrade_to_legacy(event: &KittyKeyEvent, raw: &[u8]) -> Option<Vec<u8>> {
    if event.event_type == 3 || event.super_key {
        return None;
    }
    let last = *raw.last()?;
    if last != b'u' {
        return Some(strip_event_type_from_csi(raw, event.modifiers));
    }

    let alt = event.modifiers.alt;
    let ctrl = event.modifiers.ctrl;
    let shift = event.modifiers.shift;

    match event.codepoint {
        27 => {
            return Some(if alt {
                b"\x1b\x1b".to_vec()
            } else {
                b"\x1b".to_vec()
            });
        }
        13 => {
            return Some(if alt {
                b"\x1b\r".to_vec()
            } else {
                b"\r".to_vec()
            });
        }
        9 => {
            if shift && !ctrl && !alt {
                return Some(b"\x1b[Z".to_vec());
            }
            return Some(if alt {
                b"\x1b\t".to_vec()
            } else {
                b"\t".to_vec()
            });
        }
        127 => {
            let byte = if ctrl { 0x08 } else { 0x7f };
            return Some(if alt { vec![0x1b, byte] } else { vec![byte] });
        }
        32 if ctrl => {
            return Some(if alt { vec![0x1b, 0x00] } else { vec![0x00] });
        }
        _ => {}
    }

    if ctrl {
        let ch = char::from_u32(event.base.unwrap_or(event.codepoint))
            .or_else(|| char::from_u32(event.codepoint))?;
        let byte = ctrl_byte(ch)?;
        return Some(if alt { vec![0x1b, byte] } else { vec![byte] });
    }

    if alt {
        let cp = if shift {
            event.shifted.unwrap_or(event.codepoint)
        } else {
            event.codepoint
        };
        let mut ch = char::from_u32(cp)?;
        if shift && event.shifted.is_none() && ch.is_ascii_lowercase() {
            ch = ch.to_ascii_uppercase();
        }
        let mut out = vec![0x1b];
        let mut buf = [0u8; 4];
        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
        return Some(out);
    }

    if let Some(text) = event.text.as_ref().filter(|text| !text.is_empty()) {
        return Some(text.as_bytes().to_vec());
    }

    let cp = if shift {
        event.shifted.unwrap_or(event.codepoint)
    } else {
        event.codepoint
    };
    let mut ch = char::from_u32(cp)?;
    if shift && event.shifted.is_none() && ch.is_ascii_lowercase() {
        ch = ch.to_ascii_uppercase();
    }
    let mut buf = [0u8; 4];
    Some(ch.encode_utf8(&mut buf).as_bytes().to_vec())
}

fn strip_event_type_from_csi(raw: &[u8], modifiers: Modifiers) -> Vec<u8> {
    let Some(body) = raw.strip_prefix(b"\x1b[") else {
        return raw.to_vec();
    };
    let Some((&final_byte, params)) = body.split_last() else {
        return raw.to_vec();
    };
    let Ok(text) = std::str::from_utf8(params) else {
        return raw.to_vec();
    };
    let mut fields = text.split(';');
    let (Some(first), Some(mod_field)) = (fields.next(), fields.next()) else {
        return raw.to_vec();
    };
    let mod_clean = mod_field.split(':').next().unwrap_or(mod_field);
    if !modifiers.any() && mod_clean == "1" {
        if first == "1" && matches!(final_byte, b'A' | b'B' | b'C' | b'D' | b'H' | b'F') {
            return vec![0x1b, b'[', final_byte];
        }
        if matches!(first, "2" | "3" | "5" | "6") && final_byte == b'~' {
            return format!("\x1b[{first}~").into_bytes();
        }
        if first == "1" && matches!(final_byte, b'P' | b'Q' | b'R' | b'S') {
            return vec![0x1b, b'O', final_byte];
        }
    }
    format!("\x1b[{first};{mod_clean}{}", char::from(final_byte)).into_bytes()
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TranslatedAction {
    Keys(Vec<u8>),
    TogglePalette,
}

pub(crate) struct KeyTranslator {
    config: TuiKeybindings,
    enhanced_keyboard: bool,
    pending_custom_leader: Option<Instant>,
}

impl KeyTranslator {
    pub(crate) fn new(config: TuiKeybindings, enhanced_keyboard: bool) -> Self {
        Self {
            config,
            enhanced_keyboard,
            pending_custom_leader: None,
        }
    }

    pub(crate) fn translate(
        &mut self,
        bytes: Vec<u8>,
        inner_kitty_flags: u32,
        overlay_active: bool,
    ) -> Vec<TranslatedAction> {
        if self
            .pending_custom_leader
            .is_some_and(|started| started.elapsed() >= LEADER_TIMEOUT)
        {
            self.pending_custom_leader = None;
        }

        let kitty_event = parse_kitty_key(&bytes);
        let is_release = kitty_event.as_ref().is_some_and(|ev| ev.event_type == 3);
        if is_release {
            return if !overlay_active && (inner_kitty_flags & KITTY_DISAMBIGUATE) != 0 {
                vec![TranslatedAction::Keys(bytes)]
            } else {
                Vec::new()
            };
        }

        if self.matches_palette_hotkey(&bytes, kitty_event.as_ref()) {
            self.pending_custom_leader = None;
            return vec![TranslatedAction::TogglePalette];
        }

        if !self.config.is_default_leader() {
            if self.matches_binding(&self.config.leader_key, &bytes, kitty_event.as_ref()) {
                if overlay_active {
                    if self.pending_custom_leader.take().is_some() {
                        let literal = if (inner_kitty_flags & KITTY_DISAMBIGUATE) != 0
                            && kitty_event.is_some()
                        {
                            Some(bytes)
                        } else if let Some(ev) = kitty_event.as_ref() {
                            downgrade_to_legacy(ev, &bytes)
                        } else {
                            Some(bytes)
                        };
                        let mut actions = vec![TranslatedAction::Keys(vec![0x1b])];
                        if let Some(literal) = literal {
                            actions.push(TranslatedAction::Keys(literal));
                        }
                        return actions;
                    }
                } else {
                    self.pending_custom_leader = Some(Instant::now());
                    return vec![TranslatedAction::Keys(vec![KEY_LEADER])];
                }
            } else if !overlay_active
                && self.pending_custom_leader.is_none()
                && is_literal_ctrl_bracket(&bytes, kitty_event.as_ref())
            {
                return vec![
                    TranslatedAction::Keys(vec![KEY_LEADER]),
                    TranslatedAction::Keys(vec![KEY_LEADER]),
                ];
            } else {
                self.pending_custom_leader = None;
            }
        }

        if let Some(ev) = kitty_event.as_ref()
            && (overlay_active || (inner_kitty_flags & KITTY_DISAMBIGUATE) == 0)
        {
            return downgrade_to_legacy(ev, &bytes)
                .map(TranslatedAction::Keys)
                .into_iter()
                .collect();
        }

        vec![TranslatedAction::Keys(bytes)]
    }

    fn matches_palette_hotkey(&self, bytes: &[u8], kitty: Option<&KittyKeyEvent>) -> bool {
        self.config
            .palette_keys
            .iter()
            .any(|binding| self.matches_binding(binding, bytes, kitty))
    }

    fn matches_binding(
        &self,
        binding: &KeyBinding,
        bytes: &[u8],
        kitty: Option<&KittyKeyEvent>,
    ) -> bool {
        if let Some(ev) = kitty
            && (self.enhanced_keyboard || !binding.requires_enhanced_keyboard())
            && ev.matches(binding)
        {
            return true;
        }
        binding.matches_legacy_bytes(bytes)
    }
}

fn is_literal_ctrl_bracket(bytes: &[u8], kitty: Option<&KittyKeyEvent>) -> bool {
    bytes == [KEY_LEADER] || kitty.is_some_and(|ev| ev.matches(&KeyBinding::DEFAULT_LEADER))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_csi_u_variants_including_base_layout_and_functional_keys() {
        for raw in [
            b"\x1b[112;6u".as_slice(),
            b"\x1b[80;6u".as_slice(),
            b"\x1b[112:80;6u".as_slice(),
            b"\x1b[12628::112;6u".as_slice(),
        ] {
            let ev = parse_kitty_key(raw).expect("parse ctrl+shift+p");
            assert!(ev.matches(&KeyBinding::DEFAULT_PALETTE), "raw={raw:?}");
        }

        let release = parse_kitty_key(b"\x1b[112;6:3u").unwrap();
        assert_eq!(release.event_type, 3);

        let f1 = parse_kitty_key(b"\x1b[1;1P").unwrap();
        assert!(f1.matches(&KeyBinding::parse("f1").unwrap()));

        let f5 = parse_kitty_key(b"\x1b[15;1~").unwrap();
        assert!(f5.matches(&KeyBinding::parse("f5").unwrap()));
    }

    #[test]
    fn downgrades_kitty_keys_to_legacy_vt_bytes() {
        let cases: &[(&[u8], Option<&[u8]>)] = &[
            (b"\x1b[27u", Some(b"\x1b")),
            (b"\x1b[13u", Some(b"\r")),
            (b"\x1b[9u", Some(b"\t")),
            (b"\x1b[9;2u", Some(b"\x1b[Z")),
            (b"\x1b[127u", Some(b"\x7f")),
            (b"\x1b[127;5u", Some(b"\x08")),
            (b"\x1b[127;3u", Some(b"\x1b\x7f")),
            (b"\x1b[32;5u", Some(b"\x00")),
            (b"\x1b[99;5u", Some(b"\x03")),
            (b"\x1b[93;5u", Some(b"\x1d")),
            (b"\x1b[112;3u", Some(b"\x1bp")),
            (b"\x1b[1;1A", Some(b"\x1b[A")),
            (b"\x1b[1;5:2A", Some(b"\x1b[1;5A")),
            (b"\x1b[112;6:3u", None),
        ];
        for (raw, expected) in cases {
            let ev = parse_kitty_key(raw).expect("valid kitty sequence");
            assert_eq!(
                downgrade_to_legacy(&ev, raw).as_deref(),
                *expected,
                "raw={raw:?}"
            );
        }
    }

    #[test]
    fn translator_intercepts_palette_and_switches_passthrough_vs_downgrade() {
        let mut translator = KeyTranslator::new(TuiKeybindings::default(), true);

        // Ctrl+Shift+P always triggers TogglePalette when enhanced keyboard is active.
        assert_eq!(
            translator.translate(b"\x1b[112;6u".to_vec(), 0, false),
            vec![TranslatedAction::TogglePalette]
        );
        // Key release is dropped when inner app doesn't speak Kitty keyboard.
        assert!(
            translator
                .translate(b"\x1b[112;6:3u".to_vec(), 0, false)
                .is_empty()
        );
        // Inside plain shell (inner_kitty_flags == 0), Esc is downgraded immediately.
        assert_eq!(
            translator.translate(b"\x1b[27u".to_vec(), 0, false),
            vec![TranslatedAction::Keys(b"\x1b".to_vec())]
        );
        // Inside Neovim (inner_kitty_flags == 1) with no overlay, CSI-u passes through verbatim.
        assert_eq!(
            translator.translate(b"\x1b[27u".to_vec(), 1, false),
            vec![TranslatedAction::Keys(b"\x1b[27u".to_vec())]
        );
        // Inside Neovim WITH TUI overlay open, CSI-u is downgraded for overlay controls.
        assert_eq!(
            translator.translate(b"\x1b[27u".to_vec(), 1, true),
            vec![TranslatedAction::Keys(b"\x1b".to_vec())]
        );
    }

    #[test]
    fn translator_supports_custom_leader_double_press_and_escapes_ctrl_bracket() {
        let config = TuiKeybindings {
            leader_key: KeyBinding::parse("ctrl+b").unwrap(),
            ..TuiKeybindings::default()
        };
        let mut translator = KeyTranslator::new(config, true);

        // First Ctrl+B emits daemon leader byte (0x1d).
        assert_eq!(
            translator.translate(vec![0x02], 0, false),
            vec![TranslatedAction::Keys(vec![KEY_LEADER])]
        );
        // Second Ctrl+B while leader overlay active cancels leader and sends literal Ctrl+B.
        assert_eq!(
            translator.translate(vec![0x02], 0, true),
            vec![
                TranslatedAction::Keys(vec![0x1b]),
                TranslatedAction::Keys(vec![0x02]),
            ]
        );
        // Literal Ctrl+] passes through to app escaped as double 0x1d.
        assert_eq!(
            translator.translate(vec![KEY_LEADER], 0, false),
            vec![
                TranslatedAction::Keys(vec![KEY_LEADER]),
                TranslatedAction::Keys(vec![KEY_LEADER]),
            ]
        );
    }

    #[test]
    fn legacy_mode_disables_enhanced_only_palette_key_but_keeps_alt_and_f1() {
        let config = TuiKeybindings {
            palette_keys: vec![
                KeyBinding::parse("ctrl+shift+p").unwrap(),
                KeyBinding::parse("alt+p").unwrap(),
                KeyBinding::parse("f1").unwrap(),
            ],
            ..TuiKeybindings::default()
        };
        let mut translator = KeyTranslator::new(config, false);

        // Plain Ctrl+P byte (0x10) must NOT trigger Ctrl+Shift+P palette binding.
        assert_eq!(
            translator.translate(vec![0x10], 0, false),
            vec![TranslatedAction::Keys(vec![0x10])]
        );
        // Alt+P and F1 work identically in legacy VT mode.
        assert_eq!(
            translator.translate(b"\x1bp".to_vec(), 0, false),
            vec![TranslatedAction::TogglePalette]
        );
        assert_eq!(
            translator.translate(b"\x1bOP".to_vec(), 0, false),
            vec![TranslatedAction::TogglePalette]
        );
    }
}
