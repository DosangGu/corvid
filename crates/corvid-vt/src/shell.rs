use std::path::Path;

use corvid_core::Viewport;
use portable_pty::{CommandBuilder, PtySize};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::ffi::{OsStr, OsString};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::process::{Command, Stdio};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::sync::OnceLock;

pub fn pty_size(viewport: Viewport, cell_width_px: u32, cell_height_px: u32) -> PtySize {
    let pixel_width = u16::try_from(u32::from(viewport.cols.get()).saturating_mul(cell_width_px))
        .unwrap_or(u16::MAX);
    let pixel_height = u16::try_from(u32::from(viewport.rows.get()).saturating_mul(cell_height_px))
        .unwrap_or(u16::MAX);
    PtySize {
        rows: viewport.rows.get(),
        cols: viewport.cols.get(),
        pixel_width,
        pixel_height,
    }
}

/// Build the default interactive local shell command with UTF-8 locale and terminal env.
pub fn default_shell_command(directory: Option<&Path>) -> CommandBuilder {
    #[cfg(windows)]
    let mut command = {
        let shell = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_owned());
        CommandBuilder::new(shell)
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut cmd = CommandBuilder::new_default_prog();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        configure_shell(&mut cmd);
        cmd
    };
    if let Some(dir) = directory
        && dir.is_dir()
    {
        command.cwd(dir);
    }
    command.env_remove(crate::PROGRAM_RESUME_TOKEN_ENV);
    command.env("TERM", "xterm-256color");
    command.env("COLORTERM", "truecolor");
    command.env("TERM_PROGRAM", "ghostty");
    command.env("TERM_PROGRAM_VERSION", crate::GHOSTTY_COMPAT_VERSION);
    command
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
const UTF8_LOCALES: &[&str] = &["C.UTF-8", "C.utf8", "en_US.UTF-8", "UTF-8"];

#[cfg(any(target_os = "linux", target_os = "macos"))]
enum ShellLocale {
    Inherited,
    UseCharacterLocale,
    SetCharacterLocale(OsString),
}

