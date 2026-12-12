use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use gpui::{Rgba, Window, rgb, rgba};

const THEME_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const MAX_APPEARANCE_BYTES: u64 = 4096;

pub(super) struct ThemeCache {
    path: PathBuf,
    last_checked: Option<Instant>,
    last_mtime: Option<SystemTime>,
    theme: Option<String>,
}

impl ThemeCache {
    pub(super) fn new(state_dir: &Path) -> Self {
        Self {
            path: state_dir.join("desktop-preferences/appearance.json"),
            last_checked: None,
            last_mtime: None,
            theme: None,
        }
    }

    pub(super) fn theme(&mut self) -> Option<&str> {
        let now = Instant::now();
        if self
            .last_checked
            .is_some_and(|checked| now.duration_since(checked) < THEME_CHECK_INTERVAL)
        {
            return self.theme.as_deref();
        }
        self.refresh_at(now);
        self.theme.as_deref()
    }

    fn refresh_at(&mut self, now: Instant) {
        use std::io::Read;

        self.last_checked = Some(now);
        let Ok(file) = std::fs::File::open(&self.path) else {
            self.last_mtime = None;
            self.theme = None;
            return;
        };
        let Ok(meta) = file.metadata() else {
            self.last_mtime = None;
            self.theme = None;
            return;
        };
        if !meta.is_file() || meta.len() > MAX_APPEARANCE_BYTES {
            return;
        }
        let mtime = meta.modified().ok();
        if mtime.is_some() && mtime == self.last_mtime {
            return;
        }
        self.last_mtime = mtime;
        let mut bytes = Vec::new();
        if file
            .take(MAX_APPEARANCE_BYTES + 1)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.len() > MAX_APPEARANCE_BYTES as usize
        {
            self.theme = None;
            return;
        }
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            self.theme = None;
            return;
        };
        self.theme = value
            .get("theme")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
    }
}

#[derive(Clone, Copy)]
pub(super) struct Colors {
    pub background: Rgba,
    pub panel: Rgba,
    pub bar: Rgba,
    pub empty_card: Rgba,
    pub text: Rgba,
    pub muted: Rgba,
    pub border: Rgba,
    pub accent: Rgba,
    pub hover: Rgba,
    pub selection: Rgba,
    pub selection_hover: Rgba,
    pub scrim: Rgba,
    pub working: Rgba,
    pub attention: Rgba,
    pub response: Rgba,
    pub error: Rgba,
}

impl Colors {
    pub fn for_window(window: &Window, theme_name: Option<&str>) -> Self {
        #[cfg(target_os = "macos")]
        if let Some(
            [
                panel,
                text,
                muted,
                border,
                accent,
                hover,
                selection,
                empty_card,
                dark,
            ],
        ) = crate::shell::macos_colors(window)
        {
            let (working, attention, response, error) = if dark != 0 {
                (0x80bfff, 0xffc469, 0x76dab5, 0xff9a9e)
            } else {
                (0x125ca6, 0x8a4d00, 0x09674c, 0xb22435)
            };
            return Self {
                background: rgba(0),
                panel: rgba(panel),
                bar: rgba(0),
                empty_card: rgba(empty_card),
                text: rgba(text),
                muted: rgba(muted),
                border: rgba(border),
                accent: rgba(accent),
                hover: rgba(hover),
                selection: rgba(selection),
                selection_hover: rgba(selection),
                scrim: rgba(0x00000055),
                working: rgb(working),
                attention: rgb(attention),
                response: rgb(response),
                error: rgb(error),
            };
        }

        let _ = window;
        match theme_name {
            Some("warm-graphite") => Self {
                background: rgb(0x171615),
                panel: rgb(0x1d1b19),
                bar: rgb(0x1d1b19),
                empty_card: rgb(0x141312),
                text: rgb(0xebe7e0),
                muted: rgb(0x948d83),
                border: rgb(0x2e2b27),
                accent: rgb(0xd99b52),
                hover: rgb(0x2a2723),
                selection: rgb(0x2a2723),
                selection_hover: rgb(0x36322d),
                scrim: rgba(0x00000088),
                working: rgb(0x8bb8e8),
                attention: rgb(0xe06c58),
                response: rgb(0x6bc48d),
                error: rgb(0xe06c58),
            },
            Some("corvid-ink") => Self {
                background: rgb(0x111419),
                panel: rgb(0x161920),
                bar: rgb(0x161920),
                empty_card: rgb(0x0e1014),
                text: rgb(0xe6eaf0),
                muted: rgb(0x8892a2),
                border: rgb(0x262c37),
                accent: rgb(0x7aa2d4),
                hover: rgb(0x212632),
                selection: rgb(0x212632),
                selection_hover: rgb(0x2a3140),
                scrim: rgba(0x00000088),
                working: rgb(0x7aa2d4),
                attention: rgb(0xe2a856),
                response: rgb(0x6bc48d),
                error: rgb(0xe5737d),
            },
            _ => Self {
                background: rgb(0x111113),
                panel: rgb(0x18181b),
                bar: rgb(0x18181b),
                empty_card: rgb(0x141416),
                text: rgb(0xededf0),
                muted: rgb(0x8b8b95),
                border: rgb(0x27272c),
                accent: rgb(0xe4e4e7),
                hover: rgb(0x222226),
                selection: rgb(0x2a2a30),
                selection_hover: rgb(0x34343c),
                scrim: rgba(0x00000088),
                working: rgb(0x8bb8e8),
                attention: rgb(0xe5a93c),
                response: rgb(0x6bc48d),
                error: rgb(0xe5737d),
            },
        }
    }

    pub fn status(self, color: corvid_agent_deck_ui::deck_core::status::StatusColor) -> Rgba {
        match color {
            corvid_agent_deck_ui::deck_core::status::StatusColor::Muted => self.muted,
            corvid_agent_deck_ui::deck_core::status::StatusColor::Working => self.working,
            corvid_agent_deck_ui::deck_core::status::StatusColor::Attention => self.attention,
            corvid_agent_deck_ui::deck_core::status::StatusColor::Response => self.response,
            corvid_agent_deck_ui::deck_core::status::StatusColor::Error => self.error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ThemeCache;

    #[test]
    fn theme_cache_reads_custom_state_dir_and_rejects_oversized_files() -> anyhow::Result<()> {
        let temp = tempfile::tempdir()?;
        let prefs = temp.path().join("desktop-preferences");
        std::fs::create_dir_all(&prefs)?;
        let path = prefs.join("appearance.json");
        std::fs::write(&path, r#"{"theme":"corvid-ink"}"#)?;

        let mut cache = ThemeCache::new(temp.path());
        assert_eq!(cache.theme(), Some("corvid-ink"));

        // Overwriting with an oversized file should not be read.
        let big = format!(
            r#"{{"theme":"warm-graphite","pad":"{}"}}"#,
            "a".repeat(5000)
        );
        std::fs::write(&path, big)?;
        cache.last_checked = None;
        assert_eq!(cache.theme(), Some("corvid-ink"));
        Ok(())
    }
}
