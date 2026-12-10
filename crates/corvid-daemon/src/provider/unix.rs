use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use corvid_core::agent::Provider;

const INTERACTIVE_ENV_TIMEOUT: Duration = Duration::from_millis(2000);
const LOGIN_ENV_TIMEOUT: Duration = Duration::from_millis(500);
const PROBE_OUTPUT_LIMIT: usize = 128 * 1024;
const LOGIN_PATH_LIMIT: usize = 16 * 1024;
const ENV_MARKER_START: &str = "__CORVID_ENV_START__";
const ENV_MARKER_END: &str = "__CORVID_ENV_END__";
const ENV_MARKER_NUL_START: &str = "__CORVID_ENV_NUL_START__";
const ENV_MARKER_NUL_END: &str = "__CORVID_ENV_NUL_END__";
const ENV_PROBE_SCRIPT_POSIX: &str = "printf '\\n__CORVID_ENV_NUL_START__\\n'; env -0 2>/dev/null || { printf '\\n__CORVID_ENV_START__\\n'; env; printf '\\n__CORVID_ENV_END__\\n'; }; printf '\\n__CORVID_ENV_NUL_END__\\n'";
const ENV_PROBE_SCRIPT_FISH: &str = "printf '\\n__CORVID_ENV_NUL_START__\\n'; env -0 2>/dev/null; or begin; printf '\\n__CORVID_ENV_START__\\n'; env; printf '\\n__CORVID_ENV_END__\\n'; end; printf '\\n__CORVID_ENV_NUL_END__\\n'";

pub(crate) fn installed_program_by_name(name: &str) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    find_on_path(name)
}

pub(crate) fn installed_program(provider: Provider) -> Option<PathBuf> {
    let name = super::program(provider);
    installed_program_by_name(name)
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let env_path = env::var_os("PATH");
    let home = env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let system_dirs = [
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ];
    find_on_path_with(
        name,
        env_path.as_deref(),
        home.as_deref(),
        &system_dirs,
        || user_shell_env().and_then(|env| env.path.as_deref()),
    )
}

fn find_on_path_with<'a>(
    name: &str,
    env_path: Option<&OsStr>,
    home: Option<&Path>,
    system_dirs: &[PathBuf],
    shell_path: impl FnOnce() -> Option<&'a OsStr>,
) -> Option<PathBuf> {
    let matches_executable = |directory: PathBuf| {
        let path = directory.join(name);
        let metadata = path.metadata().ok()?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
            return None;
        }
        std::path::absolute(path).ok()
    };

    if let Some(paths) = env_path
        && let Some(found) = env::split_paths(paths).find_map(&matches_executable)
    {
        return Some(found);
    }
    if let Some(home) = home {
        let user_dirs = [
            home.join(".local/bin"),
            home.join(".cargo/bin"),
            home.join(".bun/bin"),
        ];
        if let Some(found) = user_dirs.into_iter().find_map(&matches_executable) {
            return Some(found);
        }
    }
    if env_path.is_some_and(|paths| !paths.is_empty()) {
        if let Some(found) = system_dirs.iter().cloned().find_map(&matches_executable) {
            return Some(found);
        }
        if let Some(paths) = shell_path()
            && let Some(found) = env::split_paths(paths).find_map(&matches_executable)
        {
            return Some(found);
        }
    }
    None
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ShellEnvironment {
    path: Option<OsString>,
    vars: Vec<(OsString, OsString)>,
}

pub(crate) fn agent_environment() -> Vec<(OsString, OsString)> {
    let daemon_env: Vec<(OsString, OsString)> = env::vars_os().collect();
    merge_agent_environment(
        &daemon_env,
        user_shell_env(),
        &fallback_user_and_system_dirs(),
    )
}

fn fallback_user_and_system_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    {
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join(".cargo/bin"));
        dirs.push(home.join(".bun/bin"));
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin"));
    dirs.push(PathBuf::from("/usr/local/bin"));
    dirs
}

fn merge_agent_environment(
    daemon_env: &[(OsString, OsString)],
    shell_env: Option<&ShellEnvironment>,
    fallback_dirs: &[PathBuf],
) -> Vec<(OsString, OsString)> {
    let daemon_path = daemon_env
        .iter()
        .find(|(key, _)| key == "PATH")
        .map(|(_, value)| value.as_os_str());
    let Some(merged_path) = merge_agent_path(
        daemon_path,
        shell_env.and_then(|env| env.path.as_deref()),
        fallback_dirs,
    ) else {
        return Vec::new();
    };

    let mut result = vec![(OsString::from("PATH"), merged_path)];
    if let Some(shell_env) = shell_env {
        let non_empty_daemon_keys: HashSet<&OsStr> = daemon_env
            .iter()
            .filter(|(_, value)| !value.is_empty())
            .map(|(key, _)| key.as_os_str())
            .collect();
        for (key, value) in &shell_env.vars {
            if !non_empty_daemon_keys.contains(key.as_os_str()) {
                result.push((key.clone(), value.clone()));
            }
        }
    }
    result
}

