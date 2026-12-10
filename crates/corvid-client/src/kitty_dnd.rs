use corvid_protocol::wire::TerminalDndRequest;

#[derive(Default)]
pub(crate) struct TuiKittyDnd {
    registered_mimes: Vec<String>,
}

impl TuiKittyDnd {
    pub(crate) fn sync_accept_mimes(&mut self, mimes: &[String]) -> Option<Vec<u8>> {
        let filtered: Vec<String> = mimes
            .iter()
            .filter(|mime| corvid_protocol::dnd::valid_dnd_mime(mime))
            .take(corvid_protocol::dnd::MAX_DND_MIMES)
            .cloned()
            .collect();
        if filtered == self.registered_mimes {
            return None;
        }
        self.registered_mimes = filtered;
        if self.registered_mimes.is_empty() {
            Some(b"\x1b]72;t=A\x1b\\".to_vec())
        } else {
            Some(format!("\x1b]72;t=a;{}\x1b\\", self.registered_mimes.join(" ")).into_bytes())
        }
    }

    pub(crate) fn relay_request(&self, request: &TerminalDndRequest) -> Vec<u8> {
        corvid_protocol::dnd::encode_dnd_request(request)
    }

    pub(crate) fn clear(&mut self) -> &'static [u8] {
        if self.registered_mimes.is_empty() {
            b""
        } else {
            self.registered_mimes.clear();
            b"\x1b]72;t=A\x1b\\"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syncs_accept_mimes_and_clears_on_empty_or_switch() {
        let mut dnd = TuiKittyDnd::default();
        assert_eq!(dnd.sync_accept_mimes(&[]), None);

        let mimes = vec!["text/uri-list".to_owned(), "image/png".to_owned()];
        assert_eq!(
            dnd.sync_accept_mimes(&mimes).unwrap(),
            b"\x1b]72;t=a;text/uri-list image/png\x1b\\"
        );
        assert_eq!(dnd.sync_accept_mimes(&mimes), None);

        assert_eq!(
            dnd.relay_request(&TerminalDndRequest {
                pane_id: "p1".into(),
                mime_index: 1,
                uri_index: 0,
                finish_op: None,
                dir_handle: None,
            }),
            b"\x1b]72;t=r:x=1;\x1b\\"
        );

        let unsafe_mimes = vec![
            "text/plain\x1b\\evil".to_owned(),
            "image/png;bad".to_owned(),
            "image/webp".to_owned(),
        ];
        assert_eq!(
            dnd.sync_accept_mimes(&unsafe_mimes).unwrap(),
            b"\x1b]72;t=a;image/webp\x1b\\"
        );

        assert_eq!(dnd.clear(), b"\x1b]72;t=A\x1b\\");
        assert_eq!(dnd.clear(), b"");
    }
}