/// Align the default interactive shell's character encoding with the UTF-8 PTY.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn configure_shell(command: &mut CommandBuilder) {
    // Default shells inherit the same locale settings from the host process.
    static SHELL_LOCALE: OnceLock<ShellLocale> = OnceLock::new();
    SHELL_LOCALE
        .get_or_init(|| ShellLocale::detect(command))
        .apply(command);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl ShellLocale {
    fn detect(command: &CommandBuilder) -> Self {
        let all = nonempty_env(command, "LC_ALL");
        let lang = nonempty_env(command, "LANG");
        let ctype = nonempty_env(command, "LC_CTYPE").or(lang);
        if all.or(ctype).is_some_and(is_utf8) {
            return Self::Inherited;
        }

        // A forwarded LC_ALL=C can mask a usable LC_CTYPE or LANG.
        if all.is_some() && ctype.is_some_and(is_utf8) {
            return Self::UseCharacterLocale;
        }

        let fallback = lang.filter(|locale| is_utf8(locale)).or_else(|| {
            UTF8_LOCALES
                .iter()
                .map(OsStr::new)
                .find(|locale| is_utf8(locale))
        });
        fallback.map_or(Self::Inherited, |locale| {
            Self::SetCharacterLocale(locale.to_owned())
        })
    }

    fn apply(&self, command: &mut CommandBuilder) {
        match self {
            Self::Inherited => {}
            Self::UseCharacterLocale => command.env_remove("LC_ALL"),
            Self::SetCharacterLocale(locale) => {
                command.env_remove("LC_ALL");
                command.env("LC_CTYPE", locale);
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn nonempty_env<'a>(command: &'a CommandBuilder, name: &str) -> Option<&'a OsStr> {
    command.get_env(name).filter(|value| !value.is_empty())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn is_utf8(locale: &OsStr) -> bool {
    // A static Linux binary can use a different libc from the host shell.
    Command::new("locale")
        .arg("charmap")
        .env_remove("LC_ALL")
        .env("LC_CTYPE", locale)
        .env("LANG", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|output| {
            output.status.success() && output.stdout.trim_ascii().eq_ignore_ascii_case(b"UTF-8")
        })
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;

    fn command() -> CommandBuilder {
        let mut command = CommandBuilder::new_default_prog();
        command.env_clear();
        command
    }

    fn configure(command: &mut CommandBuilder) {
        ShellLocale::detect(command).apply(command);
    }

    fn utf8_locale() -> &'static OsStr {
        UTF8_LOCALES
            .iter()
            .map(OsStr::new)
            .find(|locale| is_utf8(locale))
            .expect("a UTF-8 locale is installed")
    }

    #[test]
    fn preserves_the_effective_utf8_locale() {
        let mut command = command();
        let locale = utf8_locale();
        command.env("LC_ALL", locale);
        command.env("LC_CTYPE", "C");
        configure(&mut command);
        assert_eq!(command.get_env("LC_ALL"), Some(locale));
        assert_eq!(command.get_env("LC_CTYPE"), Some(OsStr::new("C")));
    }

    #[test]
    fn removes_a_c_locale_override_masking_utf8() {
        let mut command = command();
        let locale = utf8_locale();
        command.env("LANG", locale);
        command.env("LC_ALL", "C");
        configure(&mut command);
        assert_eq!(command.get_env("LC_ALL"), None);
        assert_eq!(command.get_env("LANG"), Some(locale));
        assert_eq!(command.get_env("LC_CTYPE"), None);
    }

    #[test]
    fn supplies_utf8_character_handling_to_ascii_default_shells() {
        for locale in [None, Some(""), Some("C"), Some("POSIX")] {
            let mut command = command();
            command.env("LC_TIME", "C");
            if let Some(locale) = locale {
                command.env("LC_ALL", locale);
            }
            configure(&mut command);
            assert_eq!(command.get_env("LC_ALL"), None);
            assert!(command.get_env("LC_CTYPE").is_some_and(is_utf8));
            assert_eq!(command.get_env("LC_TIME"), Some(OsStr::new("C")));
        }
    }

    #[test]
    fn default_shell_command_uses_login_shell_and_term_env() {
        let cmd = default_shell_command(None);
        assert!(cmd.is_default_prog());
        assert_eq!(cmd.get_env("TERM"), Some(OsStr::new("xterm-256color")));
        assert_eq!(cmd.get_env("COLORTERM"), Some(OsStr::new("truecolor")));
        assert_eq!(cmd.get_env("TERM_PROGRAM"), Some(OsStr::new("ghostty")));
        assert_eq!(
            cmd.get_env("TERM_PROGRAM_VERSION"),
            Some(OsStr::new(crate::GHOSTTY_COMPAT_VERSION))
        );
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use std::ffi::OsStr;

    use super::*;

    #[test]
    fn default_shell_command_uses_comspec_cwd_and_terminal_env() {
        let dir = std::env::temp_dir();
        let cmd = default_shell_command(Some(&dir));
        let expected_shell = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_owned());
        assert_eq!(cmd.get_argv()[0], OsStr::new(&expected_shell));
        assert_eq!(cmd.get_cwd().map(|s| s.as_os_str()), Some(dir.as_os_str()));
        assert_eq!(cmd.get_env(crate::PROGRAM_RESUME_TOKEN_ENV), None);
        assert_eq!(cmd.get_env("TERM"), Some(OsStr::new("xterm-256color")));
        assert_eq!(cmd.get_env("COLORTERM"), Some(OsStr::new("truecolor")));
        assert_eq!(cmd.get_env("TERM_PROGRAM"), Some(OsStr::new("ghostty")));
        assert_eq!(
            cmd.get_env("TERM_PROGRAM_VERSION"),
            Some(OsStr::new(crate::GHOSTTY_COMPAT_VERSION))
        );

        let missing = dir.join("corvid-vt-does-not-exist-909");
        assert_eq!(default_shell_command(None).get_cwd(), None);
        assert_eq!(default_shell_command(Some(&missing)).get_cwd(), None);
    }
}