fn merge_agent_path(
    env_path: Option<&OsStr>,
    shell_path: Option<&OsStr>,
    fallback_dirs: &[PathBuf],
) -> Option<OsString> {
    let env_path = env_path.filter(|value| !value.is_empty())?;
    let env_entries: Vec<PathBuf> = env::split_paths(env_path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .collect();
    let shell_entries: Vec<PathBuf> = shell_path
        .into_iter()
        .flat_map(env::split_paths)
        .filter(|dir| !dir.as_os_str().is_empty() && dir.is_absolute())
        .collect();
    let shell_set: HashSet<&PathBuf> = shell_entries.iter().collect();

    let mut merged = Vec::new();
    let mut seen = HashSet::new();
    let mut push_unique = |dir: PathBuf| {
        if seen.insert(dir.clone()) {
            merged.push(dir);
        }
    };

    for dir in &env_entries {
        if !shell_set.contains(dir) {
            push_unique(dir.clone());
        }
    }
    for dir in &shell_entries {
        push_unique(dir.clone());
    }
    for dir in env_entries {
        push_unique(dir);
    }
    for dir in fallback_dirs {
        if dir.is_dir() {
            push_unique(dir.clone());
        }
    }

    env::join_paths(merged).ok()
}

fn user_shell_env() -> Option<&'static ShellEnvironment> {
    static USER_SHELL_ENV: OnceLock<Option<ShellEnvironment>> = OnceLock::new();
    USER_SHELL_ENV
        .get_or_init(|| {
            let shell = env::var_os("SHELL").filter(|value| !value.is_empty())?;
            let shell_path = Path::new(&shell);
            let script = if shell_path.file_name().and_then(OsStr::to_str) == Some("fish") {
                ENV_PROBE_SCRIPT_FISH
            } else {
                ENV_PROBE_SCRIPT_POSIX
            };
            if supports_interactive_probe(shell_path) {
                run_shell_env_probe(&shell, "-ilc", script, INTERACTIVE_ENV_TIMEOUT)
                    .or_else(|| run_shell_env_probe(&shell, "-lc", script, LOGIN_ENV_TIMEOUT))
            } else {
                run_shell_env_probe(&shell, "-lc", script, LOGIN_ENV_TIMEOUT)
            }
        })
        .as_ref()
}

fn supports_interactive_probe(shell: &Path) -> bool {
    matches!(
        shell.file_name().and_then(OsStr::to_str),
        Some("zsh" | "bash" | "fish" | "ksh" | "mksh")
    )
}

fn run_shell_env_probe(
    shell: &OsStr,
    flag: &str,
    script: &str,
    timeout: Duration,
) -> Option<ShellEnvironment> {
    let mut child = Command::new(shell)
        .args([flag, script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout
            .by_ref()
            .take(PROBE_OUTPUT_LIMIT as u64 + 1)
            .read_to_end(&mut bytes);
        bytes
    });
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => {
                let _ = reader.join();
                return None;
            }
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    }
    let bytes = reader.join().ok()?;
    extract_marked_env(&bytes)
}

fn extract_marked_env(bytes: &[u8]) -> Option<ShellEnvironment> {
    if bytes.is_empty() || bytes.len() > PROBE_OUTPUT_LIMIT {
        return None;
    }
    if let Some(nul_slice) = slice_between_markers(
        bytes,
        format!("{ENV_MARKER_NUL_START}\n").as_bytes(),
        format!("\n{ENV_MARKER_NUL_END}").as_bytes(),
    ) && nul_slice.contains(&0)
        && !slice_has_text_markers(nul_slice)
    {
        return parse_env_entries(nul_slice.split(|&byte| byte == 0));
    }
    let line_slice = slice_between_markers(
        bytes,
        ENV_MARKER_START.as_bytes(),
        ENV_MARKER_END.as_bytes(),
    )?;
    if line_slice.contains(&0) {
        return None;
    }
    parse_env_entries(line_slice.split(|&byte| byte == b'\n'))
}

