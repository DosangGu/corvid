use std::collections::{BTreeMap, VecDeque};

use corvid_protocol::user_vars::{MAX_USER_VARS, parse_set_user_var};
use corvid_protocol::wire::UserVar;

const FRAME_LIMIT: usize = 512;

#[derive(Clone, Copy)]
pub(super) enum Event {
    Osc,
    Reset,
}

#[derive(Default)]
pub(super) struct UserVars {
    tail: VecDeque<u8>,
    awaiting_st: Option<(String, Option<String>)>,
    vars: BTreeMap<String, String>,
}

impl UserVars {
    pub(super) fn advance(&mut self, bytes: &[u8], event: Option<Event>) {
        if bytes.is_empty() {
            return;
        }
        if let Some(command) = self.awaiting_st.take()
            && bytes.first() == Some(&b'\\')
        {
            self.apply(command);
        }

        let bytes = &bytes[bytes.len().saturating_sub(FRAME_LIMIT)..];
        let excess = (self.tail.len() + bytes.len()).saturating_sub(FRAME_LIMIT);
        self.tail.drain(..excess);
        self.tail.extend(bytes);

        match event {
            Some(Event::Osc) => {
                let Some((command, complete)) = self.decode() else {
                    return;
                };
                if complete {
                    self.apply(command);
                } else {
                    self.awaiting_st = Some(command);
                }
            }
            Some(Event::Reset) => {
                self.awaiting_st = None;
                self.vars.clear();
            }
            None => {}
        }
    }

    pub(super) fn from_snapshot(vars: Vec<UserVar>) -> Self {
        let mut state = Self::default();
        for var in vars.into_iter().take(MAX_USER_VARS) {
            state.vars.insert(var.key, var.value);
        }
        state
    }

    pub(super) fn snapshot(&self) -> Vec<UserVar> {
        self.vars
            .iter()
            .map(|(key, value)| UserVar {
                key: key.clone(),
                value: value.clone(),
            })
            .collect()
    }

    fn decode(&mut self) -> Option<((String, Option<String>), bool)> {
        let (terminator, body) = self.tail.make_contiguous().split_last()?;
        let complete = match terminator {
            b'\x07' => true,
            b'\x1b' => false,
            _ => return None,
        };
        let start = body.iter().rposition(|byte| *byte == b'\x1b')?;
        let body = body[start..].strip_prefix(b"\x1b]")?;
        if body.len() + 4 > FRAME_LIMIT {
            return None;
        }
        let raw = std::str::from_utf8(body).ok()?;
        let rest = raw.strip_prefix("1337;SetUserVar=")?;
        let parsed = parse_set_user_var(rest)?;
        Some((parsed, complete))
    }

    fn apply(&mut self, (key, value): (String, Option<String>)) {
        match value {
            Some(val) => {
                if !self.vars.contains_key(&key) && self.vars.len() >= MAX_USER_VARS {
                    return;
                }
                self.vars.insert(key, val);
            }
            None => {
                self.vars.remove(&key);
            }
        }
    }
}
