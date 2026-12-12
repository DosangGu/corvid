use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Result, ensure};
use gpui::{App, Global, Pixels, PromptLevel, SharedString, TextSystem, Window, font, px};

use super::preferences::{Preferences, PreferencesStore};

pub const DEFAULT_FONT_SIZE: u16 = 15;
pub const FONT_SIZE: Pixels = px(DEFAULT_FONT_SIZE as f32);
pub const DEFAULT_FONT: &str = if cfg!(target_os = "macos") {
    "Menlo"
} else if cfg!(windows) {
    "Consolas"
} else {
    "DejaVu Sans Mono"
};

pub struct TerminalFonts {
    store: PreferencesStore,
    available: Vec<SharedString>,
    default: SharedString,
    selected: Option<SharedString>,
    allow_clipboard_write: Arc<AtomicBool>,
    write_lock: Arc<Mutex<()>>,
    font_generation: u64,
    clipboard_generation: u64,
}

impl Global for TerminalFonts {}

impl TerminalFonts {
    pub fn load(state: &Path, text: &TextSystem) -> Self {
        let store = PreferencesStore::new(state);
        let available: Vec<SharedString> = text
            .all_font_names()
            .into_iter()
            .filter(|family| !family.starts_with('.') && is_monospaced(text, family))
            .map(SharedString::from)
            .collect();
        let default = available
            .iter()
            .find(|family| family.as_str() == DEFAULT_FONT)
            .or_else(|| available.first())
            .cloned()
            .unwrap_or_else(|| DEFAULT_FONT.into());
        let preference = store.load().unwrap_or_else(|error| {
            eprintln!("Could not read the Desktop terminal font preference: {error:#}");
            Preferences {
                font_family: None,
                allow_clipboard_write: false,
            }
        });
        let selected = available
            .iter()
            .find(|family| Some(family.as_str()) == preference.font_family.as_deref())
            .cloned();

        Self {
            store,
            available,
            default,
            selected,
            allow_clipboard_write: Arc::new(AtomicBool::new(preference.allow_clipboard_write)),
            write_lock: Arc::new(Mutex::new(())),
            font_generation: 0,
            clipboard_generation: 0,
        }
    }

    pub fn current(&self) -> &SharedString {
        self.selected.as_ref().unwrap_or(&self.default)
    }

    pub fn default_family(&self) -> &SharedString {
        &self.default
    }

    pub fn selected(&self) -> Option<&SharedString> {
        self.selected.as_ref()
    }

    pub fn available(&self) -> &[SharedString] {
        &self.available
    }

