use gpui::{Context, ExternalPaths, Pixels, Point, Window};

use super::TerminalView;

const DND_DROP_TTL: std::time::Duration = std::time::Duration::from_secs(30);
const MAX_DND_DIR_HANDLES: usize = 64;
const MAX_DND_INFLIGHT_IO: usize = 4;

enum DirHandleState {
    Pending,
    Ready(Vec<(bool, String)>),
}

pub(super) struct ActiveDrop {
    id: u64,
    view_epoch: u64,
    created_at: std::time::Instant,
    paths: Vec<std::path::PathBuf>,
    offered_mimes: Vec<String>,
    dir_handles: std::collections::HashMap<u32, DirHandleState>,
    in_flight_io: usize,
}

enum PlannedDndOp {
    Immediate(Vec<Vec<u8>>),
    ReadDir {
        handle: u32,
        dirs: Vec<std::path::PathBuf>,
    },
    ReadFile {
        path: std::path::PathBuf,
    },
}

impl ActiveDrop {
    pub(super) fn is_expired(&self, current_epoch: u64) -> bool {
        self.view_epoch != current_epoch || self.created_at.elapsed() >= DND_DROP_TTL
    }

    fn plan_request(
        &mut self,
        request: &corvid_protocol::wire::TerminalDndRequest,
    ) -> Result<PlannedDndOp, &'static str> {
        if let Some(handle) = request.dir_handle {
            if request.mime_index == 0 {
                self.dir_handles.remove(&handle);
                return Ok(PlannedDndOp::Immediate(Vec::new()));
            }
            match self.dir_handles.get(&handle) {
                None => {
                    if self.dir_handles.len() >= MAX_DND_DIR_HANDLES
                        || self.in_flight_io >= MAX_DND_INFLIGHT_IO
                    {
                        return Ok(PlannedDndOp::Immediate(vec![
                            corvid_protocol::dnd::encode_dnd_dir_error(
                                handle,
                                request.mime_index,
                                "EACCES",
                            ),
                        ]));
                    }
                    let dirs = if request.uri_index > 0 {
                        let Some(path) = self.paths.get((request.uri_index - 1) as usize) else {
                            return Ok(PlannedDndOp::Immediate(vec![
                                corvid_protocol::dnd::encode_dnd_dir_error(
                                    handle,
                                    request.mime_index,
                                    "ENOENT",
                                ),
                            ]));
                        };
                        vec![path.clone()]
                    } else if self.paths.is_empty() {
                        return Ok(PlannedDndOp::Immediate(vec![
                            corvid_protocol::dnd::encode_dnd_dir_error(
                                handle,
                                request.mime_index,
                                "ENOENT",
                            ),
                        ]));
                    } else {
                        self.paths.clone()
                    };
                    self.dir_handles.insert(handle, DirHandleState::Pending);
                    self.in_flight_io += 1;
                    return Ok(PlannedDndOp::ReadDir { handle, dirs });
                }
                Some(DirHandleState::Pending) => {
                    return Ok(PlannedDndOp::Immediate(vec![
                        corvid_protocol::dnd::encode_dnd_dir_error(
                            handle,
                            request.mime_index,
                            "EACCES",
                        ),
                    ]));
                }
                Some(DirHandleState::Ready(entries)) => {
                    let Some((is_dir, name)) = request
                        .mime_index
                        .checked_sub(1)
                        .and_then(|idx| entries.get(idx as usize))
                    else {
                        return Ok(PlannedDndOp::Immediate(vec![
                            corvid_protocol::dnd::encode_dnd_dir_error(
                                handle,
                                request.mime_index,
                                "ENOENT",
                            ),
                        ]));
                    };
                    return Ok(PlannedDndOp::Immediate(vec![
                        corvid_protocol::dnd::encode_dnd_dir_entry(
                            handle,
                            request.mime_index,
                            *is_dir,
                            name,
                        ),
                    ]));
                }
            }
        }

