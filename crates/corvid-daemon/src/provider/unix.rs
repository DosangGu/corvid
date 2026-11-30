use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{ErrorKind, Read};
use std::os::fd::AsFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

use corvid_core::agent::Provider;
use corvid_protocol::wire::ProviderProfile;
use nix::fcntl::{FcntlArg, OFlag, fcntl};
use semver::Version;

use super::{CONTRACTS, adapter, contract, hooks};
use crate::process::Executable;

const VERSION_TIMEOUT: Duration = Duration::from_millis(1500);
const VERSION_OUTPUT_LIMIT: usize = 128;
const INTERACTIVE_ENV_TIMEOUT: Duration = Duration::from_millis(2000);
const LOGIN_ENV_TIMEOUT: Duration = Duration::from_millis(500);
const PROBE_OUTPUT_LIMIT: usize = 128 * 1024;
const LOGIN_PATH_LIMIT: usize = 16 * 1024;
const ENV_MARKER_START: &str = "__CORVID_ENV_START__";
const ENV_MARKER_END: &str = "__CORVID_ENV_END__";
const ENV_PROBE_SCRIPT: &str =
    "printf '\\n__CORVID_ENV_START__\\n'; env; printf '\\n__CORVID_ENV_END__\\n'";

pub(crate) fn qualify(provider: Provider, path: &Path) -> Option<(Executable, Version)> {
    let executable = Executable::read(path)?;
    let version = contract(provider).version(&version_output(path)?)?;
    (Executable::read(path) == Some(executable)).then_some((executable, version))
}

pub(crate) fn program(provider: Provider) -> &'static str {
    contract(provider).unix.program
}

pub(crate) fn installed_program(provider: Provider) -> Option<PathBuf> {
    find_on_path(program(provider), None)
}

pub(crate) fn observer_arguments(
    provider: Provider,
    version: &Version,
    argv: &[OsString],
) -> Vec<OsString> {
    contract(provider)
        .unix
        .launch_prefix
        .iter()
        .map(OsString::from)
        .chain(hooks::arguments(provider, version, argv))
        .collect()
}

pub(crate) fn qualified_version(provider: Provider) -> &'static str {
    contract(provider).unix.fixture_version
}

pub(crate) fn qualified_profiles() -> &'static [ProviderProfile] {
    static PROFILES: OnceLock<Vec<ProviderProfile>> = OnceLock::new();
    PROFILES.get_or_init(|| {
        CONTRACTS
            .iter()
            .map(|contract| ProviderProfile {
                provider: contract.wire_id,
                version: contract.unix.fixture_version.to_owned(),
                adapter: Some(adapter(contract.provider, true)),
            })
            .collect()
    })
}

