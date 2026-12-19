use corvid_protocol::ProtocolFault;

const LEGACY_REPLACEMENTS: &[(&str, &str)] = &[
    (
        "Cannot restore the TUI view; use corvid attach --workspace ID --tab ID --pane ID to select a view",
        "Could not restore the previous terminal view.",
    ),
    (
        "Update the corvidd installation on PATH using its existing installation method, then reconnect.",
        "This Corvid daemon is externally managed on the remote host. Update it using its existing installation method, then reconnect.",
    ),
    ("; run corvid daemon in the foreground for details", ""),
    (
        "use corvid attach --new to start a terminal",
        "No terminal is running in this pane.",
    ),
    (
        "install corvid on the remote command PATH",
        "Corvid is not installed on this host.",
    ),
    (
        "Run corvid from a terminal to install it.",
        "Reconnect to install it.",
    ),
    (
        "requested TUI client is unavailable",
        "The requested terminal client is no longer connected.",
    ),
    (
        "the saved TUI connection points to a different host",
        "The connection points to a different Corvid host.",
    ),
    (
        "set XDG_RUNTIME_DIR or --runtime-dir",
        "Could not locate the local runtime directory because XDG_RUNTIME_DIR is not set.",
    ),
];

const KNOWN_FAULT_PREFIXES: &[&str] = &[
    "AuthenticationRequired: ",
    "BootstrapFailed: ",
    "ClientUpgradeRequired: ",
    "DaemonBusy: ",
    "DaemonMissing: ",
    "DaemonUnavailable: ",
    "DirectoryBusy: ",
    "DirectoryTimeout: ",
    "DirectoryUnavailable: ",
    "EpochMismatch: ",
    "HostKeyRequired: ",
    "HostMismatch: ",
    "InputBusy: ",
    "InstallationChanged: ",
    "InvalidArgument: ",
    "InvalidDaemonBundle: ",
    "InvalidMessage: ",
    "LimitExceeded: ",
    "ManualUpgradeRequired: ",
    "NoAttachedClient: ",
    "NoTerminal: ",
    "NotFound: ",
    "Offline: ",
    "ProtocolMismatch: ",
    "RelayUnavailable: ",
    "ResourceExhausted: ",
    "ResyncRequired: ",
    "RuntimePathTooLong: ",
    "SavedWorkspaceGone: ",
    "StaleRoute: ",
    "TargetGone: ",
    "TerminalChanged: ",
    "TerminalExists: ",
    "TerminalStartFailed: ",
    "Timeout: ",
    "UnsafeInstallPath: ",
    "UnsupportedCapability: ",
    "UnsupportedHost: ",
    "UpgradeRequired: ",
    "WindowsTarUnavailable: ",
    "WorkspaceBusy: ",
    "WriterRequired: ",
];

pub(crate) fn format_desktop_error(error: &anyhow::Error) -> String {
    for cause in error.chain() {
        if cause.is::<corvid_tui::DaemonExecutableMissing>() {
            return "The local Corvid daemon is not installed. Reconnect to install it.".to_owned();
        }
        if let Some(exited) = cause.downcast_ref::<corvid_client::DaemonStartupExited>() {
            return format!(
                "The Corvid daemon exited during startup (exit code {}). Try reconnecting, or restart Corvid Desktop.",
                exited.exit_code
            );
        }
        if cause.is::<corvid_protocol::paths::RuntimeDirectoryUnavailable>() {
            return "Could not locate the local runtime directory because XDG_RUNTIME_DIR is not set."
                .to_owned();
        }
        if cause.is::<corvid_client::ViewRestoreFailed>() {
            return "Could not restore the previous terminal view. Select a workspace or open a new terminal."
                .to_owned();
        }
        if let Some(fault) = cause.downcast_ref::<ProtocolFault>() {
            return format_protocol_fault(fault);
        }
    }
    sanitize_desktop_message(&format!("{error:#}"))
}

