use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const ENV_GRAMMARS_DIR: &str = "CORVID_GRAMMARS_DIR";
pub const MAX_GRAMMAR_JSON_BYTES: u64 = 256 * 1024;
pub const MAX_GRAMMAR_WASM_BYTES: u64 = 8 * 1024 * 1024;
const WASM_MAGIC: &[u8; 8] = b"\0asm\x01\0\0\0";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Plain,
    Comment,
    String,
    Number,
    Keyword,
    Type,
    Attribute,
    DiffHeader,
    DiffHunk,
    DiffAdd,
    DiffRemove,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyledSpan {
    pub start: usize,
    pub end: usize,
    pub kind: TokenKind,
}

/// Declarative user-installed grammar pack (`~/.config/corvid/grammars/<lang>.json`
/// or `<lang>/grammar.json`). Corvid Core ships zero bundled language grammars.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeclarativeGrammar {
    pub name: String,
    #[serde(default)]
    pub extensions: Vec<String>,
    #[serde(default)]
    pub line_comment: Option<String>,
    #[serde(default)]
    pub keywords: BTreeSet<String>,
    #[serde(default)]
    pub types: BTreeSet<String>,
    #[serde(default)]
    pub attribute_prefix: Option<String>,
}

/// Metadata for a user-installed Tree-sitter WASM grammar pack (`tree-sitter-<lang>.wasm`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WasmGrammarInfo {
    pub language: String,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub has_highlights_query: bool,
}

#[derive(Clone, Debug, Default)]
pub struct GrammarPackRegistry {
    declarative: BTreeMap<String, DeclarativeGrammar>,
    ext_to_lang: BTreeMap<String, String>,
    wasm_packs: BTreeMap<String, WasmGrammarInfo>,
}

impl GrammarPackRegistry {
    pub fn load_from_default_dirs() -> Self {
        let mut registry = Self::default();
        for dir in default_grammar_dirs() {
            registry.merge_from_dir(&dir);
        }
        registry
    }

    pub fn load_from_dir(dir: &Path) -> Self {
        let mut registry = Self::default();
        registry.merge_from_dir(dir);
        registry
    }

    pub fn wasm_packs(&self) -> &BTreeMap<String, WasmGrammarInfo> {
        &self.wasm_packs
    }

    pub fn declarative_grammars(&self) -> &BTreeMap<String, DeclarativeGrammar> {
        &self.declarative
    }

    pub fn badge_for_path(&self, path: &str) -> String {
        if is_diff_path(path) {
            return "diff".to_owned();
        }
        if let Some(ext) = extension_for_path(path) {
            if let Some(lang) = self.ext_to_lang.get(&ext) {
                if self.wasm_packs.contains_key(lang) {
                    return format!("{lang} (wasm)");
                }
                return lang.clone();
            }
            if let Some(wasm) = self.wasm_packs.get(&ext) {
                return format!("{} (wasm detected)", wasm.language);
            }
        }
        "plain".to_owned()
    }

    pub fn highlight_line(&self, path: &str, line: &str) -> Vec<StyledSpan> {
        if is_diff_path(path) {
            return highlight_diff_line(line);
        }
        let Some(ext) = extension_for_path(path) else {
            return plain_span(line);
        };
        let Some(lang) = self.ext_to_lang.get(&ext) else {
            return plain_span(line);
        };
        let Some(grammar) = self.declarative.get(lang) else {
            return plain_span(line);
        };
        tokenize_declarative(line, grammar)
    }

    fn merge_from_dir(&mut self, dir: &Path) {
        let Ok(meta) = std::fs::symlink_metadata(dir) else {
            return;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for entry in paths {
            let Ok(entry_meta) = std::fs::symlink_metadata(&entry) else {
                continue;
            };
            if entry_meta.file_type().is_symlink() {
                continue;
            }
            if entry_meta.is_file() {
                self.try_load_file(&entry, None);
            } else if entry_meta.is_dir() {
                self.try_load_subdir(&entry);
            }
        }
    }

    fn try_load_subdir(&mut self, subdir: &Path) {
        let dir_lang = subdir
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::to_ascii_lowercase);
        let Ok(entries) = std::fs::read_dir(subdir) else {
            return;
        };
        let has_highlights = subdir.join("highlights.scm").is_file();
        let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        files.sort();
        for file in files {
            let Ok(meta) = std::fs::symlink_metadata(&file) else {
                continue;
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                continue;
            }
            self.try_load_file(
                &file,
                has_highlights.then_some(dir_lang.as_deref()).flatten(),
            );
        }
    }