        let Some(mime) = request
            .mime_index
            .checked_sub(1)
            .and_then(|idx| self.offered_mimes.get(idx as usize))
        else {
            return Err("ENOENT");
        };
        if mime == "text/uri-list" {
            let payload = corvid_protocol::dnd::encode_uri_list(&self.paths).into_bytes();
            return Ok(PlannedDndOp::Immediate(
                corvid_protocol::dnd::encode_dnd_data_chunk_frames(request.mime_index, &payload),
            ));
        }
        let path = if request.uri_index > 0 {
            self.paths
                .get((request.uri_index - 1) as usize)
                .filter(|p| corvid_protocol::dnd::infer_mime_type(p) == mime)
        } else {
            self.paths
                .iter()
                .find(|p| corvid_protocol::dnd::infer_mime_type(p) == mime)
        };
        let Some(path) = path else {
            return Err("ENOENT");
        };
        if self.in_flight_io >= MAX_DND_INFLIGHT_IO {
            return Err("EACCES");
        }
        self.in_flight_io += 1;
        Ok(PlannedDndOp::ReadFile { path: path.clone() })
    }

    #[cfg(test)]
    fn resolve_request(
        &mut self,
        request: &corvid_protocol::wire::TerminalDndRequest,
    ) -> Result<Option<Vec<u8>>, &'static str> {
        match self.plan_request(request)? {
            PlannedDndOp::Immediate(frames) => Ok((!frames.is_empty()).then(|| frames.concat())),
            PlannedDndOp::ReadDir { handle, dirs } => {
                self.in_flight_io = self.in_flight_io.saturating_sub(1);
                let entries = read_dnd_dir_first(&dirs);
                let Some(entries) = entries else {
                    self.dir_handles.remove(&handle);
                    return Ok(Some(corvid_protocol::dnd::encode_dnd_dir_error(
                        handle,
                        request.mime_index,
                        "ENOENT",
                    )));
                };
                self.dir_handles
                    .insert(handle, DirHandleState::Ready(entries));
                let Some((is_dir, name)) = request.mime_index.checked_sub(1).and_then(|idx| {
                    match self.dir_handles.get(&handle)? {
                        DirHandleState::Ready(entries) => entries.get(idx as usize),
                        DirHandleState::Pending => None,
                    }
                }) else {
                    return Ok(Some(corvid_protocol::dnd::encode_dnd_dir_error(
                        handle,
                        request.mime_index,
                        "ENOENT",
                    )));
                };
                Ok(Some(corvid_protocol::dnd::encode_dnd_dir_entry(
                    handle,
                    request.mime_index,
                    *is_dir,
                    name,
                )))
            }
            PlannedDndOp::ReadFile { path } => {
                self.in_flight_io = self.in_flight_io.saturating_sub(1);
                let bytes = read_dnd_file(&path)?;
                Ok(Some(corvid_protocol::dnd::encode_dnd_data_chunks(
                    request.mime_index,
                    &bytes,
                )))
            }
        }
    }
}

fn read_dnd_dir_first(dirs: &[std::path::PathBuf]) -> Option<Vec<(bool, String)>> {
    let dir = dirs.iter().find(|p| p.is_dir())?;
    read_dnd_dir(dir)
}

fn read_dnd_dir(dir: &std::path::Path) -> Option<Vec<(bool, String)>> {
    let read_dir = std::fs::read_dir(dir).ok()?;
    let mut entries: Vec<(bool, String)> = read_dir
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_owned();
            let is_dir = entry.file_type().ok().is_some_and(|ft| ft.is_dir());
            Some((is_dir, name))
        })
        .take(corvid_protocol::dnd::MAX_DND_DIR_ENTRIES)
        .collect();
    entries.sort_by(|a, b| a.1.cmp(&b.1));
    Some(entries)
}