pub(crate) fn find_on_path(name: &str, skip: Option<Executable>) -> Option<PathBuf> {
    let matches_executable = |directory: PathBuf| {
        let path = directory.join(name);
        let metadata = path.metadata().ok()?;
        if !metadata.is_file()
            || metadata.permissions().mode() & 0o111 == 0
            || skip.is_some_and(|skip| Executable::read(&path) == Some(skip))
        {
            return None;
        }
        std::path::absolute(path).ok()
    };
    let env_path = env::var_os("PATH");
    if let Some(paths) = env_path.as_deref()
        && let Some(found) = env::split_paths(paths).find_map(&matches_executable)
    {
        return Some(found);
    }
    if let Some(home) = env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    {
        let user_dirs = [
            home.join(".local/bin"),
            home.join(".cargo/bin"),
            home.join(".bun/bin"),
        ];
        if let Some(found) = user_dirs.into_iter().find_map(&matches_executable) {
            return Some(found);
        }
    }
    if env_path.as_deref().is_some_and(|paths| !paths.is_empty()) {
        if let Some(found) = ["/opt/homebrew/bin", "/usr/local/bin"]
            .into_iter()
            .map(PathBuf::from)
            .find_map(&matches_executable)
        {
            return Some(found);
        }
        if let Some(paths) = user_shell_env().and_then(|env| env.path.as_deref())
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
            if supports_interactive_probe(shell_path) {
                run_shell_env_probe(&shell, "-ilc", ENV_PROBE_SCRIPT, INTERACTIVE_ENV_TIMEOUT)
                    .or_else(|| {
                        run_shell_env_probe(&shell, "-lc", ENV_PROBE_SCRIPT, LOGIN_ENV_TIMEOUT)
                    })
            } else {
                run_shell_env_probe(&shell, "-lc", ENV_PROBE_SCRIPT, LOGIN_ENV_TIMEOUT)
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
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return None,
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut bytes = Vec::new();
    child
        .stdout?
        .take(PROBE_OUTPUT_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    extract_marked_env(&bytes)
}

fn extract_marked_env(bytes: &[u8]) -> Option<ShellEnvironment> {
    if bytes.is_empty() || bytes.len() > PROBE_OUTPUT_LIMIT || bytes.contains(&0) {
        return None;
    }
    let start_marker = ENV_MARKER_START.as_bytes();
    let end_marker = ENV_MARKER_END.as_bytes();
    let start_idx = bytes
        .windows(start_marker.len())
        .rposition(|window| window == start_marker)?;
    let value_start = start_idx + start_marker.len();
    let rest = &bytes[value_start..];
    let end_rel = rest
        .windows(end_marker.len())
        .position(|window| window == end_marker)?;
    let text = std::str::from_utf8(&rest[..end_rel]).ok()?;

    let mut path = None;
    let mut vars: Vec<(OsString, OsString)> = Vec::new();
    let mut positions: HashMap<OsString, usize> = HashMap::new();

    for line in text.split('\n') {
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

fn version_output(path: &Path) -> Option<String> {
    let mut command = Command::new(path);
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for (key, value) in agent_environment() {
        command.env(key, value);
    }
    let mut child = command.spawn().ok()?;
    let deadline = Instant::now() + VERSION_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return None,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    read_version_output(child.stdout.take()?)
}

fn read_version_output(output: impl Read + AsFd) -> Option<String> {
    let flags = OFlag::from_bits_retain(fcntl(&output, FcntlArg::F_GETFL).ok()?);
    fcntl(&output, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK)).ok()?;
    let mut bytes = Vec::new();
    let read = output
        .take(VERSION_OUTPUT_LIMIT as u64 + 1)
        .read_to_end(&mut bytes);
    match read {
        Ok(_) => {}
        // A concurrent fork can keep a copy of the write end until exec.
        // The probe has exited, so a complete line need not wait for pipe EOF.
        Err(error) if error.kind() == ErrorKind::WouldBlock && bytes.ends_with(b"\n") => {}
        Err(_) => return None,
    }
    if bytes.len() > VERSION_OUTPUT_LIMIT {
        return None;
    }
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Write};

    #[test]
    fn reads_complete_version_while_another_process_keeps_stdout_open() -> io::Result<()> {
        for (provider, banner) in [
            (Provider::Claude, "1.2.3 (Claude Code)\n"),
            (Provider::Codex, "codex-cli 1.2.3\n"),
            (Provider::Antigravity, "1.5.17\n"),
        ] {
            let (reader, mut writer) = io::pipe()?;
            writer.write_all(banner.as_bytes())?;

            let version = read_version_output(reader).expect("complete version banner was lost");
            assert_eq!(version, banner);
            assert!(contract(provider).version(&version).is_some());
            drop(writer);
        }
        Ok(())
    }

    #[test]
    fn requires_a_complete_line_when_the_stdout_pipe_is_still_open() -> io::Result<()> {
        let (reader, mut writer) = io::pipe()?;
        writer.write_all(b"codex-cli 1.2.3")?;

        assert_eq!(read_version_output(reader), None);
        Ok(())
    }

    #[test]
    fn rejects_oversized_version_output() -> io::Result<()> {
        let (reader, mut writer) = io::pipe()?;
        writer.write_all(&[b' '; VERSION_OUTPUT_LIMIT + 1])?;
        drop(writer);

        assert_eq!(read_version_output(reader), None);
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
}