    #[allow(dead_code)]
    pub fn select(&mut self, family: Option<SharedString>) -> Result<()> {
        if self.selected == family {
            return Ok(());
        }
        ensure!(
            family
                .as_ref()
                .is_none_or(|name| self.available.contains(name)),
            "The selected terminal font is unavailable."
        );
        let font_family = family.as_ref().map(ToString::to_string);
        self.store.update(|preferences| {
            preferences.font_family = font_family;
        })?;
        self.selected = family;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn allows_clipboard_write(&self) -> bool {
        let allowed = self.store.allows_clipboard_write();
        self.allow_clipboard_write.store(allowed, Ordering::Release);
        allowed
    }

    #[allow(dead_code)]
    pub fn set_clipboard_write(&mut self, allowed: bool) -> Result<()> {
        self.store.update(|preferences| {
            preferences.allow_clipboard_write = allowed;
        })?;
        self.allow_clipboard_write.store(allowed, Ordering::Release);
        Ok(())
    }

    #[allow(dead_code)]
    pub(crate) fn allows_clipboard_write_cached(&self) -> bool {
        self.allow_clipboard_write.load(Ordering::Acquire)
    }

    #[allow(dead_code)]
    pub(crate) fn store(&self) -> PreferencesStore {
        self.store.clone()
    }

    #[allow(dead_code)]
    pub(crate) fn sync_clipboard_write_cache(&self, allowed: bool) {
        self.allow_clipboard_write.store(allowed, Ordering::Release);
    }

    #[allow(dead_code)]
    pub(crate) fn apply_clipboard_write_local(&mut self, allowed: bool) -> bool {
        self.allow_clipboard_write.swap(allowed, Ordering::AcqRel)
    }

    #[allow(dead_code)]
    pub(crate) fn apply_font_local(
        &mut self,
        family: Option<SharedString>,
    ) -> Result<Option<SharedString>> {
        ensure!(
            family
                .as_ref()
                .is_none_or(|name| self.available.contains(name)),
            "The selected terminal font is unavailable."
        );
        Ok(std::mem::replace(&mut self.selected, family))
    }

    #[allow(dead_code)]
    pub(crate) fn set_font_async(family: Option<SharedString>, window: &mut Window, cx: &mut App) {
        let font_family = family.as_ref().map(ToString::to_string);
        let (prev, store, write_lock, generation) = {
            let fonts = cx.global_mut::<Self>();
            match fonts.apply_font_local(family) {
                Ok(prev) => {
                    fonts.font_generation = fonts.font_generation.wrapping_add(1);
                    (
                        prev,
                        fonts.store(),
                        Arc::clone(&fonts.write_lock),
                        fonts.font_generation,
                    )
                }
                Err(error) => {
                    drop(window.prompt(
                        PromptLevel::Warning,
                        "Could not save the terminal font",
                        Some(&format!("{error:#}")),
                        &["OK"],
                        cx,
                    ));
                    return;
                }
            }
        };
        cx.refresh_windows();
        let window_handle = window.window_handle();
        cx.spawn(async move |cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let _guard = write_lock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    store.update(|preferences| {
                        preferences.font_family = font_family;
                    })
                })
                .await;
            if let Err(error) = res {
                cx.update(|cx| {
                    let fonts = cx.global_mut::<Self>();
                    if fonts.font_generation == generation {
                        let _ = fonts.apply_font_local(prev);
                        cx.refresh_windows();
                    }
                });
                if window_handle
                    .update(cx, |_, window, cx| {
                        drop(window.prompt(
                            PromptLevel::Warning,
                            "Could not save the terminal font",
                            Some(&format!("{error:#}")),
                            &["OK"],
                            cx,
                        ));
                    })
                    .is_err()
                {
                    eprintln!("Could not save the terminal font: {error:#}");
                }
            }
        })
        .detach();
    }

    #[allow(dead_code)]
    pub(crate) fn set_clipboard_write_async(allowed: bool, window: &mut Window, cx: &mut App) {
        let (prev, store, write_lock, generation) = {
            let fonts = cx.global_mut::<Self>();
            let prev = fonts.apply_clipboard_write_local(allowed);
            fonts.clipboard_generation = fonts.clipboard_generation.wrapping_add(1);
            (
                prev,
                fonts.store(),
                Arc::clone(&fonts.write_lock),
                fonts.clipboard_generation,
            )
        };
        cx.refresh_windows();
        let window_handle = window.window_handle();
        cx.spawn(async move |cx| {
            let res = cx
                .background_executor()
                .spawn(async move {
                    let _guard = write_lock
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    store.update(|preferences| {
                        preferences.allow_clipboard_write = allowed;
                    })
                })
                .await;
            if let Err(error) = res {
                cx.update(|cx| {
                    let fonts = cx.global_mut::<Self>();
                    if fonts.clipboard_generation == generation {
                        fonts.apply_clipboard_write_local(prev);
                        cx.refresh_windows();
                    }
                });
                if window_handle
                    .update(cx, |_, window, cx| {
                        drop(window.prompt(
                            PromptLevel::Warning,
                            "Could not save the clipboard setting",
                            Some(&format!("{error:#}")),
                            &["OK"],
                            cx,
                        ));
                    })
                    .is_err()
                {
                    eprintln!("Could not save the clipboard setting: {error:#}");
                }
            }
        })
        .detach();
    }
}