fn read_dnd_file(path: &std::path::Path) -> Result<Vec<u8>, &'static str> {
    use std::io::Read as _;
    let Ok(pre_meta) = std::fs::metadata(path) else {
        return Err("ENOENT");
    };
    if !pre_meta.is_file() {
        return Err("ENOENT");
    }
    let Ok(file) = std::fs::File::open(path) else {
        return Err("ENOENT");
    };
    let Ok(meta) = file.metadata() else {
        return Err("ENOENT");
    };
    if !meta.is_file() {
        return Err("ENOENT");
    }
    if meta.len() > corvid_protocol::dnd::MAX_DND_PAYLOAD_BYTES as u64 {
        return Err("EFBIG");
    }
    let mut bytes =
        Vec::with_capacity((meta.len() as usize).min(corvid_protocol::dnd::MAX_DND_PAYLOAD_BYTES));
    if file
        .take((corvid_protocol::dnd::MAX_DND_PAYLOAD_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Err("ENOENT");
    }
    if bytes.len() > corvid_protocol::dnd::MAX_DND_PAYLOAD_BYTES {
        return Err("EFBIG");
    }
    Ok(bytes)
}

impl TerminalView {
    pub(super) fn expire_active_drop(&mut self, current_epoch: u64) {
        if self
            .active_drop
            .as_ref()
            .is_some_and(|drop| drop.is_expired(current_epoch))
        {
            self.active_drop = None;
        }
    }

    pub(super) fn clear_stale_drag_hover(&mut self, cx: &Context<Self>) {
        if self.drag_hover.is_some() && !cx.has_active_drag() {
            self.drag_hover = None;
            self.session
                .send(&self.pane, corvid_protocol::dnd::encode_dnd_leave(), false);
        }
    }

    fn drop_coordinates(&self, pos: Point<Pixels>) -> (u16, u16, u32, u32) {
        if let Some((bounds, metrics)) = self.surface.get() {
            let (r, c) = metrics.position(bounds, pos);
            let rel_x = (pos.x - bounds.origin.x).as_f32().max(0.0) as u32;
            let rel_y = (pos.y - bounds.origin.y).as_f32().max(0.0) as u32;
            (c + 1, r + 1, rel_x, rel_y)
        } else {
            (1, 1, 0, 0)
        }
    }

    pub(super) fn handle_external_drag_move(
        &mut self,
        event: &gpui::DragMoveEvent<ExternalPaths>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        if !event.bounds.contains(&event.event.position) {
            if self.drag_hover.take().is_some() {
                self.session
                    .send(&self.pane, corvid_protocol::dnd::encode_dnd_leave(), false);
            }
            return;
        }
        let paths = event.drag(_cx).paths();
        if paths.is_empty() {
            return;
        }
        let accept_mimes = self.session.dnd_accept_mimes(&self.pane);
        let offered_mimes = offered_mimes_for_paths(&accept_mimes, paths);
        if offered_mimes.is_empty() {
            return;
        }
        let (col, row, x_px, y_px) = self.drop_coordinates(event.event.position);
        if self.drag_hover == Some((col, row)) {
            return;
        }
        self.drag_hover = Some((col, row));
        let bytes = corvid_protocol::dnd::encode_dnd_move(
            i32::from(col),
            i32::from(row),
            x_px,
            y_px,
            &offered_mimes,
        );
        self.session.send(&self.pane, bytes, false);
    }

    pub(super) fn handle_external_drop(
        &mut self,
        external: &ExternalPaths,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.drag_hover = None;
        let paths = external.paths();
        if paths.is_empty() {
            return;
        }
        let accept_mimes = self.session.dnd_accept_mimes(&self.pane);
        let offered_mimes = offered_mimes_for_paths(&accept_mimes, paths);
        if offered_mimes.is_empty() {
            if paths
                .iter()
                .any(|p| corvid_protocol::dnd::path_has_control_chars(p))
            {
                self.set_notice(
                    "Dropped path contains unsupported control characters.".to_owned(),
                    cx,
                );
                return;
            }
            let escaped = corvid_protocol::dnd::shell_escape_paths(paths);
            if !escaped.is_empty() {
                self.session.send(&self.pane, escaped.into_bytes(), true);
            }
            return;
        }
        static NEXT_DROP_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let (col, row, x_px, y_px) = self.drop_coordinates(window.mouse_position());
        self.active_drop = Some(ActiveDrop {
            id: NEXT_DROP_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            view_epoch: self.session.view_epoch(),
            created_at: std::time::Instant::now(),
            paths: paths.to_vec(),
            offered_mimes: offered_mimes.clone(),
            dir_handles: std::collections::HashMap::new(),
            in_flight_io: 0,
        });
        let bytes = corvid_protocol::dnd::encode_dnd_drop(col, row, x_px, y_px, &offered_mimes);
        self.session.send(&self.pane, bytes, false);
    }