pub(crate) fn format_protocol_fault(fault: &ProtocolFault) -> String {
    match fault.code.as_str() {
        "ClientUpgradeRequired" => match (
            fault.daemon_version(),
            fault.min_compatible_client_version(),
        ) {
            (Some(daemon), Some(min)) => format!(
                "The Corvid daemon ({daemon}) requires Corvid Desktop {min} or newer. Update Corvid Desktop and reconnect."
            ),
            (None, Some(min)) => format!(
                "The Corvid daemon requires Corvid Desktop {min} or newer. Update Corvid Desktop and reconnect."
            ),
            _ => "This Corvid daemon requires a newer version of Corvid Desktop. Update Corvid Desktop and reconnect.".to_owned(),
        },
        "RelayUnavailable" => {
            "Corvid is not installed on this host. Connect from the Connections panel to install it."
                .to_owned()
        }
        "DaemonMissing" => {
            "The Corvid daemon is not installed on this host. Reconnect to install it.".to_owned()
        }
        "DaemonUnavailable" => {
            let message = sanitize_desktop_message(&fault.message);
            if message.ends_with('…') {
                message
            } else {
                "The Corvid daemon is not running. Reconnect to start it.".to_owned()
            }
        }
        "NoTerminal" => {
            "No terminal is running in this pane. Open a new terminal or select another workspace."
                .to_owned()
        }
        "NoAttachedClient" => "The requested terminal client is no longer connected.".to_owned(),
        "HostKeyRequired" => {
            "SSH host key verification failed. Verify the host key in OpenSSH and try again."
                .to_owned()
        }
        "AuthenticationRequired" => {
            "SSH authentication failed. Check your OpenSSH configuration and keys, then try again."
                .to_owned()
        }
        "HostMismatch" => "The connection points to a different Corvid host.".to_owned(),
        "ProtocolMismatch" => {
            "The running Corvid daemon uses an incompatible protocol version. Update the daemon and reconnect."
                .to_owned()
        }
        "ManualUpgradeRequired" => {
            "Close live terminals and restart the Corvid daemon with the updated build on the remote host, then reconnect."
                .to_owned()
        }
        "UpgradeRequired" => {
            let cleaned = sanitize_desktop_message(&fault.message);
            if cleaned.is_empty()
                || cleaned.eq_ignore_ascii_case("update Corvid on the execution host")
            {
                "The Corvid daemon on this host needs to be updated before connecting.".to_owned()
            } else {
                cleaned
            }
        }
        _ => {
            let cleaned = sanitize_desktop_message(&fault.message);
            if cleaned.is_empty() {
                "The Corvid daemon reported an error.".to_owned()
            } else {
                cleaned
            }
        }
    }
}