fn slice_has_text_markers(slice: &[u8]) -> bool {
    let start = ENV_MARKER_START.as_bytes();
    slice.windows(start.len()).any(|w| w == start)
}

fn slice_between_markers<'a>(bytes: &'a [u8], start: &[u8], end: &[u8]) -> Option<&'a [u8]> {
    let start_idx = bytes
        .windows(start.len())
        .rposition(|window| window == start)?;
    let rest = &bytes[start_idx + start.len()..];
    let end_rel = rest.windows(end.len()).position(|window| window == end)?;
    Some(&rest[..end_rel])
}

fn parse_env_entries<'a>(entries: impl Iterator<Item = &'a [u8]>) -> Option<ShellEnvironment> {
    let mut path = None;
    let mut vars: Vec<(OsString, OsString)> = Vec::new();
    let mut positions: HashMap<OsString, usize> = HashMap::new();

    for raw in entries {
        let Ok(line) = std::str::from_utf8(raw) else {
            continue;
        };
        let line = line.strip_suffix('\r').unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if !is_valid_env_key(key) {
            continue;
        }
        if key == "PATH" {
            if !value.is_empty() && value.len() <= LOGIN_PATH_LIMIT {
                path = Some(OsString::from(value));
            }
            continue;
        }
        if is_excluded_shell_env(key) {
            continue;
        }
        let os_key = OsString::from(key);
        let os_value = OsString::from(value);
        if let Some(&idx) = positions.get(&os_key) {
            vars[idx].1 = os_value;
        } else {
            positions.insert(os_key.clone(), vars.len());
            vars.push((os_key, os_value));
        }
    }

    if path.is_none() && vars.is_empty() {
        return None;
    }
    Some(ShellEnvironment { path, vars })
}

