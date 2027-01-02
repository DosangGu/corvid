use std::collections::HashMap;

use corvid_plugin_sdk::{
    ClearPaneResumeRequest, HubEvent, RegisterPaneResumeRequest, TerminalInfo, TerminalProcessInfo,
};
use uuid::Uuid;

use crate::intelligence::AgentStateEngine;
use crate::providers::{ProviderCatalog, ProviderId, valid_session_id};
use crate::sessions::{is_nested_remote, valid_reported_cwd};

const TRACKED_PROVIDERS: &[&str] = &["claude", "codex", "antigravity"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaneResumeAction {
    Register(RegisterPaneResumeRequest),
    Clear(ClearPaneResumeRequest),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RegisteredResume {
    argv: Vec<String>,
    cwd: Option<String>,
    cwd_required: bool,
    owner_pid: Option<u32>,
}

#[derive(Clone, Debug, Default)]
pub struct PaneResumeTracker {
    registered: HashMap<(Uuid, Uuid, Uuid), RegisteredResume>,
}

impl PaneResumeTracker {
    pub fn plan_updates(
        &mut self,
        events: &[HubEvent],
        engine: &AgentStateEngine,
        catalog: &ProviderCatalog,
    ) -> Vec<PaneResumeAction> {
        let mut actions = Vec::new();
        for event in events {
            match event {
                HubEvent::HostStateChanged(host) => {
                    if let Some(next_epoch) = host.epoch {
                        self.registered
                            .retain(|&(h, e, _), _| h != host.host_id || e == next_epoch);
                    }
                }
                HubEvent::TerminalRemoved { key } => {
                    self.registered
                        .remove(&(key.host_id, key.epoch, key.pane_id));
                }
                HubEvent::TerminalUpserted(term) => {
                    let key = (term.key.host_id, term.key.epoch, term.key.pane_id);
                    let latest = engine.terminal(key).unwrap_or(term);
                    if let Some(action) = self.plan_terminal(latest, engine, catalog) {
                        actions.push(action);
                    }
                }
            }
        }
        actions
    }

    pub fn commit_action(&mut self, action: &PaneResumeAction) {
        match action {
            PaneResumeAction::Register(req) => {
                let Some(host_id) = req.host_id else {
                    return;
                };
                self.registered.insert(
                    (host_id, req.epoch, req.pane_id),
                    RegisteredResume {
                        argv: req.argv.clone(),
                        cwd: req.cwd.clone(),
                        cwd_required: req.cwd_required,
                        owner_pid: req.owner_pid,
                    },
                );
            }
            PaneResumeAction::Clear(req) => {
                let Some(host_id) = req.host_id else {
                    return;
                };
                self.registered.remove(&(host_id, req.epoch, req.pane_id));
            }
        }
    }

    fn plan_terminal(
        &self,
        term: &TerminalInfo,
        engine: &AgentStateEngine,
        catalog: &ProviderCatalog,
    ) -> Option<PaneResumeAction> {
        if !term.is_live {
            return None;
        }
        let host_label = engine.host(term.key.host_id).map(|h| h.label.as_str());
        if is_nested_remote(&term.execution_context, host_label) {
            return None;
        }
        let key = (term.key.host_id, term.key.epoch, term.key.pane_id);

        let proc_provider = term.process.as_ref().and_then(detect_process_provider);
        let osc_provider = term
            .program_status
            .as_ref()
            .and_then(|status| catalog.resolve_osc_app(&status.app))
            .map(|pid| pid.as_str().to_owned())
            .filter(|pid| TRACKED_PROVIDERS.contains(&pid.as_str()));

        let active_provider = proc_provider.or(osc_provider.as_deref());
        let Some(provider_id) = active_provider else {
            if self.registered.contains_key(&key)
                && term.process.is_some()
                && term.program_status.is_none()
            {
                return Some(PaneResumeAction::Clear(ClearPaneResumeRequest {
                    host_id: Some(term.key.host_id),
                    epoch: term.key.epoch,
                    pane_id: term.key.pane_id,
                }));
            }
            return None;
        };

        let matching_proc = term
            .process
            .as_ref()
            .filter(|proc| detect_process_provider(proc) == Some(provider_id));
        let owner_pid = matching_proc.map(|proc| proc.pid);

        // Do not overwrite an existing registration with a transient child tool
        // (e.g. `git`) while `program_status` still reports the agent.
        if matching_proc.is_none() && self.registered.contains_key(&key) {
            return None;
        }

        let resolved = resolve_session(provider_id, term, matching_proc, engine, catalog)?;

        let desired = RegisteredResume {
            argv: resolved.argv,
            cwd: resolved.cwd,
            cwd_required: resolved.cwd_required,
            owner_pid,
        };
        if self.registered.get(&key) == Some(&desired) {
            return None;
        }

        Some(PaneResumeAction::Register(RegisterPaneResumeRequest {
            host_id: Some(term.key.host_id),
            epoch: term.key.epoch,
            pane_id: term.key.pane_id,
            argv: desired.argv,
            cwd: desired.cwd,
            cwd_required: desired.cwd_required,
            owner_pid: desired.owner_pid,
        }))
    }
}

struct ResolvedTarget {
    argv: Vec<String>,
    cwd: Option<String>,
    cwd_required: bool,
}

fn resolve_session(
    provider_id: &str,
    term: &TerminalInfo,
    matching_proc: Option<&TerminalProcessInfo>,
    engine: &AgentStateEngine,
    catalog: &ProviderCatalog,
) -> Option<ResolvedTarget> {
    let cwd = matching_proc
        .and_then(|proc| proc.cwd.as_deref())
        .filter(|path| is_absolute_path(path))
        .map(str::to_owned)
        .or_else(|| valid_reported_cwd(term.reported_directory.as_ref()).map(str::to_owned));

    let saved_session_id = engine
        .saved_session(term.key.host_id, term.key.pane_id)
        .filter(|rec| rec.verified && rec.provider_id == provider_id)
        .map(|rec| rec.session_id.as_str())
        .filter(|id| valid_session_id(id));

    let session_id = match provider_id {
        "claude" => resolve_claude(matching_proc, saved_session_id)?,
        "antigravity" => resolve_antigravity(matching_proc, saved_session_id)?,
        "codex" => resolve_codex(matching_proc, saved_session_id)?,
        _ => return None,
    };

    if !valid_session_id(&session_id) {
        return None;
    }
    let parsed_provider = ProviderId::parse(provider_id)?;
    let spec = catalog
        .resolve_resume_spec(&parsed_provider, &session_id)
        .ok()?;
    let mut argv = Vec::with_capacity(1 + spec.argv.len());
    argv.push(spec.program);
    argv.extend(spec.argv);
    let cwd_required = cwd.is_some();
    Some(ResolvedTarget {
        argv,
        cwd,
        cwd_required,
    })
}

fn resolve_claude(
    matching_proc: Option<&TerminalProcessInfo>,
    saved_session_id: Option<&str>,
) -> Option<String> {
    if let Some(proc) = matching_proc
        && let Some(id) = extract_flag_value(
            &proc.argv,
            &["--resume", "-r", "--session-id"],
            &["--resume=", "--session-id="],
        )
    {
        return Some(id);
    }
    saved_session_id.map(str::to_owned)
}

fn resolve_antigravity(
    matching_proc: Option<&TerminalProcessInfo>,
    saved_session_id: Option<&str>,
) -> Option<String> {
    if let Some(proc) = matching_proc
        && let Some(id) = extract_flag_value(
            &proc.argv,
            &["--resume", "--conversation", "--conversation-id"],
            &["--resume=", "--conversation=", "--conversation-id="],
        )
    {
        return Some(id);
    }
    saved_session_id.map(str::to_owned)
}

fn resolve_codex(
    matching_proc: Option<&TerminalProcessInfo>,
    saved_session_id: Option<&str>,
) -> Option<String> {
    if let Some(proc) = matching_proc
        && let Some(id) = extract_codex_resume_id(&proc.argv)
    {
        return Some(id);
    }
    saved_session_id.map(str::to_owned)
}

pub fn detect_process_provider(proc: &TerminalProcessInfo) -> Option<&'static str> {
    let base = strip_exe_suffix(path_basename(&proc.executable));
    if let Some(provider) = match_agent_token(&base) {
        return Some(provider);
    }
    if matches!(base.as_str(), "node" | "bun" | "deno") {
        let script = proc.argv.iter().skip(1).find(|arg| !arg.starts_with('-'))?;
        return detect_js_wrapper_provider(script);
    }
    None
}

fn detect_js_wrapper_provider(script: &str) -> Option<&'static str> {
    let lower = script.replace('\\', "/").to_ascii_lowercase();
    if lower.contains("/@anthropic-ai/claude-code/") {
        return Some("claude");
    }
    if lower.contains("/@openai/codex/") {
        return Some("codex");
    }
    let name = strip_exe_suffix(path_basename(&lower));
    match_agent_token(&name)
}