pub(crate) fn sanitize_desktop_message(text: &str) -> String {
    let mut cleaned = corvid_core::layout::sanitize_for_terminal_display(text, None)
        .trim()
        .to_owned();

    loop {
        if let Some(rest) = cleaned.strip_prefix("corvid: ") {
            cleaned = rest.trim_start().to_owned();
        } else if let Some(rest) = cleaned.strip_prefix("corvidd: ") {
            cleaned = rest.trim_start().to_owned();
        } else {
            break;
        }
    }

    let mut replaced_legacy = false;
    for &(legacy, replacement) in LEGACY_REPLACEMENTS {
        if cleaned.contains(legacy) {
            cleaned = cleaned.replace(legacy, replacement);
            replaced_legacy = true;
        }
    }

    if replaced_legacy {
        for prefix in KNOWN_FAULT_PREFIXES {
            if let Some(rest) = cleaned.strip_prefix(prefix) {
                cleaned = rest.trim_start().to_owned();
                break;
            }
        }
    }

    cleaned.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_desktop_safe(message: &str) {
        for forbidden_cli in [
            "corvid daemon",
            "corvid attach",
            "corvid from a terminal",
            "Run corvid ",
            "install corvid ",
        ] {
            assert!(
                !message.contains(forbidden_cli),
                "message leaked CLI command '{forbidden_cli}': {message}"
            );
        }
        let lower = message.to_ascii_lowercase();
        for forbidden in [
            "corvidd",
            "command path",
            "on path",
            "--workspace",
            "--new",
            "--runtime-dir",
        ] {
            assert!(
                !lower.contains(forbidden),
                "message leaked forbidden token '{forbidden}': {message}"
            );
        }
        assert!(
            !lower
                .split(|ch: char| !ch.is_ascii_alphanumeric())
                .any(|word| word == "tui"),
            "message leaked standalone 'TUI': {message}"
        );
        assert!(
            !lower.starts_with("corvid:"),
            "message leaked CLI prefix 'corvid:': {message}"
        );
    }

    #[test]
    fn formats_structured_errors_bare_and_wrapped() {
        let missing = anyhow::Error::from(corvid_tui::DaemonExecutableMissing);
        for error in [
            missing,
            anyhow::Error::from(corvid_tui::DaemonExecutableMissing)
                .context("starting the local Corvid daemon"),
        ] {
            let formatted = format_desktop_error(&error);
            assert_desktop_safe(&formatted);
            assert!(formatted.contains("not installed"));
        }

        for error in [
            anyhow::Error::from(corvid_client::DaemonStartupExited { exit_code: 1 }),
            anyhow::Error::from(corvid_client::DaemonStartupExited { exit_code: 1 })
                .context("launching background process"),
        ] {
            let formatted = format_desktop_error(&error);
            assert_desktop_safe(&formatted);
            assert!(formatted.contains("exit code 1"));
        }

        for error in [
            anyhow::Error::from(corvid_protocol::paths::RuntimeDirectoryUnavailable),
            anyhow::Error::from(corvid_protocol::paths::RuntimeDirectoryUnavailable)
                .context("resolving local runtime"),
        ] {
            let formatted = format_desktop_error(&error);
            assert_desktop_safe(&formatted);
            assert!(formatted.contains("XDG_RUNTIME_DIR"));
        }

        for error in [
            anyhow::Error::from(corvid_client::ViewRestoreFailed::new(anyhow::anyhow!(
                "saved pane missing"
            ))),
            anyhow::Error::from(corvid_client::ViewRestoreFailed::new(anyhow::anyhow!(
                "saved pane missing"
            )))
            .context("restoring session"),
        ] {
            let formatted = format_desktop_error(&error);
            assert_desktop_safe(&formatted);
            assert!(formatted.contains("previous terminal view"));
        }
    }

    #[test]
    fn formats_protocol_faults_without_wire_prefixes_or_cli_hints() {
        let client_both = ProtocolFault::client_upgrade_required(Some("0.20.0"), "0.19.0");
        let formatted = format_protocol_fault(&client_both);
        assert_desktop_safe(&formatted);
        assert_eq!(
            formatted,
            "The Corvid daemon (0.20.0) requires Corvid Desktop 0.19.0 or newer. Update Corvid Desktop and reconnect."
        );

        let client_min = ProtocolFault::client_upgrade_required(None, "0.19.0");
        let formatted = format_protocol_fault(&client_min);
        assert_desktop_safe(&formatted);
        assert_eq!(
            formatted,
            "The Corvid daemon requires Corvid Desktop 0.19.0 or newer. Update Corvid Desktop and reconnect."
        );

        let mut client_none = ProtocolFault::new("ClientUpgradeRequired", "too old");
        client_none.compatibility = None;
        let formatted = format_protocol_fault(&client_none);
        assert_desktop_safe(&formatted);
        assert!(formatted.contains("newer version of Corvid Desktop"));

        for (code, message) in [
            (
                "RelayUnavailable",
                "install corvid on the remote command PATH",
            ),
            ("DaemonMissing", "The Corvid daemon is missing."),
            ("DaemonUnavailable", "start the daemon before connecting"),
            ("NoTerminal", "use corvid attach --new to start a terminal"),
            ("NoAttachedClient", "requested TUI client is unavailable"),
            ("HostKeyRequired", "verify the host key using OpenSSH"),
            (
                "AuthenticationRequired",
                "SSH authentication needs attention",
            ),
            (
                "HostMismatch",
                "the saved TUI connection points to a different host",
            ),
            ("ProtocolMismatch", "incompatible protocol"),
            (
                "ManualUpgradeRequired",
                "close live terminals and restart Corvid",
            ),
            ("UpgradeRequired", "update Corvid on the execution host"),
            ("DirectoryUnavailable", "Folder lookup failed."),
        ] {
            let fault = ProtocolFault::new(code, message);
            let formatted = format_protocol_fault(&fault);
            assert_desktop_safe(&formatted);
            assert!(
                !formatted.starts_with(&format!("{code}:")),
                "wire prefix leaked for {code}: {formatted}"
            );
        }

        let upgrade_specific = ProtocolFault::new(
            "UpgradeRequired",
            "remote Corvid daemon (0.17.0) is below the minimum compatible version (0.18.0)",
        );
        let formatted = format_protocol_fault(&upgrade_specific);
        assert_desktop_safe(&formatted);
        assert!(formatted.contains("0.17.0"));

        let empty_fault = ProtocolFault::new("Internal", "   ");
        assert_eq!(
            format_protocol_fault(&empty_fault),
            "The Corvid daemon reported an error."
        );
    }

    #[test]
    fn preserves_daemon_unavailable_progress_message() {
        let progress =
            ProtocolFault::new("DaemonUnavailable", "Reconnecting after daemon upgrade…");
        assert_eq!(
            format_protocol_fault(&progress),
            "Reconnecting after daemon upgrade…"
        );
    }

    #[test]
    fn sanitizes_legacy_remote_daemon_and_subprocess_messages() {
        let cases = [
            (
                "corvid: NoTerminal: use corvid attach --new to start a terminal",
                "No terminal is running in this pane.",
            ),
            (
                "corvidd: RelayUnavailable: install corvid on the remote command PATH",
                "Corvid is not installed on this host.",
            ),
            (
                "corvid: The Corvid daemon is missing. Run corvid from a terminal to install it.",
                "The Corvid daemon is missing. Reconnect to install it.",
            ),
            (
                "Corvid daemon exited during startup (1); run corvid daemon in the foreground for details",
                "Corvid daemon exited during startup (1)",
            ),
            (
                "NoAttachedClient: requested TUI client is unavailable",
                "The requested terminal client is no longer connected.",
            ),
            (
                "HostMismatch: the saved TUI connection points to a different host",
                "The connection points to a different Corvid host.",
            ),
            (
                "Cannot restore the TUI view; use corvid attach --workspace ID --tab ID --pane ID to select a view",
                "Could not restore the previous terminal view.",
            ),
            (
                "Update the corvidd installation on PATH using its existing installation method, then reconnect.",
                "This Corvid daemon is externally managed on the remote host. Update it using its existing installation method, then reconnect.",
            ),
            (
                "set XDG_RUNTIME_DIR or --runtime-dir",
                "Could not locate the local runtime directory because XDG_RUNTIME_DIR is not set.",
            ),
        ];

        for (raw, expected) in cases {
            let sanitized = sanitize_desktop_message(raw);
            assert_desktop_safe(&sanitized);
            assert_eq!(sanitized, expected);
        }

        let with_ansi = sanitize_desktop_message("corvid: \x1b[31mFailed\x1b[0m to start");
        assert_desktop_safe(&with_ansi);
        assert!(!with_ansi.contains('\x1b'));
    }
}
