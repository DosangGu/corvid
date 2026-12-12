use std::collections::{BTreeMap, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use sha2::{Digest, Sha256};

use super::framer::OscFramer;

/// Environment variable set by Corvid for each PTY supporting OSC 7577.
pub const PROGRAM_RESUME_TOKEN_ENV: &str = "OSC7577_TOKEN";

/// Maximum total OSC 7577 sequence length accepted by the framer.
/// The specification requires accepting at least 2048 bytes.
const FRAME_LIMIT: usize = 4096;
/// Maximum number of `argv` elements accepted (spec minimum is 64).
pub const MAX_PROGRAM_RESUME_ARGV: usize = 64;
const MAX_RECORDS: usize = 16;
const MAX_LAST_TIMES: usize = 64;
const MAX_PENDING_EVENTS: usize = 64;
const TIME_WINDOW_SECS: u64 = 60;
const KNOWN_KEYS: &[&str] = &["pid", "time", "argv", "cwd", "clear", "need", "mac"];

const B64_INDIFFERENT: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(false),
);

#[derive(Clone, Copy)]
pub(super) enum Event {
    Osc,
    Reset,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProgramResumeRecord {
    pub pid: u32,
    pub reported_unix_secs: u64,
    pub argv: Vec<String>,
    pub cwd: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProgramResumeEvent {
    Reported(ProgramResumeRecord),
    Cleared { pid: u32, reported_unix_secs: u64 },
    Rejected { pid: u32, reported_unix_secs: u64 },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProgramResumeHandoff {
    pub token: Option<String>,
    pub records: Vec<ProgramResumeRecord>,
    pub last_times: Vec<(u32, u64)>,
}

enum Parsed {
    Report(ProgramResumeRecord),
    Clear { pid: u32, time: u64 },
    Reject { pid: u32, time: u64 },
}

pub(super) struct ProgramResumes {
    framer: OscFramer<Vec<u8>>,
    token: Option<String>,
    records: Vec<ProgramResumeRecord>,
    last_times: BTreeMap<u32, u64>,
    events: VecDeque<ProgramResumeEvent>,
    #[cfg(test)]
    now_override: Option<u64>,
    #[cfg(test)]
    windows_override: Option<bool>,
}

impl Default for ProgramResumes {
    fn default() -> Self {
        Self {
            framer: OscFramer::with_limit(FRAME_LIMIT),
            token: None,
            records: Vec::new(),
            last_times: BTreeMap::new(),
            events: VecDeque::new(),
            #[cfg(test)]
            now_override: None,
            #[cfg(test)]
            windows_override: None,
        }
    }
}

impl ProgramResumes {
    pub(super) fn set_token(&mut self, token: Option<String>) {
        self.token = token.filter(|value| valid_program_resume_token(value));
    }

    #[cfg(test)]
    pub(super) fn set_clock_for_test(&mut self, now_unix_secs: Option<u64>) {
        self.now_override = now_unix_secs;
    }

    #[cfg(test)]
    fn set_windows_for_test(&mut self, windows: Option<bool>) {
        self.windows_override = windows;
    }

    fn is_windows(&self) -> bool {
        #[cfg(test)]
        if let Some(windows) = self.windows_override {
            return windows;
        }
        cfg!(windows)
    }

    pub(super) fn advance(&mut self, bytes: &[u8], event: Option<Event>) {
        let osc = matches!(event, Some(Event::Osc));
        let (prefix, suffix) = self.framer.advance(bytes, osc, |body| {
            body.strip_prefix(b"7577;").map(|rest| rest.to_vec())
        });
        if let Some(raw) = prefix {
            self.apply_raw(&raw);
        }
        if let Some(raw) = suffix {
            self.apply_raw(&raw);
        }
        // Per OSC 7577 rev 0.6, terminal resets (RIS, DECSTR, etc.) are not
        // token-protected and MUST NOT remove accepted resume records.
        // Only clear the partial OSC frame buffer.
        if matches!(event, Some(Event::Reset)) {
            self.framer.reset();
        }
    }

    pub(super) fn records(&self) -> Vec<ProgramResumeRecord> {
        self.records.clone()
    }

    pub(super) fn take_events(&mut self) -> Vec<ProgramResumeEvent> {
        self.events.drain(..).collect()
    }

    pub(super) fn export_handoff(&self) -> ProgramResumeHandoff {
        ProgramResumeHandoff {
            token: self.token.clone(),
            records: self.records.clone(),
            last_times: self
                .last_times
                .iter()
                .map(|(&pid, &time)| (pid, time))
                .collect(),
        }
    }

    pub(super) fn from_handoff(handoff: ProgramResumeHandoff) -> Self {
        let mut resumes = Self::default();
        resumes.set_token(handoff.token);
        resumes.records = handoff.records.into_iter().take(MAX_RECORDS).collect();
        for (pid, time) in handoff.last_times.into_iter().take(MAX_LAST_TIMES) {
            resumes.last_times.insert(pid, time);
        }
        resumes
    }

    fn current_unix_secs(&self) -> Option<u64> {
        #[cfg(test)]
        if let Some(now) = self.now_override {
            return Some(now);
        }
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|duration| duration.as_secs())
    }

    fn apply_raw(&mut self, raw: &[u8]) {
        let Some(token) = self.token.as_deref() else {
            return;
        };
        let Some(now) = self.current_unix_secs() else {
            return;
        };
        let Some(parsed) = parse_body(raw, token, now, &self.last_times, self.is_windows()) else {
            return;
        };
        match parsed {
            Parsed::Report(record) => {
                self.record_last_time(record.pid, record.reported_unix_secs);
                if let Some(existing) = self.records.iter_mut().find(|item| item.pid == record.pid)
                {
                    *existing = record.clone();
                } else {
                    if self.records.len() >= MAX_RECORDS {
                        self.records.remove(0);
                    }
                    self.records.push(record.clone());
                }
                self.push_event(ProgramResumeEvent::Reported(record));
            }
            Parsed::Clear { pid, time } => {
                self.record_last_time(pid, time);
                self.records.retain(|item| item.pid != pid);
                self.push_event(ProgramResumeEvent::Cleared {
                    pid,
                    reported_unix_secs: time,
                });
            }
            Parsed::Reject { pid, time } => {
                self.records.retain(|item| item.pid != pid);
                self.push_event(ProgramResumeEvent::Rejected {
                    pid,
                    reported_unix_secs: time,
                });
            }
        }
    }

    fn record_last_time(&mut self, pid: u32, time: u64) {
        if !self.last_times.contains_key(&pid)
            && self.last_times.len() >= MAX_LAST_TIMES
            && let Some((&oldest_pid, _)) = self.last_times.iter().min_by_key(|(_, ts)| **ts)
        {
            self.last_times.remove(&oldest_pid);
        }
        self.last_times.insert(pid, time);
    }

    fn push_event(&mut self, event: ProgramResumeEvent) {
        if self.events.len() >= MAX_PENDING_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }
}

/// Validates an `OSC7577_TOKEN` per rev 0.6: 22..=64 bytes of `[A-Za-z0-9_-]`.
pub fn valid_program_resume_token(token: &str) -> bool {
    (22..=64).contains(&token.len())
        && token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// Validates whether a decoded `argv[0]` is a bare command name or absolute path.
pub fn valid_program_resume_argv0(program: &str, windows: bool) -> bool {
    if program.is_empty() || program.chars().any(char::is_control) {
        return false;
    }
    if is_absolute_path(program, windows) {
        return true;
    }
    is_bare_command(program, windows) && !program.starts_with('-')
}

/// Validates whether a decoded path is absolute per OSC 7577 rev 0.6 platform rules.
pub fn is_absolute_path(path: &str, windows: bool) -> bool {
    if path.is_empty() || path.chars().any(char::is_control) {
        return false;
    }
    if windows {
        let bytes = path.as_bytes();
        // Drive letter: C:\... or C:/...
        if bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/')
        {
            return true;
        }
        // Network share: \\server\share...
        if let Some(rest) = path.strip_prefix("\\\\") {
            let mut parts = rest.split(['\\', '/']);
            let server = parts.next().unwrap_or("");
            let share = parts.next().unwrap_or("");
            return !server.is_empty() && !share.is_empty();
        }
        false
    } else {
        path.starts_with('/')
    }
}

fn is_bare_command(name: &str, windows: bool) -> bool {
    if name.is_empty() {
        return false;
    }
    if windows {
        let bytes = name.as_bytes();
        let has_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
        !name.contains('/') && !name.contains('\\') && !has_drive
    } else {
        !name.contains('/')
    }
}

fn parse_body(
    raw: &[u8],
    token: &str,
    now_unix_secs: u64,
    last_times: &BTreeMap<u32, u64>,
    windows: bool,
) -> Option<Parsed> {
    let body = std::str::from_utf8(raw).ok()?;
    if body == "?" || body.bytes().any(|byte| byte.is_ascii_control()) {
        return None;
    }

    // 1. Verify `mac` is the last key and matches SHA-256(head + ":" + token)
    // before decoding or validating any other key. Failure => Ignored.
    let (head, mac_hex) = body.rsplit_once(":mac=")?;
    let expected_mac = decode_lower_hex_32(mac_hex)?;
    let computed_mac = compute_mac_bytes(head.as_bytes(), token.as_bytes());
    if !constant_time_eq(&expected_mac, &computed_mac) {
        return None;
    }

    // Reject/ignore any earlier `mac` key in `head` (spec: `mac` MUST be last).
    let mut time_values = Vec::new();
    let mut pid_values = Vec::new();
    for pair in head.split(':') {
        if let Some((key, value)) = pair.split_once('=') {
            if key == "mac" {
                return None;
            }
            if key == "time" {
                time_values.push(value);
            } else if key == "pid" {
                pid_values.push(value);
            }
        }
    }

    // 2. Verify `time` BEFORE rejecting anything else. Failure => Ignored.
    let raw_time = match time_values.as_slice() {
        [single] => *single,
        [] => return None,
        // Duplicate `time` key: check if any is valid; if duplicate keys exist,
        // strict parser rejects only if there is a usable owner `pid` and valid time.
        [first, ..] => *first,
    };
    let time = parse_positive_u64(raw_time)?;
    if now_unix_secs.abs_diff(time) > TIME_WINDOW_SECS {
        return None;
    }

    // Extract usable owning `pid` (if uniquely parseable as u32 >= 1).
    // Spec: "A report with no usable pid has no owner, so there is nothing to remove."
    let owner_pid = match pid_values.as_slice() {
        [single] => parse_positive_u32(single),
        _ => None,
    };

    // Monotonic timestamp check per owning pid. Earlier time => Ignored.
    if let Some(pid) = owner_pid
        && last_times.get(&pid).is_some_and(|&prev| time < prev)
    {
        return None;
    }

    // 3. Strict parsing of all pairs and semantic checks.
    // From this point on, any failure => Rejected(owner_pid) if owner_pid exists,
    // or Ignored (no-op) if there is no usable owner_pid.
    match parse_verified_pairs(head, time, windows) {
        Ok(parsed) => Some(parsed),
        Err(()) => owner_pid.map(|pid| Parsed::Reject { pid, time }),
    }
}

fn parse_verified_pairs(head: &str, time: u64, windows: bool) -> Result<Parsed, ()> {
    let mut pairs: BTreeMap<&str, &str> = BTreeMap::new();
    for pair in head.split(':') {
        let (key, value) = pair.split_once('=').ok_or(())?;
        if !valid_key(key) || !valid_value(value) {
            return Err(());
        }
        if pairs.insert(key, value).is_some() {
            return Err(());
        }
    }

    let pid = pairs
        .get("pid")
        .and_then(|value| parse_positive_u32(value))
        .ok_or(())?;
    if !pairs.contains_key("time") {
        return Err(());
    }

    if let Some(&need) = pairs.get("need") {
        if need.is_empty() {
            return Err(());
        }
        for required_key in need.split(',') {
            if required_key.is_empty() || !KNOWN_KEYS.contains(&required_key) {
                return Err(());
            }
        }
    }

    let has_argv = pairs.contains_key("argv");
    let has_clear = pairs.contains_key("clear");
    if has_argv == has_clear {
        return Err(());
    }

    if let Some(&clear) = pairs.get("clear") {
        if clear != "1" {
            return Err(());
        }
        if let Some(&cwd_raw) = pairs.get("cwd") {
            let cwd = decode_b64_text(cwd_raw)?;
            if !is_absolute_path(&cwd, windows) {
                return Err(());
            }
        }
        return Ok(Parsed::Clear { pid, time });
    }

    let argv_raw = *pairs.get("argv").ok_or(())?;
    if argv_raw.is_empty() {
        return Err(());
    }
    let mut argv = Vec::new();
    for part in argv_raw.split(',') {
        if argv.len() >= MAX_PROGRAM_RESUME_ARGV {
            return Err(());
        }
        if part.is_empty() {
            argv.push(String::new());
        } else {
            argv.push(decode_b64_text(part)?);
        }
    }
    let first = argv.first().ok_or(())?;
    if !valid_program_resume_argv0(first, windows) {
        return Err(());
    }

    let cwd = match pairs.get("cwd") {
        Some(&cwd_raw) => {
            if cwd_raw.is_empty() {
                return Err(());
            }
            let decoded = decode_b64_text(cwd_raw)?;
            if !is_absolute_path(&decoded, windows) {
                return Err(());
            }
            Some(decoded)
        }
        None => None,
    };

    Ok(Parsed::Report(ProgramResumeRecord {
        pid,
        reported_unix_secs: time,
        argv,
        cwd,
    }))
}

fn valid_key(key: &str) -> bool {
    !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_lowercase())
}

fn valid_value(value: &str) -> bool {
    value.bytes().all(|byte| {
        byte.is_ascii_alphanumeric()
            || matches!(byte, b'_' | b'.' | b',' | b'+' | b'/' | b'=' | b'-')
    })
}

fn parse_positive_u64(value: &str) -> Option<u64> {
    let first = *value.as_bytes().first()?;
    if !(b'1'..=b'9').contains(&first) || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse::<u64>().ok()
}

fn parse_positive_u32(value: &str) -> Option<u32> {
    let first = *value.as_bytes().first()?;
    if !(b'1'..=b'9').contains(&first) || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse::<u32>().ok()
}

fn decode_b64_text(encoded: &str) -> Result<String, ()> {
    // Spec: "Padding is optional. An element that has padding MUST have the correct amount."
    if encoded.contains('=') && !encoded.len().is_multiple_of(4) {
        return Err(());
    }
    let bytes = B64_INDIFFERENT.decode(encoded).map_err(|_| ())?;
    let text = String::from_utf8(bytes).map_err(|_| ())?;
    if text.chars().any(char::is_control) {
        return Err(());
    }
    Ok(text)
}

fn decode_lower_hex_32(raw: &str) -> Option<[u8; 32]> {
    let bytes = raw.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (index, &[hi_byte, lo_byte]) in bytes.as_chunks::<2>().0.iter().enumerate() {
        let hi = decode_lower_hex_nibble(hi_byte)?;
        let lo = decode_lower_hex_nibble(lo_byte)?;
        out[index] = (hi << 4) | lo;
    }
    Some(out)
}

fn decode_lower_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

fn compute_mac_bytes(head: &[u8], token: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(head);
    hasher.update(b":");
    hasher.update(token);
    hasher.finalize().into()
}

fn constant_time_eq(left: &[u8; 32], right: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Formats a complete OSC 7577 rev 0.6 sequence signed with `token`.
pub fn format_program_resume_osc(head: &str, token: &str) -> String {
    let digest = compute_mac_bytes(head.as_bytes(), token.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        write!(&mut hex, "{byte:02x}").expect("hex formatting cannot fail");
    }
    format!("\x1b]7577;{head}:mac={hex}\x1b\\")
}

#[cfg(test)]
pub(crate) fn sign_for_test(head: &str, token: &str) -> String {
    format_program_resume_osc(head, token)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC_TOKEN: &str = "dummy-token-replace-me";
    const SPEC_TIME: u64 = 1_795_543_200;

    fn make_resumes(token: &str, now: u64) -> ProgramResumes {
        let mut resumes = ProgramResumes::default();
        resumes.set_token(Some(token.to_owned()));
        resumes.set_clock_for_test(Some(now));
        resumes
    }

    #[test]
    fn validates_all_published_rev_0_6_spec_vectors() {
        let mut resumes = make_resumes(SPEC_TOKEN, SPEC_TIME);
        resumes.set_windows_for_test(Some(false));

        // Spec Example 1: Neovim report
        let nvim = b"\x1b]7577;pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt:mac=9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b\x1b\\";
        let (head, tail) = nvim.split_at(nvim.len() - 1);
        resumes.advance(head, Some(Event::Osc));
        resumes.advance(tail, None);
        assert_eq!(
            resumes.records(),
            vec![ProgramResumeRecord {
                pid: 74877,
                reported_unix_secs: SPEC_TIME,
                argv: vec![
                    "nvim".into(),
                    "-S".into(),
                    "/home/user/.local/state/nvim/sessions/8f2c1d.vim".into(),
                ],
                cwd: None,
            }]
        );

        // Spec Example 1b: Neovim clear
        let clear = b"\x1b]7577;pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\x1b\\";
        let (head, tail) = clear.split_at(clear.len() - 1);
        resumes.advance(head, Some(Event::Osc));
        resumes.advance(tail, None);
        assert!(resumes.records().is_empty());

        // Spec Example 2: lazygit with cwd
        let lazygit = b"\x1b]7577;pid=74877:time=1795543200:argv=bGF6eWdpdA==:cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==:mac=35cb909805c380336efd3689a125acc774a9dec8422a1d21492ebec06ca758e1\x1b\\";
        let (head, tail) = lazygit.split_at(lazygit.len() - 1);
        resumes.advance(head, Some(Event::Osc));
        resumes.advance(tail, None);
        assert_eq!(
            resumes.records(),
            vec![ProgramResumeRecord {
                pid: 74877,
                reported_unix_secs: SPEC_TIME,
                argv: vec!["lazygit".into()],
                cwd: Some("/home/user/src/project".into()),
            }]
        );

        // Spec Example 3: resume-wrap ssh devbox
        let wrap = b"\x1b]7577;pid=90412:time=1795543200:argv=cmVzdW1lLXdyYXA=,c3No,ZGV2Ym94:mac=e76149d0ba54a83570ffab0583867dacdfa23928ba9d18604f0badea88b62b65\x1b\\";
        let (head, tail) = wrap.split_at(wrap.len() - 1);
        resumes.advance(head, Some(Event::Osc));
        resumes.advance(tail, None);
        assert_eq!(resumes.records().len(), 2);
        assert_eq!(
            resumes.records()[1],
            ProgramResumeRecord {
                pid: 90412,
                reported_unix_secs: SPEC_TIME,
                argv: vec!["resume-wrap".into(), "ssh".into(), "devbox".into()],
                cwd: None,
            }
        );
    }

    #[test]
    fn enforces_ignore_vs_reject_semantics_and_monotonic_time() {
        let mut resumes = make_resumes(SPEC_TOKEN, SPEC_TIME);

        // Seed valid record for pid 74877 at SPEC_TIME.
        let valid = sign_for_test("pid=74877:time=1795543200:argv=bnZpbQ==", SPEC_TOKEN);
        let bytes = valid.as_bytes();
        resumes.advance(&bytes[..bytes.len() - 1], Some(Event::Osc));
        resumes.advance(&bytes[bytes.len() - 1..], None);
        assert_eq!(resumes.records().len(), 1);
        assert_eq!(resumes.take_events().len(), 1);

        // Bad MAC => Ignored (existing record preserved, no events).
        let bad_mac = format!(
            "\x1b]7577;pid=74877:time=1795543200:argv=bnZpbQ==:mac={}\x07",
            "0".repeat(64)
        );
        resumes.advance(bad_mac.as_bytes(), Some(Event::Osc));
        assert_eq!(resumes.records().len(), 1);
        assert!(resumes.take_events().is_empty());

        // Missing time / out-of-window time / earlier monotonic time => Ignored.
        for head in [
            "pid=74877:argv=bnZpbQ==",
            "pid=74877:time=1000000000:argv=bnZpbQ==",
            "pid=74877:time=1795543199:argv=bnZpbQ==",
        ] {
            let seq = sign_for_test(head, SPEC_TOKEN);
            let b = seq.as_bytes();
            resumes.advance(&b[..b.len() - 1], Some(Event::Osc));
            resumes.advance(&b[b.len() - 1..], None);
            assert_eq!(resumes.records().len(), 1, "expected ignored for {head}");
            assert!(resumes.take_events().is_empty());
        }

        // Rejected reports (valid MAC + valid time, invalid payload) MUST remove owner's record.
        for head in [
            "pid=74877:time=1795543201:argv=Li9ydW4uc2g=", // ./run.sh (relative)
            "pid=74877:time=1795543201:argv=bnZpbQ==:clear=1", // both argv & clear
            "pid=74877:time=1795543201:argv=bnZpbQ==:cwd=cHJvamVjdA==", // relative cwd
            "pid=74877:time=1795543201:argv=bnZpbQ==:need=later", // unimplemented key
            "pid=74877:time=1795543201:argv=LXY=",         // bare command starts with '-'
        ] {
            // Re-seed valid record first.
            let seed = sign_for_test("pid=74877:time=1795543200:argv=bnZpbQ==", SPEC_TOKEN);
            let sb = seed.as_bytes();
            resumes.advance(&sb[..sb.len() - 1], Some(Event::Osc));
            resumes.advance(&sb[sb.len() - 1..], None);
            let _ = resumes.take_events();
            assert_eq!(resumes.records().len(), 1);

            let bad = sign_for_test(head, SPEC_TOKEN);
            let bb = bad.as_bytes();
            resumes.advance(&bb[..bb.len() - 1], Some(Event::Osc));
            resumes.advance(&bb[bb.len() - 1..], None);
            assert!(
                resumes.records().is_empty(),
                "expected rejected (record removed) for {head}"
            );
            assert_eq!(
                resumes.take_events(),
                vec![ProgramResumeEvent::Rejected {
                    pid: 74877,
                    reported_unix_secs: 1_795_543_201,
                }]
            );
        }
    }

    #[test]
    fn validates_windows_and_posix_path_rules_and_optional_base64_padding() {
        // Windows paths per spec rev 0.6
        assert!(is_absolute_path(r"C:\Users\me\code", true));
        assert!(is_absolute_path("C:/Users/me/code", true));
        assert!(is_absolute_path(r"\\server\share\code", true));
        assert!(!is_absolute_path(r"\code", true));
        assert!(!is_absolute_path("/code", true));
        assert!(!is_absolute_path("C:code", true));
        assert!(!is_absolute_path("/C:/Users/me/code", true));
        assert!(valid_program_resume_argv0("claude.exe", true));
        assert!(!valid_program_resume_argv0("C:claude.exe", true));
        assert!(!valid_program_resume_argv0("-flag", true));

        // POSIX paths
        assert!(is_absolute_path("/usr/bin/claude", false));
        assert!(!is_absolute_path("./claude", false));
        assert!(valid_program_resume_argv0("claude", false));
        assert!(!valid_program_resume_argv0("-claude", false));

        // Unpadded base64 accepted, bad padding rejected, empty non-first arg allowed
        let empty = BTreeMap::new();
        // "nvim" unpadded is "bnZpbQ"
        let head = "pid=42:time=1795543200:argv=bnZpbQ,,LVM";
        let mac = sign_for_test(head, SPEC_TOKEN);
        let raw = &mac.as_bytes()[7..mac.len() - 2];
        let parsed = parse_body(raw, SPEC_TOKEN, SPEC_TIME, &empty, false);
        assert!(matches!(
            parsed,
            Some(Parsed::Report(ProgramResumeRecord { argv, .. }))
                if argv == vec!["nvim", "", "-S"]
        ));

        // Wrong padding "bnZpbQ=" (len 7, contains '=') => Rejected
        let bad_pad = "pid=42:time=1795543200:argv=bnZpbQ=";
        let mac = sign_for_test(bad_pad, SPEC_TOKEN);
        let raw = &mac.as_bytes()[7..mac.len() - 2];
        assert!(matches!(
            parse_body(raw, SPEC_TOKEN, SPEC_TIME, &empty, false),
            Some(Parsed::Reject { pid: 42, .. })
        ));
    }

    #[test]
    fn ris_reset_preserves_accepted_records_and_token() {
        let mut resumes = make_resumes(SPEC_TOKEN, SPEC_TIME);
        let valid = sign_for_test("pid=74877:time=1795543200:argv=bnZpbQ==", SPEC_TOKEN);
        let bytes = valid.as_bytes();
        resumes.advance(&bytes[..bytes.len() - 1], Some(Event::Osc));
        resumes.advance(&bytes[bytes.len() - 1..], None);
        assert_eq!(resumes.records().len(), 1);

        resumes.advance(b"\x1bc", Some(Event::Reset));
        assert_eq!(resumes.records().len(), 1);
        assert_eq!(resumes.export_handoff().token.as_deref(), Some(SPEC_TOKEN));
    }
}