fn match_agent_token(lower_no_exe: &str) -> Option<&'static str> {
    match lower_no_exe {
        "claude" | "claude-code" => Some("claude"),
        "codex" => Some("codex"),
        "agy" | "antigravity" => Some("antigravity"),
        _ => None,
    }
}

#[allow(dead_code)]
pub fn is_shell_executable(exe: &str) -> bool {
    let base = strip_exe_suffix(path_basename(exe));
    matches!(
        base.as_str(),
        "sh" | "bash"
            | "zsh"
            | "fish"
            | "dash"
            | "ash"
            | "ksh"
            | "mksh"
            | "csh"
            | "tcsh"
            | "nu"
            | "cmd"
            | "powershell"
            | "pwsh"
    )
}

fn path_basename(raw: &str) -> &str {
    raw.rsplit(['/', '\\']).next().unwrap_or(raw)
}

fn strip_exe_suffix(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    lower
        .strip_suffix(".exe")
        .map(str::to_owned)
        .unwrap_or(lower)
}

fn extract_flag_value(
    argv: &[String],
    exact_flags: &[&str],
    prefix_flags: &[&str],
) -> Option<String> {
    let mut iter = argv.iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        if exact_flags.contains(&arg.as_str()) {
            let value = iter.next()?;
            return valid_session_id(value).then(|| value.clone());
        }
        for prefix in prefix_flags {
            if let Some(value) = arg.strip_prefix(prefix) {
                return valid_session_id(value).then(|| value.to_owned());
            }
        }
    }
    None
}