    fn try_load_file(&mut self, path: &Path, subdir_lang: Option<&str>) {
        let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
            return;
        };
        if ext.eq_ignore_ascii_case("json") {
            let Some(bytes) = read_bounded_regular_file(path, MAX_GRAMMAR_JSON_BYTES) else {
                return;
            };
            let Ok(grammar) = serde_json::from_slice::<DeclarativeGrammar>(&bytes) else {
                return;
            };
            let lang = grammar.name.trim().to_ascii_lowercase();
            if lang.is_empty() || lang.len() > 48 {
                return;
            }
            for item in &grammar.extensions {
                let normalized = item.trim().trim_start_matches('.').to_ascii_lowercase();
                if !normalized.is_empty() && normalized.len() <= 16 {
                    self.ext_to_lang.insert(normalized, lang.clone());
                }
            }
            self.declarative.insert(lang, grammar);
        } else if ext.eq_ignore_ascii_case("wasm") {
            let Some(size) = validate_wasm_header(path, MAX_GRAMMAR_WASM_BYTES) else {
                return;
            };
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                return;
            };
            let lang = stem
                .strip_prefix("tree-sitter-")
                .unwrap_or(stem)
                .to_ascii_lowercase();
            if lang.is_empty() || lang.len() > 48 {
                return;
            }
            let has_highlights_query = subdir_lang.is_some();
            self.wasm_packs.insert(
                lang.clone(),
                WasmGrammarInfo {
                    language: lang,
                    path: path.to_path_buf(),
                    size_bytes: size,
                    has_highlights_query,
                },
            );
        }
    }
}

pub fn default_grammar_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(override_dir) = std::env::var_os(ENV_GRAMMARS_DIR).filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(override_dir));
    }
    #[cfg(windows)]
    if let Some(appdata) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(appdata).join("corvid").join("grammars"));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        let candidate = PathBuf::from(xdg).join("corvid").join("grammars");
        if !dirs.contains(&candidate) {
            dirs.push(candidate);
        }
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        let candidate = PathBuf::from(home)
            .join(".config")
            .join("corvid")
            .join("grammars");
        if !dirs.contains(&candidate) {
            dirs.push(candidate);
        }
    }
    dirs
}

fn read_bounded_regular_file(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(max_bytes + 1).read_to_end(&mut buf).ok()?;
    (buf.len() as u64 <= max_bytes).then_some(buf)
}

fn validate_wasm_header(path: &Path, max_bytes: u64) -> Option<u64> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() < 8 || meta.len() > max_bytes
    {
        return None;
    }
    let mut file = std::fs::File::open(path).ok()?;
    let mut header = [0u8; 8];
    file.read_exact(&mut header).ok()?;
    (&header == WASM_MAGIC).then_some(meta.len())
}

fn extension_for_path(path: &str) -> Option<String> {
    Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
}

fn is_diff_path(path: &str) -> bool {
    matches!(extension_for_path(path).as_deref(), Some("diff" | "patch"))
}

fn plain_span(line: &str) -> Vec<StyledSpan> {
    if line.is_empty() {
        Vec::new()
    } else {
        vec![StyledSpan {
            start: 0,
            end: line.len(),
            kind: TokenKind::Plain,
        }]
    }
}

pub fn highlight_diff_line(line: &str) -> Vec<StyledSpan> {
    if line.is_empty() {
        return Vec::new();
    }
    let kind = if line.starts_with("diff --git ")
        || line.starts_with("index ")
        || line.starts_with("--- ")
        || line.starts_with("+++ ")
    {
        TokenKind::DiffHeader
    } else if line.starts_with("@@") {
        TokenKind::DiffHunk
    } else if line.starts_with('+') {
        TokenKind::DiffAdd
    } else if line.starts_with('-') {
        TokenKind::DiffRemove
    } else {
        TokenKind::Plain
    };
    vec![StyledSpan {
        start: 0,
        end: line.len(),
        kind,
    }]
}