    pub(super) fn handle_dnd_request(
        &mut self,
        request: corvid_protocol::wire::TerminalDndRequest,
        cx: &mut Context<Self>,
    ) {
        if request.finish_op.is_some() {
            self.active_drop = None;
            return;
        }
        let current_epoch = self.session.view_epoch();
        if self
            .active_drop
            .as_ref()
            .is_some_and(|drop| drop.is_expired(current_epoch))
        {
            self.active_drop = None;
        }
        let Some(drop) = &mut self.active_drop else {
            let err = if let Some(handle) = request.dir_handle {
                corvid_protocol::dnd::encode_dnd_dir_error(handle, request.mime_index, "ENOENT")
            } else {
                corvid_protocol::dnd::encode_dnd_error(request.mime_index, "ENOENT")
            };
            self.session.send(&self.pane, err, false);
            return;
        };
        let drop_id = drop.id;
        let drop_epoch = drop.view_epoch;
        match drop.plan_request(&request) {
            Ok(PlannedDndOp::Immediate(frames)) if !frames.is_empty() => {
                self.send_dnd_frames(frames, drop_id, drop_epoch, cx);
            }
            Ok(PlannedDndOp::Immediate(_)) => {}
            Ok(PlannedDndOp::ReadDir { handle, dirs }) => {
                let mime_index = request.mime_index;
                cx.spawn(async move |view, cx| {
                    let entries = cx
                        .background_executor()
                        .spawn(async move { read_dnd_dir_first(&dirs) })
                        .await;
                    let _ = view.update(cx, |view, _| {
                        let current_epoch = view.session.view_epoch();
                        let Some(drop) = view.active_drop.as_mut().filter(|d| {
                            d.id == drop_id
                                && d.view_epoch == drop_epoch
                                && !d.is_expired(current_epoch)
                        }) else {
                            return;
                        };
                        drop.in_flight_io = drop.in_flight_io.saturating_sub(1);
                        let reply = if let Some(entries) = entries {
                            let reply = if let Some((is_dir, name)) = mime_index
                                .checked_sub(1)
                                .and_then(|idx| entries.get(idx as usize))
                            {
                                corvid_protocol::dnd::encode_dnd_dir_entry(
                                    handle, mime_index, *is_dir, name,
                                )
                            } else {
                                corvid_protocol::dnd::encode_dnd_dir_error(
                                    handle, mime_index, "ENOENT",
                                )
                            };
                            drop.dir_handles
                                .insert(handle, DirHandleState::Ready(entries));
                            reply
                        } else {
                            drop.dir_handles.remove(&handle);
                            corvid_protocol::dnd::encode_dnd_dir_error(handle, mime_index, "ENOENT")
                        };
                        view.session.send(&view.pane, reply, false);
                    });
                })
                .detach();
            }
            Ok(PlannedDndOp::ReadFile { path }) => {
                let mime_index = request.mime_index;
                cx.spawn(async move |view, cx| {
                    let result = cx
                        .background_executor()
                        .spawn(async move { read_dnd_file(&path) })
                        .await;
                    let _ = view.update(cx, |view, cx| {
                        let current_epoch = view.session.view_epoch();
                        let Some(drop) = view.active_drop.as_mut().filter(|d| {
                            d.id == drop_id
                                && d.view_epoch == drop_epoch
                                && !d.is_expired(current_epoch)
                        }) else {
                            return;
                        };
                        drop.in_flight_io = drop.in_flight_io.saturating_sub(1);
                        let frames = match result {
                            Ok(bytes) => corvid_protocol::dnd::encode_dnd_data_chunk_frames(
                                mime_index, &bytes,
                            ),
                            Err(code) => {
                                vec![corvid_protocol::dnd::encode_dnd_error(mime_index, code)]
                            }
                        };
                        view.send_dnd_frames(frames, drop_id, drop_epoch, cx);
                    });
                })
                .detach();
            }
            Err(code) => {
                let err = corvid_protocol::dnd::encode_dnd_error(request.mime_index, code);
                self.session.send(&self.pane, err, false);
            }
        }
    }

