use std::collections::BTreeMap;

use corvid_protocol::user_vars::{MAX_USER_VARS, parse_set_user_var};
use corvid_protocol::wire::UserVar;

use super::framer::OscFramer;

const FRAME_LIMIT: usize = 512;

#[derive(Clone, Copy)]
pub(super) enum Event {
    Osc,
    Reset,
}

pub(super) struct UserVars {
    framer: OscFramer<(String, Option<String>)>,
    vars: BTreeMap<String, String>,
}

impl Default for UserVars {
    fn default() -> Self {
        Self {
            framer: OscFramer::with_limit(FRAME_LIMIT),
            vars: BTreeMap::new(),
        }
    }
}

impl UserVars {
    pub(super) fn advance(&mut self, bytes: &[u8], event: Option<Event>) {
        let osc = matches!(event, Some(Event::Osc));
        let (prefix, suffix) = self.framer.advance(bytes, osc, |body| {
            let raw = std::str::from_utf8(body).ok()?;
            let rest = raw.strip_prefix("1337;SetUserVar=")?;
            parse_set_user_var(rest)
        });
        if let Some(cmd) = prefix {
            self.apply(cmd);
        }
        if let Some(cmd) = suffix {
            self.apply(cmd);
        }
        if matches!(event, Some(Event::Reset)) {
            self.framer.reset();
            self.vars.clear();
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
