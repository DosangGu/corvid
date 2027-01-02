#[cfg(windows)]
use std::ffi::OsStr;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::ffi::{OsStr, OsString};
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;

use corvid_core::Viewport;
use portable_pty::{CommandBuilder, PtySize};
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

/// Resolve the default interactive Windows shell executable (`pwsh.exe` ->
/// `powershell.exe` -> `COMSPEC` -> `cmd.exe`).
#[cfg(windows)]
pub fn default_windows_shell() -> PathBuf {
    resolve_windows_default_shell(
        std::env::var_os("PATH").as_deref(),
        std::env::var_os("ProgramFiles").as_deref(),
        std::env::var_os("ProgramFiles(x86)").as_deref(),
        std::env::var_os("LOCALAPPDATA").as_deref(),
        std::env::var_os("SystemRoot").as_deref(),
        std::env::var_os("COMSPEC").as_deref(),
    )
}

#[cfg(windows)]
fn resolve_windows_default_shell(
    path_env: Option<&OsStr>,
    program_files: Option<&OsStr>,
    program_files_x86: Option<&OsStr>,
    local_app_data: Option<&OsStr>,
    system_root: Option<&OsStr>,
    comspec: Option<&OsStr>,
) -> PathBuf {
    if let Some(paths) = path_env {
        for dir in std::env::split_paths(paths).filter(|dir| dir.is_absolute()) {
            let candidate = dir.join("pwsh.exe");
            if candidate.is_file() {
                return candidate;
            }
        }
    }

    let install_candidates = [
        (program_files, r"PowerShell\7\pwsh.exe"),
        (program_files_x86, r"PowerShell\7\pwsh.exe"),
        (local_app_data, r"Microsoft\WindowsApps\pwsh.exe"),
        (
            system_root,
            r"System32\WindowsPowerShell\v1.0\powershell.exe",
        ),
    ];
    for (base, relative) in install_candidates {
        if let Some(found) = join_existing_file(base, relative) {
            return found;
        }
    }

    if let Some(comspec_path) = comspec
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.is_file())
    {
        return comspec_path;
    }

    if let Some(found) = join_existing_file(system_root, r"System32\cmd.exe") {
        return found;
    }

    PathBuf::from("cmd.exe")
}

#[cfg(windows)]
fn join_existing_file(base: Option<&OsStr>, relative: &str) -> Option<PathBuf> {
    let base = base.filter(|value| !value.is_empty())?;
    let base_path = Path::new(base);
    if !base_path.is_absolute() {
        return None;
    }
    let candidate = base_path.join(relative);
    candidate.is_file().then_some(candidate)
}

/// Build the default interactive local shell command with UTF-8 locale and terminal env.
pub fn default_shell_command(directory: Option<&Path>) -> CommandBuilder {
    #[cfg(windows)]
    let mut command = CommandBuilder::new(default_windows_shell());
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
    /// Default shells inherit the same locale settings from the host process.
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
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "corvid-vt-shell-{label}-{}-{n}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn touch(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, []).unwrap();
    }

    #[test]
    fn default_shell_command_uses_default_windows_shell_cwd_and_terminal_env() {
        let dir = std::env::temp_dir();
        let cmd = default_shell_command(Some(&dir));
        let expected_shell = default_windows_shell();
        assert_eq!(cmd.get_argv()[0], expected_shell.as_os_str());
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

    #[test]
    fn resolve_windows_default_shell_prefers_pwsh_on_absolute_path_and_skips_invalid_entries() {
        let root = TempDir::new("path-pwsh");
        let dir_with_subdir = root.path().join("dir-entry");
        std::fs::create_dir_all(dir_with_subdir.join("pwsh.exe")).unwrap();
        let pwsh_dir = root.path().join("pwsh-bin");
        let pwsh_path = pwsh_dir.join("pwsh.exe");
        touch(&pwsh_path);

        let pf = root.path().join("ProgramFiles");
        touch(&pf.join(r"PowerShell\7\pwsh.exe"));
        let sys_root = root.path().join("Windows");
        touch(&sys_root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe"));

        let path_env =
            std::env::join_paths([PathBuf::from("relative-bin"), dir_with_subdir, pwsh_dir])
                .unwrap();
        let resolved = resolve_windows_default_shell(
            Some(path_env.as_os_str()),
            Some(pf.as_os_str()),
            None,
            None,
            Some(sys_root.as_os_str()),
            None,
        );
        assert_eq!(resolved, pwsh_path);
    }

    #[test]
    fn resolve_windows_default_shell_falls_back_through_powershell_comspec_and_cmd() {
        let root = TempDir::new("fallbacks");
        let pf = root.path().join("ProgramFiles");
        let pf_x86 = root.path().join("ProgramFilesX86");
        let local_app_data = root.path().join("LocalAppData");
        let sys_root = root.path().join("Windows");
        let comspec = root.path().join(r"custom\altcmd.exe");

        let pf_pwsh = pf.join(r"PowerShell\7\pwsh.exe");
        let pf86_pwsh = pf_x86.join(r"PowerShell\7\pwsh.exe");
        let apps_pwsh = local_app_data.join(r"Microsoft\WindowsApps\pwsh.exe");
        let win_ps = sys_root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
        let win_cmd = sys_root.join(r"System32\cmd.exe");

        touch(&pf_pwsh);
        touch(&pf86_pwsh);
        touch(&apps_pwsh);
        touch(&win_ps);
        touch(&comspec);
        touch(&win_cmd);

        assert_eq!(
            resolve_windows_default_shell(
                None,
                Some(pf.as_os_str()),
                Some(pf_x86.as_os_str()),
                Some(local_app_data.as_os_str()),
                Some(sys_root.as_os_str()),
                Some(comspec.as_os_str()),
            ),
            pf_pwsh
        );

        assert_eq!(
            resolve_windows_default_shell(
                None,
                Some(OsStr::new("relative-pf")),
                Some(pf_x86.as_os_str()),
                Some(local_app_data.as_os_str()),
                Some(sys_root.as_os_str()),
                Some(comspec.as_os_str()),
            ),
            pf86_pwsh
        );

        assert_eq!(
            resolve_windows_default_shell(
                None,
                None,
                None,
                Some(local_app_data.as_os_str()),
                Some(sys_root.as_os_str()),
                Some(comspec.as_os_str()),
            ),
            apps_pwsh
        );

        assert_eq!(
            resolve_windows_default_shell(
                None,
                None,
                None,
                None,
                Some(sys_root.as_os_str()),
                Some(comspec.as_os_str()),
            ),
            win_ps
        );

        let missing_root = root.path().join("NoWindowsHere");
        assert_eq!(
            resolve_windows_default_shell(
                None,
                None,
                None,
                None,
                Some(missing_root.as_os_str()),
                Some(comspec.as_os_str()),
            ),
            comspec
        );

        let cmd_only_root = root.path().join("CmdOnlyWindows");
        let cmd_only_exe = cmd_only_root.join(r"System32\cmd.exe");
        touch(&cmd_only_exe);
        assert_eq!(
            resolve_windows_default_shell(
                None,
                None,
                None,
                None,
                Some(cmd_only_root.as_os_str()),
                Some(OsStr::new("relative-cmd.exe")),
            ),
            cmd_only_exe
        );

        assert_eq!(
            resolve_windows_default_shell(
                None,
                None,
                None,
                None,
                Some(cmd_only_root.as_os_str()),
                Some(OsStr::new("")),
            ),
            cmd_only_exe
        );

        assert_eq!(
            resolve_windows_default_shell(None, None, None, None, None, None),
            PathBuf::from("cmd.exe")
        );
    }
}