    fn send_dnd_frames(
        &self,
        mut frames: Vec<Vec<u8>>,
        drop_id: u64,
        drop_epoch: u64,
        cx: &mut Context<Self>,
    ) {
        if frames.is_empty() {
            return;
        }
        if frames.len() == 1 {
            let frame = frames.pop().unwrap();
            self.session.send(&self.pane, frame, false);
            return;
        }
        let session = self.session.clone();
        let pane = self.pane.clone();
        cx.spawn(async move |view, cx| {
            for frame in frames {
                let active = view
                    .update(cx, |view, _| {
                        let current_epoch = view.session.view_epoch();
                        view.active_drop.as_ref().is_some_and(|d| {
                            d.id == drop_id
                                && d.view_epoch == drop_epoch
                                && !d.is_expired(current_epoch)
                        })
                    })
                    .unwrap_or(false);
                if !active || !session.send_async(&pane, frame, false).await {
                    break;
                }
            }
        })
        .detach();
    }
}

fn offered_mimes_for_paths(accept_mimes: &[String], paths: &[std::path::PathBuf]) -> Vec<String> {
    let mut offered_mimes = Vec::new();
    if accept_mimes.is_empty() {
        return offered_mimes;
    }
    if mime_accepted(accept_mimes, "text/uri-list") {
        offered_mimes.push("text/uri-list".to_owned());
    }
    for path in paths {
        let mime = corvid_protocol::dnd::infer_mime_type(path);
        if mime_accepted(accept_mimes, mime) && !offered_mimes.iter().any(|m| m == mime) {
            offered_mimes.push(mime.to_owned());
        }
    }
    offered_mimes
}

