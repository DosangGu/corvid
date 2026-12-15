use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use base64::{Engine, engine::general_purpose::STANDARD};

pub const MAX_DND_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_DND_CHUNK_BYTES: usize = 4096;
pub const MAX_DND_MIMES: usize = 32;
pub const MAX_DND_MIME_BYTES: usize = 128;
pub const MAX_DND_DIR_ENTRIES: usize = 1024;

pub fn valid_dnd_mime(mime: &str) -> bool {
    !mime.is_empty()
        && mime.len() <= MAX_DND_MIME_BYTES
        && mime
            .bytes()
            .all(|b| (0x21..=0x7e).contains(&b) && b != b';' && b != b'\\')
}

pub fn infer_mime_type(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("svg") => "image/svg+xml",
        Some("bmp") => "image/bmp",
        Some("pdf") => "application/pdf",
        Some("json") => "application/json",
        Some("txt" | "md" | "rs" | "py" | "js" | "ts" | "toml" | "yaml" | "yml") => "text/plain",
        _ => "application/octet-stream",
    }
}

pub fn encode_uri_list(paths: &[PathBuf]) -> String {
    let mut out = String::new();
    for (idx, path) in paths.iter().enumerate() {
        if idx > 0 {
            out.push_str("\r\n");
        }
        out.push_str("file://");
        let raw = path.to_string_lossy();
        for &byte in raw.as_bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') {
                out.push(byte as char);
            } else {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

pub fn path_has_control_chars(path: &Path) -> bool {
    path.to_string_lossy().chars().any(char::is_control)
}

pub fn shell_escape_paths(paths: &[PathBuf]) -> String {
    paths
        .iter()
        .map(|path| shell_escape_one(&path.to_string_lossy()))
        .collect::<Vec<_>>()
        .join(" ")
}

fn shell_escape_one(raw: &str) -> String {
    let clean: String = raw.chars().filter(|ch| !ch.is_control()).collect();
    if cfg!(windows) {
        let mut out = String::with_capacity(clean.len() + 2);
        out.push('"');
        let mut backslashes = 0usize;
        for ch in clean.chars() {
            match ch {
                '\\' => backslashes += 1,
                '"' => {
                    out.push_str(&"\\".repeat(backslashes * 2 + 1));
                    out.push('"');
                    backslashes = 0;
                }
                _ => {
                    out.push_str(&"\\".repeat(backslashes));
                    out.push(ch);
                    backslashes = 0;
                }
            }
        }
        out.push_str(&"\\".repeat(backslashes * 2));
        out.push('"');
        out
    } else if clean.is_empty() {
        "''".to_owned()
    } else if clean
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b':' | b'@'))
    {
        clean
    } else {
        let mut out = String::with_capacity(clean.len() + 2);
        out.push('\'');
        for ch in clean.chars() {
            if ch == '\'' {
                out.push_str("'\"'\"'");
            } else {
                out.push(ch);
            }
        }
        out.push('\'');
        out
    }
}

pub fn encode_dnd_drop(col: u16, row: u16, x_px: u32, y_px: u32, mimes: &[String]) -> Vec<u8> {
    let payload = mimes
        .iter()
        .filter(|m| valid_dnd_mime(m))
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    format!("\x1b]72;t=M:x={col}:y={row}:X={x_px}:Y={y_px}:o=1;{payload}\x1b\\").into_bytes()
}

pub fn encode_dnd_move(col: i32, row: i32, x_px: u32, y_px: u32, mimes: &[String]) -> Vec<u8> {
    let payload = mimes
        .iter()
        .filter(|m| valid_dnd_mime(m))
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    format!("\x1b]72;t=m:x={col}:y={row}:X={x_px}:Y={y_px}:o=1;{payload}\x1b\\").into_bytes()
}

pub fn encode_dnd_leave() -> Vec<u8> {
    b"\x1b]72;t=m:x=-1:y=-1;\x1b\\".to_vec()
}

pub fn encode_dnd_dir_entry(handle: u32, index: u32, is_dir: bool, name: &str) -> Vec<u8> {
    let kind = if is_dir { 2 } else { 1 };
    let encoded = STANDARD.encode(name.as_bytes());
    format!("\x1b]72;t=r:Y={handle}:x={index}:o={kind}:m=0;{encoded}\x1b\\").into_bytes()
}

pub fn encode_dnd_dir_error(handle: u32, index: u32, error_code: &str) -> Vec<u8> {
    format!("\x1b]72;t=R:Y={handle}:x={index};{error_code}\x1b\\").into_bytes()
}

pub fn encode_dnd_request(req: &crate::wire::TerminalDndRequest) -> Vec<u8> {
    let mut meta = String::from("t=r");
    if let Some(handle) = req.dir_handle {
        let _ = write!(meta, ":Y={handle}");
    }
    if req.mime_index > 0 || req.dir_handle.is_some() {
        let _ = write!(meta, ":x={}", req.mime_index);
    }
    if req.uri_index > 0 {
        let _ = write!(meta, ":y={}", req.uri_index);
    }
    if let Some(op) = req.finish_op {
        let _ = write!(meta, ":o={op}");
    }
    format!("\x1b]72;{meta};\x1b\\").into_bytes()
}