fn is_monospaced(text: &TextSystem, family: &str) -> bool {
    let id = text.resolve_font(&font(family.to_owned()));
    let Ok(reference) = text.advance(id, FONT_SIZE, 'M') else {
        return false;
    };
    reference.width > px(0.)
        && (' '..='~').all(|ch| {
            text.advance(id, FONT_SIZE, ch)
                .is_ok_and(|advance| (advance.width - reference.width).abs() < px(0.01))
        })
}

#[cfg(test)]
mod tests {
    #[test]
    fn saves_font_choice_and_restores_default() -> anyhow::Result<()> {
        use super::*;

        let temporary = tempfile::tempdir()?;
        let path = temporary.path().join("desktop-preferences");
        let store = PreferencesStore::from_dir(path);
        let mut fonts = TerminalFonts {
            store: store.clone(),
            available: vec!["Other Mono".into()],
            default: DEFAULT_FONT.into(),
            selected: None,
            allow_clipboard_write: Arc::new(AtomicBool::new(true)),
            write_lock: Arc::new(Mutex::new(())),
            font_generation: 0,
            clipboard_generation: 0,
        };
        assert!(fonts.select(Some("Unavailable".into())).is_err());
        assert_eq!(fonts.current().as_str(), DEFAULT_FONT);

        assert!(store.load()?.allow_clipboard_write);
        fonts.set_clipboard_write(false)?;

        fonts.select(Some("Other Mono".into()))?;
        assert_eq!(fonts.current().as_str(), "Other Mono");
        assert_eq!(store.load()?.font_family.as_deref(), Some("Other Mono"));

        fonts.select(None)?;
        assert_eq!(fonts.current().as_str(), DEFAULT_FONT);
        let saved = store.load()?;
        assert!(saved.font_family.is_none());
        assert!(!saved.allow_clipboard_write);
        fonts.set_clipboard_write(true)?;
        assert!(store.load()?.allow_clipboard_write);
        Ok(())
    }

    #[test]
    fn separate_instances_merge_fields_and_observe_revoked_clipboard_permission()
    -> anyhow::Result<()> {
        use super::*;

        let temporary = tempfile::tempdir()?;
        let store = PreferencesStore::new(temporary.path());
        let mut process_a = TerminalFonts {
            store: store.clone(),
            available: vec!["Other Mono".into()],
            default: DEFAULT_FONT.into(),
            selected: None,
            allow_clipboard_write: Arc::new(AtomicBool::new(true)),
            write_lock: Arc::new(Mutex::new(())),
            font_generation: 0,
            clipboard_generation: 0,
        };
        let mut process_b = TerminalFonts {
            store: store.clone(),
            available: vec!["Other Mono".into()],
            default: DEFAULT_FONT.into(),
            selected: None,
            allow_clipboard_write: Arc::new(AtomicBool::new(true)),
            write_lock: Arc::new(Mutex::new(())),
            font_generation: 0,
            clipboard_generation: 0,
        };

        process_a.set_clipboard_write(false)?;
        assert!(!process_b.allows_clipboard_write());

        process_b.select(Some("Other Mono".into()))?;
        let saved = store.load()?;
        assert_eq!(saved.font_family.as_deref(), Some("Other Mono"));
        assert!(!saved.allow_clipboard_write);

        process_a.set_clipboard_write(true)?;
        assert!(process_b.allows_clipboard_write());
        Ok(())
    }

    #[test]
    fn corrupt_preferences_fail_closed_for_clipboard_writes() -> anyhow::Result<()> {
        use super::*;

        let temporary = tempfile::tempdir()?;
        let prefs_dir = temporary.path().join("desktop-preferences");
        std::fs::create_dir_all(&prefs_dir)?;
        std::fs::write(prefs_dir.join("terminal.json"), b"{not valid json")?;
        let store = PreferencesStore::new(temporary.path());
        assert!(!store.allows_clipboard_write());
        Ok(())
    }
}