fn mime_accepted(accept: &[String], mime: &str) -> bool {
    let mime_prefix = mime.split_once('/').map(|(prefix, _)| prefix);
    accept.iter().any(|pattern| {
        if pattern == mime || pattern == "*/*" {
            return true;
        }
        if let (Some(pat_prefix), Some(target_prefix)) = (pattern.strip_suffix("/*"), mime_prefix) {
            return pat_prefix == target_prefix;
        }
        false
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_drop_resolves_uri_list_files_errors_and_directory_handles() {
        let root = std::env::temp_dir().join(format!("corvid-dnd-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let file = root.join("hello.txt");
        std::fs::write(&file, b"hello dnd").unwrap();

        let mut drop = ActiveDrop {
            id: 1,
            view_epoch: 1,
            created_at: std::time::Instant::now(),
            paths: vec![file.clone(), root.clone()],
            offered_mimes: vec!["text/uri-list".into(), "text/plain".into()],
            dir_handles: std::collections::HashMap::new(),
            in_flight_io: 0,
        };

        // 1. text/uri-list
        let uri_reply = drop
            .resolve_request(&corvid_protocol::wire::TerminalDndRequest {
                pane_id: String::new(),
                mime_index: 1,
                uri_index: 0,
                finish_op: None,
                dir_handle: None,
            })
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&uri_reply).starts_with("\x1b]72;t=r:x=1:m=0;"));

        // 2. text/plain file payload
        let file_reply = drop
            .resolve_request(&corvid_protocol::wire::TerminalDndRequest {
                pane_id: String::new(),
                mime_index: 2,
                uri_index: 1,
                finish_op: None,
                dir_handle: None,
            })
            .unwrap()
            .unwrap();
        assert_eq!(file_reply, b"\x1b]72;t=r:x=2:m=0;aGVsbG8gZG5k\x1b\\");

        // 3. Invalid mime index -> Err("ENOENT")
        assert_eq!(
            drop.resolve_request(&corvid_protocol::wire::TerminalDndRequest {
                pane_id: String::new(),
                mime_index: 99,
                uri_index: 0,
                finish_op: None,
                dir_handle: None,
            }),
            Err("ENOENT")
        );

        // 4. Directory traversal handle: sorted entries ("hello.txt", "sub"), out-of-bounds, and close.
        let entry1 = drop
            .resolve_request(&corvid_protocol::wire::TerminalDndRequest {
                pane_id: String::new(),
                mime_index: 1,
                uri_index: 2,
                finish_op: None,
                dir_handle: Some(7),
            })
            .unwrap()
            .unwrap();
        assert_eq!(entry1, b"\x1b]72;t=r:Y=7:x=1:o=1:m=0;aGVsbG8udHh0\x1b\\");

        let entry2 = drop
            .resolve_request(&corvid_protocol::wire::TerminalDndRequest {
                pane_id: String::new(),
                mime_index: 2,
                uri_index: 2,
                finish_op: None,
                dir_handle: Some(7),
            })
            .unwrap()
            .unwrap();
        assert_eq!(entry2, b"\x1b]72;t=r:Y=7:x=2:o=2:m=0;c3Vi\x1b\\");

        let oob = drop
            .resolve_request(&corvid_protocol::wire::TerminalDndRequest {
                pane_id: String::new(),
                mime_index: 3,
                uri_index: 2,
                finish_op: None,
                dir_handle: Some(7),
            })
            .unwrap()
            .unwrap();
        assert_eq!(oob, b"\x1b]72;t=R:Y=7:x=3;ENOENT\x1b\\");

        let closed = drop
            .resolve_request(&corvid_protocol::wire::TerminalDndRequest {
                pane_id: String::new(),
                mime_index: 0,
                uri_index: 0,
                finish_op: None,
                dir_handle: Some(7),
            })
            .unwrap();
        assert_eq!(closed, None);
        assert!(!drop.dir_handles.contains_key(&7));

        // 5. MIME mismatch on multi-file drop must be rejected (ENOENT).
        let secret = root.join("secret.bin");
        std::fs::write(&secret, b"secret").unwrap();
        let mut mime_drop = ActiveDrop {
            id: 2,
            view_epoch: 5,
            created_at: std::time::Instant::now(),
            paths: vec![secret],
            offered_mimes: vec!["image/png".into()],
            dir_handles: std::collections::HashMap::new(),
            in_flight_io: 0,
        };
        assert_eq!(
            mime_drop.resolve_request(&corvid_protocol::wire::TerminalDndRequest {
                pane_id: String::new(),
                mime_index: 1,
                uri_index: 1,
                finish_op: None,
                dir_handle: None,
            }),
            Err("ENOENT")
        );
        assert_eq!(
            mime_drop.resolve_request(&corvid_protocol::wire::TerminalDndRequest {
                pane_id: String::new(),
                mime_index: 1,
                uri_index: 0,
                finish_op: None,
                dir_handle: None,
            }),
            Err("ENOENT")
        );
        assert!(mime_drop.is_expired(6));
        assert!(!mime_drop.is_expired(5));

        // 6. Burst plan_request calls cap in-flight I/O and dir handles synchronously.
        let mut burst = ActiveDrop {
            id: 3,
            view_epoch: 1,
            created_at: std::time::Instant::now(),
            paths: vec![root.clone()],
            offered_mimes: vec!["text/uri-list".into()],
            dir_handles: std::collections::HashMap::new(),
            in_flight_io: 0,
        };
        for h in 1..=MAX_DND_INFLIGHT_IO as u32 {
            assert!(matches!(
                burst.plan_request(&corvid_protocol::wire::TerminalDndRequest {
                    pane_id: String::new(),
                    mime_index: 1,
                    uri_index: 1,
                    finish_op: None,
                    dir_handle: Some(h),
                }),
                Ok(PlannedDndOp::ReadDir { .. })
            ));
        }
        assert!(matches!(
            burst.plan_request(&corvid_protocol::wire::TerminalDndRequest {
                pane_id: String::new(),
                mime_index: 1,
                uri_index: 1,
                finish_op: None,
                dir_handle: Some(99),
            }),
            Ok(PlannedDndOp::Immediate(frames)) if !frames.is_empty()
        ));

        let _ = std::fs::remove_dir_all(&root);
    }
}