fn tokenize_declarative(line: &str, grammar: &DeclarativeGrammar) -> Vec<StyledSpan> {
    if line.is_empty() {
        return Vec::new();
    }
    let trimmed_start = line.len() - line.trim_start().len();
    if let Some(attr) = grammar
        .attribute_prefix
        .as_deref()
        .filter(|s| !s.is_empty())
        && line[trimmed_start..].starts_with(attr)
    {
        return vec![StyledSpan {
            start: 0,
            end: line.len(),
            kind: TokenKind::Attribute,
        }];
    }
    let comment_prefix = grammar.line_comment.as_deref().filter(|s| !s.is_empty());
    let mut spans = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if let Some(prefix) = comment_prefix
            && line[i..].starts_with(prefix)
        {
            spans.push(StyledSpan {
                start: i,
                end: line.len(),
                kind: TokenKind::Comment,
            });
            break;
        }
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            let quote = b;
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            spans.push(StyledSpan {
                start,
                end: i,
                kind: TokenKind::String,
            });
            continue;
        }
        if b.is_ascii_digit() {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
            {
                i += 1;
            }
            spans.push(StyledSpan {
                start,
                end: i,
                kind: TokenKind::Number,
            });
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &line[start..i];
            let kind = if grammar.keywords.contains(word) {
                TokenKind::Keyword
            } else if grammar.types.contains(word) {
                TokenKind::Type
            } else {
                TokenKind::Plain
            };
            spans.push(StyledSpan {
                start,
                end: i,
                kind,
            });
            continue;
        }
        let start = i;
        let ch_len = line[i..].chars().next().map_or(1, char::len_utf8);
        i += ch_len;
        spans.push(StyledSpan {
            start,
            end: i,
            kind: TokenKind::Plain,
        });
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_plain_text_and_highlights_diffs() {
        let reg = GrammarPackRegistry::default();
        assert_eq!(reg.badge_for_path("src/main.rs"), "plain");
        assert_eq!(
            reg.highlight_line("src/main.rs", "fn main() {}"),
            vec![StyledSpan {
                start: 0,
                end: 12,
                kind: TokenKind::Plain
            }]
        );
        assert_eq!(reg.badge_for_path("changes.diff"), "diff");
        assert_eq!(
            reg.highlight_line("changes.diff", "+added line")[0].kind,
            TokenKind::DiffAdd
        );
        assert_eq!(
            reg.highlight_line("changes.diff", "-removed")[0].kind,
            TokenKind::DiffRemove
        );
        assert_eq!(
            reg.highlight_line("changes.diff", "@@ -1,2 +1,3 @@")[0].kind,
            TokenKind::DiffHunk
        );
    }

    #[test]
    fn loads_declarative_and_validates_tree_sitter_wasm_packs_rejecting_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let rs_dir = dir.path().join("rust");
        std::fs::create_dir_all(&rs_dir).unwrap();
        std::fs::write(
            rs_dir.join("grammar.json"),
            r##"{
                "name": "rust",
                "extensions": ["rs"],
                "line_comment": "//",
                "keywords": ["fn", "let"],
                "types": ["String"],
                "attribute_prefix": "#["
            }"##,
        )
        .unwrap();
        let mut valid_wasm = WASM_MAGIC.to_vec();
        valid_wasm.extend_from_slice(&[0u8; 16]);
        std::fs::write(rs_dir.join("tree-sitter-rust.wasm"), &valid_wasm).unwrap();
        std::fs::write(rs_dir.join("highlights.scm"), "(identifier) @variable\n").unwrap();

        // Invalid wasm header must be ignored.
        std::fs::write(dir.path().join("tree-sitter-bad.wasm"), b"not-wasm-data").unwrap();

        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            let ext_json = outside.path().join("ext.json");
            std::fs::write(
                &ext_json,
                r#"{"name":"ext","extensions":["ext"],"keywords":["x"]}"#,
            )
            .unwrap();
            std::os::unix::fs::symlink(&ext_json, dir.path().join("ext.json")).unwrap();
        }

        let reg = GrammarPackRegistry::load_from_dir(dir.path());
        assert_eq!(reg.badge_for_path("src/main.rs"), "rust (wasm)");
        assert!(reg.wasm_packs().contains_key("rust"));
        assert!(reg.wasm_packs()["rust"].has_highlights_query);
        assert!(!reg.wasm_packs().contains_key("bad"));
        assert!(!reg.declarative_grammars().contains_key("ext"));

        let spans = reg.highlight_line("src/main.rs", "fn foo() // comment");
        assert!(spans.iter().any(|s| s.kind == TokenKind::Keyword));
        assert!(spans.iter().any(|s| s.kind == TokenKind::Comment));
    }
}