fn extract_codex_resume_id(argv: &[String]) -> Option<String> {
    if let Some(id) = extract_flag_value(argv, &["--resume"], &["--resume="]) {
        return Some(id);
    }
    let mut iter = argv.iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "resume" {
            for next in iter {
                if next == "--last" || next == "-l" || next == "--all" {
                    return None;
                }
                if next.starts_with('-') {
                    continue;
                }
                return valid_session_id(next).then(|| next.clone());
            }
            return None;
        }
    }
    None
}

fn is_absolute_path(path: &str) -> bool {
    if path.starts_with('/') {
        return true;
    }
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

#[cfg(test)]
mod tests {
    use super::*;
    use corvid_plugin_sdk::{
        ExecutionContextEntrySummary, HostConnection, HostInfo, ProgramPhase, ProgramStatusSummary,
        ProgramWaitKind, ReportedDirectorySummary, TerminalKey,
    };

    fn make_local_host(host_id: Uuid, epoch: Uuid) -> HostInfo {
        HostInfo {
            host_id,
            label: "local".to_owned(),
            epoch: Some(epoch),
            sequence: 1,
            connection: HostConnection::Ready,
        }
    }

    fn make_remote_host(host_id: Uuid, epoch: Uuid) -> HostInfo {
        HostInfo {
            host_id,
            label: "remote-box".to_owned(),
            epoch: Some(epoch),
            sequence: 1,
            connection: HostConnection::Ready,
        }
    }

    fn make_term(
        host_id: Uuid,
        epoch: Uuid,
        pane_id: Uuid,
        proc: Option<TerminalProcessInfo>,
        status: Option<(&str, &str)>,
        cwd: Option<&str>,
    ) -> TerminalInfo {
        TerminalInfo {
            key: TerminalKey {
                host_id,
                epoch,
                pane_id,
            },
            workspace_id: Uuid::new_v4(),
            tab_id: Uuid::new_v4(),
            terminal_id: Some(Uuid::new_v4()),
            workspace_label: None,
            pane_title: None,
            is_live: true,
            program_status: status.map(|(app, title)| ProgramStatusSummary {
                app: app.to_owned(),
                phase: ProgramPhase::Idle,
                wait_kind: ProgramWaitKind::Unspecified,
                progress: None,
                title: title.to_owned(),
                message: String::new(),
                osc_7501: true,
                session_id: None,
            }),
            program_resume: None,
            reported_directory: cwd.map(|path| ReportedDirectorySummary {
                host: None,
                path: path.to_owned(),
            }),
            execution_context: Vec::new(),
            user_vars: Vec::new(),
            program_status_observed_unix_ms: None,
            last_input_unix_ms: None,
            last_notification: None,
            process: proc,
        }
    }

    #[test]
    fn detects_agents_and_js_wrappers_and_shells() {
        let claude = TerminalProcessInfo {
            pid: 100,
            executable: "claude.exe".to_owned(),
            argv: vec!["claude.exe".to_owned()],
            cwd: None,
        };
        assert_eq!(detect_process_provider(&claude), Some("claude"));

        let node_claude = TerminalProcessInfo {
            pid: 101,
            executable: "node".to_owned(),
            argv: vec![
                "node".to_owned(),
                "/opt/lib/node_modules/@anthropic-ai/claude-code/cli.js".to_owned(),
            ],
            cwd: None,
        };
        assert_eq!(detect_process_provider(&node_claude), Some("claude"));

        let node_codex = TerminalProcessInfo {
            pid: 102,
            executable: "bun".to_owned(),
            argv: vec![
                "bun".to_owned(),
                "/opt/lib/node_modules/@openai/codex/bin/codex.js".to_owned(),
            ],
            cwd: None,
        };
        assert_eq!(detect_process_provider(&node_codex), Some("codex"));

        let agy = TerminalProcessInfo {
            pid: 103,
            executable: "agy".to_owned(),
            argv: vec!["agy".to_owned()],
            cwd: None,
        };
        assert_eq!(detect_process_provider(&agy), Some("antigravity"));

        assert!(is_shell_executable("bash"));
        assert!(is_shell_executable("pwsh.exe"));
        assert!(!is_shell_executable("claude"));
    }

    #[test]
    fn claude_argv_saved_session_dedup_and_clear() {
        let catalog = ProviderCatalog::default();
        let mut engine = AgentStateEngine::default();
        let mut tracker = PaneResumeTracker::default();
        let host = Uuid::new_v4();
        let epoch = Uuid::new_v4();
        let pane = Uuid::new_v4();

        let host_ev = HubEvent::HostStateChanged(make_local_host(host, epoch));
        let term = make_term(
            host,
            epoch,
            pane,
            Some(TerminalProcessInfo {
                pid: 4242,
                executable: "claude".to_owned(),
                argv: vec![
                    "claude".to_owned(),
                    "--session-id".to_owned(),
                    "ses_claude_42".to_owned(),
                ],
                cwd: Some("/work/app".to_owned()),
            }),
            Some(("claude", "Working")),
            None,
        );
        let events = vec![host_ev, HubEvent::TerminalUpserted(term.clone())];
        engine.apply_hub_events_with_catalog(&events, &catalog, 1_000);
        let actions = tracker.plan_updates(&events, &engine, &catalog);
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            PaneResumeAction::Register(req) => {
                assert_eq!(req.host_id, Some(host));
                assert_eq!(req.argv, vec!["claude", "--resume", "ses_claude_42"]);
                assert_eq!(req.cwd.as_deref(), Some("/work/app"));
                assert!(req.cwd_required);
                assert_eq!(req.owner_pid, Some(4242));
            }
            _ => panic!("expected Register action"),
        }
        tracker.commit_action(&actions[0]);

        // Same event deduplicates to no action.
        assert!(
            tracker
                .plan_updates(&[HubEvent::TerminalUpserted(term)], &engine, &catalog)
                .is_empty()
        );

        // Verified SavedSession fallback (e.g., from OSC 7501 session= or SetUserVar)
        // resolves when argv has no session flags.
        let pane2 = Uuid::new_v4();
        let mut term2 = make_term(
            host,
            epoch,
            pane2,
            Some(TerminalProcessInfo {
                pid: 4243,
                executable: "claude".to_owned(),
                argv: vec!["claude".to_owned()],
                cwd: Some("/work/saved".to_owned()),
            }),
            Some(("claude", "Working")),
            None,
        );
        if let Some(status) = term2.program_status.as_mut() {
            status.session_id = Some("ses_saved_43".to_owned());
        }
        let ev2 = vec![HubEvent::TerminalUpserted(term2)];
        engine.apply_hub_events_with_catalog(&ev2, &catalog, 2_000);
        let actions2 = tracker.plan_updates(&ev2, &engine, &catalog);
        assert_eq!(actions2.len(), 1);
        match &actions2[0] {
            PaneResumeAction::Register(req) => {
                assert_eq!(req.argv, vec!["claude", "--resume", "ses_saved_43"]);
                assert_eq!(req.cwd.as_deref(), Some("/work/saved"));
            }
            _ => panic!("expected Register action"),
        }

        // Returning to shell with no program_status emits Clear.
        let shell_term = make_term(
            host,
            epoch,
            pane,
            Some(TerminalProcessInfo {
                pid: 1000,
                executable: "zsh".to_owned(),
                argv: vec!["-zsh".to_owned()],
                cwd: Some("/work/app".to_owned()),
            }),
            None,
            None,
        );
        let clear_ev = vec![HubEvent::TerminalUpserted(shell_term)];
        engine.apply_hub_events_with_catalog(&clear_ev, &catalog, 3_000);
        let clear_actions = tracker.plan_updates(&clear_ev, &engine, &catalog);
        assert_eq!(clear_actions.len(), 1);
        assert!(matches!(clear_actions[0], PaneResumeAction::Clear(_)));
        tracker.commit_action(&clear_actions[0]);
        assert!(
            tracker
                .plan_updates(&clear_ev, &engine, &catalog)
                .is_empty()
        );
    }

    #[test]
    fn antigravity_and_codex_argv_and_saved_session_resolution() {
        let catalog = ProviderCatalog::default();
        let mut engine = AgentStateEngine::default();
        let mut tracker = PaneResumeTracker::default();
        let host = Uuid::new_v4();
        let epoch = Uuid::new_v4();

        engine.apply_hub_events_with_catalog(
            &[HubEvent::HostStateChanged(make_local_host(host, epoch))],
            &catalog,
            1_000,
        );

        // 1. Antigravity `--conversation` argv resolves without any disk lookup.
        let pane_agy_flag = Uuid::new_v4();
        let ev_agy_flag = vec![HubEvent::TerminalUpserted(make_term(
            host,
            epoch,
            pane_agy_flag,
            Some(TerminalProcessInfo {
                pid: 500,
                executable: "agy".to_owned(),
                argv: vec![
                    "agy".to_owned(),
                    "--conversation".to_owned(),
                    "conv-flag-1".to_owned(),
                ],
                cwd: Some("/work/my repo".to_owned()),
            }),
            Some(("agy", "Working")),
            None,
        ))];
        engine.apply_hub_events_with_catalog(&ev_agy_flag, &catalog, 1_001);
        let agy_actions = tracker.plan_updates(&ev_agy_flag, &engine, &catalog);
        assert_eq!(agy_actions.len(), 1);
        match &agy_actions[0] {
            PaneResumeAction::Register(req) => {
                assert_eq!(req.argv, vec!["agy", "--resume", "conv-flag-1"]);
                assert_eq!(req.cwd.as_deref(), Some("/work/my repo"));
            }
            _ => panic!("expected Register action"),
        }

        // 2. Antigravity without argv or SavedSession produces no action.
        let pane_agy_plain = Uuid::new_v4();
        let ev_agy_plain = vec![HubEvent::TerminalUpserted(make_term(
            host,
            epoch,
            pane_agy_plain,
            Some(TerminalProcessInfo {
                pid: 501,
                executable: "agy".to_owned(),
                argv: vec!["agy".to_owned()],
                cwd: Some("/work/my repo".to_owned()),
            }),
            Some(("agy", "Plain Chat")),
            None,
        ))];
        engine.apply_hub_events_with_catalog(&ev_agy_plain, &catalog, 1_002);
        assert!(
            tracker
                .plan_updates(&ev_agy_plain, &engine, &catalog)
                .is_empty()
        );

        // 3. Codex `resume --full-auto <id>` extracts `<id>`, while `resume --last` is ignored.
        let pane_codex = Uuid::new_v4();
        let ev_codex = vec![HubEvent::TerminalUpserted(make_term(
            host,
            epoch,
            pane_codex,
            Some(TerminalProcessInfo {
                pid: 600,
                executable: "codex".to_owned(),
                argv: vec![
                    "codex".to_owned(),
                    "resume".to_owned(),
                    "--full-auto".to_owned(),
                    "thr-explicit".to_owned(),
                ],
                cwd: Some("/work/codex".to_owned()),
            }),
            Some(("codex", "Codex Task")),
            None,
        ))];
        engine.apply_hub_events_with_catalog(&ev_codex, &catalog, 1_003);
        let codex_actions = tracker.plan_updates(&ev_codex, &engine, &catalog);
        assert_eq!(codex_actions.len(), 1);
        match &codex_actions[0] {
            PaneResumeAction::Register(req) => {
                assert_eq!(req.argv, vec!["codex", "resume", "thr-explicit"]);
            }
            _ => panic!("expected Register action"),
        }

        // 4. Codex verified SavedSession fallback resolves when argv has no session id.
        let pane_codex_saved = Uuid::new_v4();
        let mut codex_saved_term = make_term(
            host,
            epoch,
            pane_codex_saved,
            Some(TerminalProcessInfo {
                pid: 601,
                executable: "codex".to_owned(),
                argv: vec!["codex".to_owned()],
                cwd: Some("/work/codex".to_owned()),
            }),
            Some(("codex", "Saved Task")),
            None,
        );
        if let Some(status) = codex_saved_term.program_status.as_mut() {
            status.session_id = Some("thr-saved".to_owned());
        }
        let ev_codex_saved = vec![HubEvent::TerminalUpserted(codex_saved_term)];
        engine.apply_hub_events_with_catalog(&ev_codex_saved, &catalog, 1_004);
        let codex_saved_actions = tracker.plan_updates(&ev_codex_saved, &engine, &catalog);
        assert_eq!(codex_saved_actions.len(), 1);
        match &codex_saved_actions[0] {
            PaneResumeAction::Register(req) => {
                assert_eq!(req.argv, vec!["codex", "resume", "thr-saved"]);
            }
            _ => panic!("expected Register action"),
        }

        assert_eq!(
            extract_codex_resume_id(&["codex".into(), "resume".into(), "--last".into()]),
            None
        );
    }

    #[test]
    fn nested_remote_skips_tracking_and_child_tool_keeps_registration() {
        let catalog = ProviderCatalog::default();
        let mut engine = AgentStateEngine::default();
        let mut tracker = PaneResumeTracker::default();

        let remote_host = Uuid::new_v4();
        let remote_epoch = Uuid::new_v4();
        let remote_pane = Uuid::new_v4();
        engine.apply_hub_events_with_catalog(
            &[HubEvent::HostStateChanged(make_remote_host(
                remote_host,
                remote_epoch,
            ))],
            &catalog,
            1_000,
        );

        // Remote host supports in-band argv resolution.
        let remote_argv_ev = vec![HubEvent::TerminalUpserted(make_term(
            remote_host,
            remote_epoch,
            remote_pane,
            Some(TerminalProcessInfo {
                pid: 778,
                executable: "claude".to_owned(),
                argv: vec![
                    "claude".to_owned(),
                    "--resume".to_owned(),
                    "remote_ses".to_owned(),
                ],
                cwd: Some("/remote".to_owned()),
            }),
            Some(("claude", "Remote")),
            None,
        ))];
        engine.apply_hub_events_with_catalog(&remote_argv_ev, &catalog, 1_002);
        let actions = tracker.plan_updates(&remote_argv_ev, &engine, &catalog);
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            PaneResumeAction::Register(req) => {
                assert_eq!(req.argv, vec!["claude", "--resume", "remote_ses"]);
            }
            _ => panic!("expected Register action"),
        }
        tracker.commit_action(&actions[0]);

        // Nested remote (ssh) execution context skips tracking.
        let ssh_pane = Uuid::new_v4();
        let mut ssh_term = make_term(
            remote_host,
            remote_epoch,
            ssh_pane,
            Some(TerminalProcessInfo {
                pid: 779,
                executable: "claude".to_owned(),
                argv: vec![
                    "claude".to_owned(),
                    "--resume".to_owned(),
                    "ssh_ses".to_owned(),
                ],
                cwd: Some("/ssh".to_owned()),
            }),
            Some(("claude", "SSH")),
            None,
        );
        ssh_term.execution_context = vec![ExecutionContextEntrySummary {
            id: "ssh-1".to_owned(),
            kind: "ssh".to_owned(),
            user: Some("alice".to_owned()),
            host: Some("other-box".to_owned()),
            container: None,
        }];
        let ssh_ev = vec![HubEvent::TerminalUpserted(ssh_term)];
        engine.apply_hub_events_with_catalog(&ssh_ev, &catalog, 1_003);
        assert!(tracker.plan_updates(&ssh_ev, &engine, &catalog).is_empty());

        // Child tool (`git`) while program_status still reports `claude` keeps registration
        // and does NOT overwrite owner_pid with git's PID.
        let git_ev = vec![HubEvent::TerminalUpserted(make_term(
            remote_host,
            remote_epoch,
            remote_pane,
            Some(TerminalProcessInfo {
                pid: 9999,
                executable: "git".to_owned(),
                argv: vec!["git".to_owned(), "status".to_owned()],
                cwd: Some("/remote".to_owned()),
            }),
            Some(("claude", "Remote")),
            None,
        ))];
        engine.apply_hub_events_with_catalog(&git_ev, &catalog, 1_004);
        assert!(tracker.plan_updates(&git_ev, &engine, &catalog).is_empty());
        assert_eq!(
            tracker
                .registered
                .get(&(remote_host, remote_epoch, remote_pane))
                .and_then(|r| r.owner_pid),
            Some(778)
        );
    }
}