fn is_valid_env_key(key: &str) -> bool {
    let mut bytes = key.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn is_excluded_shell_env(key: &str) -> bool {
    key.starts_with("CORVID_")
        || matches!(
            key,
            "_" | "PWD"
                | "OLDPWD"
                | "SHLVL"
                | "RANDOM"
                | "SECONDS"
                | "LINENO"
                | "PPID"
                | "UID"
                | "EUID"
                | "GROUPS"
                | "PIPESTATUS"
                | "IFS"
                | "OPTIND"
                | "OPTARG"
                | "PS1"
                | "PS2"
                | "PS3"
                | "PS4"
                | "PROMPT"
                | "RPROMPT"
                | "PROMPT_COMMAND"
                | "STARSHIP_SESSION_KEY"
                | "STARSHIP_SHELL"
                | "TERM"
                | "COLORTERM"
                | "TERM_PROGRAM"
                | "TERM_PROGRAM_VERSION"
                | "LINES"
                | "COLUMNS"
                | "TMUX"
                | "TMUX_PANE"
                | "STY"
                | "WINDOW"
                | "HOME"
                | "USER"
                | "LOGNAME"
                | "SHELL"
                | "ZDOTDIR"
                | "XDG_RUNTIME_DIR"
                | "DBUS_SESSION_BUS_ADDRESS"
                | "DISPLAY"
                | "WAYLAND_DISPLAY"
                | "XAUTHORITY"
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    fn write_executable(path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, "#!/bin/sh\n")?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
    }

    #[test]
    fn finds_program_in_home_local_bin_when_missing_from_daemon_path() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let empty_daemon_bin = temp.path().join("daemon-bin");
        std::fs::create_dir(&empty_daemon_bin)?;
        let home = temp.path().join("home");
        let claude = home.join(".local/bin/claude");
        write_executable(&claude)?;

        let found = find_on_path_with(
            "claude",
            Some(empty_daemon_bin.as_os_str()),
            Some(&home),
            &[],
            || panic!("shell probe should not run when HOME/.local/bin matches"),
        );
        assert_eq!(found, Some(claude));
        Ok(())
    }

    #[test]
    fn finds_program_in_probed_shell_path_when_missing_from_daemon_and_home() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let empty_daemon_bin = temp.path().join("daemon-bin");
        std::fs::create_dir(&empty_daemon_bin)?;
        let home = temp.path().join("home");
        std::fs::create_dir(&home)?;
        let shell_bin = temp.path().join("nvm-bin");
        let claude = shell_bin.join("claude");
        write_executable(&claude)?;

        let found = find_on_path_with(
            "claude",
            Some(empty_daemon_bin.as_os_str()),
            Some(&home),
            &[],
            || Some(shell_bin.as_os_str()),
        );
        assert_eq!(found, Some(claude));
        Ok(())
    }

    #[test]
    fn skips_system_and_shell_fallback_when_daemon_path_is_empty_or_unset() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let system_bin = temp.path().join("system-bin");
        let shell_bin = temp.path().join("shell-bin");
        write_executable(&system_bin.join("claude"))?;
        write_executable(&shell_bin.join("claude"))?;

        assert_eq!(
            find_on_path_with(
                "claude",
                None,
                None,
                std::slice::from_ref(&system_bin),
                || { panic!("shell probe should not run when PATH is unset") },
            ),
            None
        );
        assert_eq!(
            find_on_path_with("claude", Some(OsStr::new("")), None, &[system_bin], || {
                panic!("shell probe should not run when PATH is empty")
            }),
            None
        );
        Ok(())
    }

    #[test]
    fn ignores_non_executable_files_and_directories() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let dir_candidate = temp.path().join("dir-bin");
        std::fs::create_dir_all(dir_candidate.join("claude"))?;

        let non_exec_dir = temp.path().join("non-exec-bin");
        std::fs::create_dir_all(&non_exec_dir)?;
        let non_exec = non_exec_dir.join("claude");
        std::fs::write(&non_exec, "#!/bin/sh\n")?;
        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644))?;

        let joined = env::join_paths([&dir_candidate, &non_exec_dir]).unwrap();
        assert_eq!(
            find_on_path_with("claude", Some(&joined), None, &[], || None),
            None
        );
        Ok(())
    }

    #[test]
    fn extracts_marked_env_ignoring_noise_and_excluded_keys() {
        let noisy = format!(
            "Welcome to zsh!\n{ENV_MARKER_START}\nPATH=/old/path\n{ENV_MARKER_END}\n\
             {ENV_MARKER_START}\n\
             PATH=/home/user/.nvm/bin:/usr/bin\n\
             NVM_DIR=/home/user/.nvm\n\
             ANDROID_HOME=/opt/android-sdk\n\
             EDITOR=nvim\n\
             HTTPS_PROXY=http://proxy.local:8080\n\
             PWD=/tmp\n\
             SHLVL=2\n\
             TERM=xterm\n\
             CORVID_HOST_ID=abc\n\
             STARSHIP_SESSION_KEY=123\n\
             HOME=/other/home\n\
             ZDOTDIR=/custom/zdotdir\n\
             BASH_FUNC_foo%%=() {{ echo hi; }}\n\
             continuation line without equals\n\
             {ENV_MARKER_END}\ntrailing\n"
        );
        let parsed = extract_marked_env(noisy.as_bytes()).expect("parsed env");
        assert_eq!(
            parsed.path,
            Some(OsString::from("/home/user/.nvm/bin:/usr/bin"))
        );
        assert_eq!(
            parsed.vars,
            vec![
                (OsString::from("NVM_DIR"), OsString::from("/home/user/.nvm")),
                (
                    OsString::from("ANDROID_HOME"),
                    OsString::from("/opt/android-sdk"),
                ),
                (OsString::from("EDITOR"), OsString::from("nvim")),
                (
                    OsString::from("HTTPS_PROXY"),
                    OsString::from("http://proxy.local:8080"),
                ),
            ]
        );

        assert_eq!(extract_marked_env(b""), None);
        assert_eq!(extract_marked_env(b"PATH=/usr/bin"), None);
        let empty = format!("{ENV_MARKER_START}\n{ENV_MARKER_END}");
        assert_eq!(extract_marked_env(empty.as_bytes()), None);
        let nul = format!("{ENV_MARKER_START}\nPATH=/usr/bin\0/bin\n{ENV_MARKER_END}");
        assert_eq!(extract_marked_env(nul.as_bytes()), None);
    }

    #[test]
    fn merges_agent_environment_preserving_daemon_overrides_and_filling_missing_vars()
    -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let existing_fallback = temp.path().join("existing-bin");
        let missing_fallback = temp.path().join("missing-bin");
        std::fs::create_dir(&existing_fallback)?;

        let shell_env = ShellEnvironment {
            path: Some(OsString::from(
                "/home/user/.local/bin:/home/user/.nvm/bin:/usr/local/bin:/usr/bin:/home/user/.nvm/bin",
            )),
            vars: vec![
                (OsString::from("NVM_DIR"), OsString::from("/home/user/.nvm")),
                (
                    OsString::from("ANDROID_HOME"),
                    OsString::from("/opt/android-sdk"),
                ),
                (OsString::from("EDITOR"), OsString::from("nvim")),
                (OsString::from("EMPTY_IN_DAEMON"), OsString::from("filled")),
            ],
        };

        assert!(merge_agent_environment(&[], Some(&shell_env), &[]).is_empty());
        assert!(
            merge_agent_environment(
                &[(OsString::from("PATH"), OsString::from(""))],
                Some(&shell_env),
                &[],
            )
            .is_empty()
        );

        let daemon_env = vec![
            (
                OsString::from("PATH"),
                OsString::from("/fixture/bin:/usr/local/bin:/usr/bin:/usr/bin"),
            ),
            (OsString::from("EDITOR"), OsString::from("hx")),
            (OsString::from("EMPTY_IN_DAEMON"), OsString::from("")),
        ];
        let merged = merge_agent_environment(
            &daemon_env,
            Some(&shell_env),
            &[existing_fallback.clone(), missing_fallback],
        );

        let path_val = merged
            .iter()
            .find(|(k, _)| k == "PATH")
            .map(|(_, v)| v)
            .expect("merged PATH");
        let parts: Vec<PathBuf> = env::split_paths(path_val).collect();
        assert_eq!(
            parts,
            vec![
                PathBuf::from("/fixture/bin"),
                PathBuf::from("/home/user/.local/bin"),
                PathBuf::from("/home/user/.nvm/bin"),
                PathBuf::from("/usr/local/bin"),
                PathBuf::from("/usr/bin"),
                existing_fallback,
            ]
        );

        let extra: Vec<(&OsStr, &OsStr)> = merged
            .iter()
            .filter(|(k, _)| k != "PATH")
            .map(|(k, v)| (k.as_os_str(), v.as_os_str()))
            .collect();
        assert_eq!(
            extra,
            vec![
                (OsStr::new("NVM_DIR"), OsStr::new("/home/user/.nvm")),
                (OsStr::new("ANDROID_HOME"), OsStr::new("/opt/android-sdk")),
                (OsStr::new("EMPTY_IN_DAEMON"), OsStr::new("filled")),
            ]
        );
        Ok(())
    }

    #[test]
    fn probes_shell_env_with_banner_output() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let script_path = temp.path().join("mock-shell.sh");
        std::fs::write(
            &script_path,
            format!(
                "#!/bin/sh\n\
                 printf 'interactive banner line\\n'\n\
                 printf '\\n{ENV_MARKER_START}\\n'\n\
                 printf 'PATH=/custom/nvm/bin:/usr/bin\\n'\n\
                 printf 'NVM_DIR=/custom/nvm\\n'\n\
                 printf 'SHLVL=3\\n'\n\
                 printf '{ENV_MARKER_END}\\n'\n"
            ),
        )?;
        let mut permissions = std::fs::metadata(&script_path)?.permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script_path, permissions)?;

        let probed = run_shell_env_probe(
            script_path.as_os_str(),
            "-ilc",
            "ignored",
            Duration::from_secs(2),
        )
        .expect("probed env");
        assert_eq!(
            probed.path,
            Some(OsString::from("/custom/nvm/bin:/usr/bin"))
        );
        assert_eq!(
            probed.vars,
            vec![(OsString::from("NVM_DIR"), OsString::from("/custom/nvm"))]
        );
        Ok(())
    }

    #[test]
    fn probes_large_banner_and_nul_multiline_env_without_deadlock() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let script_path = temp.path().join("mock-large-shell.sh");
        // >96 KiB banner exceeds default 64 KiB Linux pipe buffer if stdout is not drained concurrently.
        std::fs::write(
            &script_path,
            format!(
                "#!/bin/sh\n\
                 head -c 98304 /dev/zero | tr '\\0' 'A'\n\
                 printf '\\n{ENV_MARKER_NUL_START}\\n'\n\
                 printf 'PATH=/custom/nul/bin:/usr/bin\\0'\n\
                 printf 'MULTI=line1\\nline2\\0'\n\
                 printf 'SHLVL=2\\0'\n\
                 printf '\\n{ENV_MARKER_NUL_END}\\n'\n"
            ),
        )?;
        let mut permissions = std::fs::metadata(&script_path)?.permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script_path, permissions)?;

        let probed = run_shell_env_probe(
            script_path.as_os_str(),
            "-ilc",
            "ignored",
            Duration::from_secs(2),
        )
        .expect("large stdout probe should not deadlock");
        assert_eq!(
            probed.path,
            Some(OsString::from("/custom/nul/bin:/usr/bin"))
        );
        assert_eq!(
            probed.vars,
            vec![(OsString::from("MULTI"), OsString::from("line1\nline2"))]
        );
        Ok(())
    }
}