pub fn encode_dnd_data_chunk_frames(mime_index: u32, data: &[u8]) -> Vec<Vec<u8>> {
    let encoded = STANDARD.encode(data);
    let bytes = encoded.as_bytes();
    if bytes.is_empty() {
        return vec![format!("\x1b]72;t=r:x={mime_index}:m=0;\x1b\\").into_bytes()];
    }
    let chunks: Vec<&[u8]> = bytes.chunks(MAX_DND_CHUNK_BYTES).collect();
    let last_idx = chunks.len().saturating_sub(1);
    let mut frames = Vec::with_capacity(chunks.len());
    for (idx, chunk) in chunks.into_iter().enumerate() {
        let more = u8::from(idx < last_idx);
        let mut frame = Vec::with_capacity(chunk.len() + 24);
        let _ = write!(frame, "\x1b]72;t=r:x={mime_index}:m={more};");
        frame.extend_from_slice(chunk);
        frame.extend_from_slice(b"\x1b\\");
        frames.push(frame);
    }
    frames
}

pub fn encode_dnd_data_chunks(mime_index: u32, data: &[u8]) -> Vec<u8> {
    encode_dnd_data_chunk_frames(mime_index, data).concat()
}

pub fn encode_dnd_error(mime_index: u32, error_code: &str) -> Vec<u8> {
    format!("\x1b]72;t=R:x={mime_index};{error_code}\x1b\\").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infers_mime_types_and_formats_uri_list_and_shell_paths() {
        assert_eq!(infer_mime_type(Path::new("/tmp/a.PNG")), "image/png");
        assert_eq!(infer_mime_type(Path::new("/tmp/b.jpeg")), "image/jpeg");
        assert_eq!(
            infer_mime_type(Path::new("/tmp/c.unknown")),
            "application/octet-stream"
        );

        let paths = vec![
            PathBuf::from("/tmp/plain.png"),
            PathBuf::from("/tmp/my file's.txt"),
        ];
        assert_eq!(
            encode_uri_list(&paths),
            "file:///tmp/plain.png\r\nfile:///tmp/my%20file%27s.txt"
        );
        if !cfg!(windows) {
            assert_eq!(
                shell_escape_paths(&paths),
                "/tmp/plain.png '/tmp/my file'\"'\"'s.txt'"
            );
            assert_eq!(
                shell_escape_paths(&[PathBuf::from("/tmp/bad\x1b[201~\nfile")]),
                "'/tmp/bad[201~file'"
            );
        }
        assert!(path_has_control_chars(Path::new("/tmp/bad\x1b[201~")));
        assert!(!path_has_control_chars(Path::new("/tmp/plain.png")));
    }

    #[cfg(windows)]
    #[test]
    fn shell_escape_paths_windows_quotes_backslashes_and_strips_control_chars() {
        assert_eq!(
            shell_escape_paths(&[PathBuf::from("plain.png")]),
            "\"plain.png\""
        );
        let paths = vec![
            PathBuf::from(r"C:\plain.png"),
            PathBuf::from(r"C:\my dir\file's.txt"),
            PathBuf::from("C:\\bad\x1b[201~\nfile"),
        ];
        let escaped = shell_escape_paths(&paths);
        assert!(escaped.contains(r"C:\plain.png"));
        assert!(escaped.contains(r"C:\my dir\file"));
        assert!(!escaped.contains('\x1b'));
        assert!(!escaped.contains('\n'));
    }

    #[test]
    fn encodes_drop_chunked_data_and_errors() {
        let drop_seq =
            encode_dnd_drop(4, 7, 32, 112, &["text/uri-list".into(), "image/png".into()]);
        assert_eq!(
            drop_seq,
            b"\x1b]72;t=M:x=4:y=7:X=32:Y=112:o=1;text/uri-list image/png\x1b\\"
        );

        let big = vec![b'A'; 16_384];
        let frames = encode_dnd_data_chunk_frames(2, &big);
        assert!(frames.len() > 2);
        assert!(frames.iter().all(|f| f.len() <= MAX_DND_CHUNK_BYTES + 24));
        assert_eq!(frames.concat(), encode_dnd_data_chunks(2, &big));
        let encoded = encode_dnd_data_chunks(2, &vec![b'A'; 4000]);
        let text = String::from_utf8(encoded).unwrap();
        assert!(text.starts_with("\x1b]72;t=r:x=2:m=1;"));
        assert!(text.contains("\x1b\\\x1b]72;t=r:x=2:m=0;"));
        assert!(text.ends_with("\x1b\\"));

        assert_eq!(
            encode_dnd_data_chunks(1, &[]),
            b"\x1b]72;t=r:x=1:m=0;\x1b\\"
        );
        assert_eq!(
            encode_dnd_error(3, "ENOENT"),
            b"\x1b]72;t=R:x=3;ENOENT\x1b\\"
        );
        assert_eq!(
            encode_dnd_move(4, 7, 32, 112, &["text/uri-list".into()]),
            b"\x1b]72;t=m:x=4:y=7:X=32:Y=112:o=1;text/uri-list\x1b\\"
        );
        assert_eq!(encode_dnd_leave(), b"\x1b]72;t=m:x=-1:y=-1;\x1b\\");
        assert_eq!(
            encode_dnd_dir_entry(7, 2, true, "docs"),
            b"\x1b]72;t=r:Y=7:x=2:o=2:m=0;ZG9jcw==\x1b\\"
        );
        assert_eq!(
            encode_dnd_dir_error(7, 9, "ENOENT"),
            b"\x1b]72;t=R:Y=7:x=9;ENOENT\x1b\\"
        );
        assert_eq!(
            encode_dnd_request(&crate::wire::TerminalDndRequest {
                pane_id: String::new(),
                mime_index: 2,
                uri_index: 1,
                finish_op: None,
                dir_handle: Some(7),
            }),
            b"\x1b]72;t=r:Y=7:x=2:y=1;\x1b\\"
        );
    }
}
