pub mod native;

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub use native::{
    LoadedNativeGrammar, MAX_GRAMMAR_NATIVE_BYTES, MAX_HIGHLIGHTS_QUERY_BYTES,
    MAX_TREE_SITTER_PARSE_BYTES, NativeGrammarInfo, NativeGrammarSpec, confine_relative_path,
    default_symbol_for_language, load_native_grammar,
};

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
    Function,
    Attribute,
    Constant,
    Operator,
    DiffHeader,
    DiffHunk,
    DiffAdd,
    DiffRemove,
}

pub fn token_color(kind: TokenKind, fg: u32, muted: u32, accent: u32, dark: bool) -> u32 {
    match kind {
        TokenKind::Plain => fg,
        TokenKind::Comment => muted,
        TokenKind::String => {
            if dark {
                0x86efac
            } else {
                0x15803d
            }
        }
        TokenKind::Number => {
            if dark {
                0xfdba74
            } else {
                0xc2410c
            }
        }
        TokenKind::Keyword => accent,
        TokenKind::Type => {
            if dark {
                0xfde047
            } else {
                0xa16207
            }
        }
        TokenKind::Function => {
            if dark {
                0x7dd3fc
            } else {
                0x0369a1
            }
        }
        TokenKind::Attribute => {
            if dark {
                0xc4b5fd
            } else {
                0x6d28d9
            }
        }
        TokenKind::Constant => {
            if dark {
                0xf9a8d4
            } else {
                0xbe185d
            }
        }
        TokenKind::Operator => {
            if dark {
                0x94a3b8
            } else {
                0x475569
            }
        }
        TokenKind::DiffHeader => accent,
        TokenKind::DiffHunk => {
            if dark {
                0x93c5fd
            } else {
                0x1d4ed8
            }
        }
        TokenKind::DiffAdd => {
            if dark {
                0x86efac
            } else {
                0x15803d
            }
        }
        TokenKind::DiffRemove => {
            if dark {
                0xfca5a5
            } else {
                0xb91c1c
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StyledSpan {
    pub start: usize,
    pub end: usize,
    pub kind: TokenKind,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct GrammarManifestFile {
    #[serde(default)]
    languages: Vec<GrammarManifestEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct GrammarManifestEntry {
    name: String,
    #[serde(default)]
    extensions: Vec<String>,
    library: String,
    #[serde(default)]
    symbol: Option<String>,
    highlights: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct NativeGrammarSubdirConfig {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    extensions: Vec<String>,
    #[serde(default)]
    library: Option<String>,
    #[serde(default)]
    symbol: Option<String>,
    #[serde(default)]
    highlights: Option<String>,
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

#[derive(Default)]
pub struct GrammarPackRegistry {
    declarative: BTreeMap<String, DeclarativeGrammar>,
    native_loaded: BTreeMap<String, LoadedNativeGrammar>,
    native_info: BTreeMap<String, NativeGrammarInfo>,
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

    pub fn native_grammars(&self) -> &BTreeMap<String, NativeGrammarInfo> {
        &self.native_info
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
                if self.native_loaded.contains_key(lang) {
                    return format!("{lang} (ts)");
                }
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

    pub fn highlight_document(&self, path: &str, lines: &[String]) -> Vec<Vec<StyledSpan>> {
        if is_diff_path(path) {
            return lines.iter().map(|line| highlight_diff_line(line)).collect();
        }
        if let Some(ext) = extension_for_path(path)
            && let Some(lang) = self.ext_to_lang.get(&ext)
            && let Some(native) = self.native_loaded.get(lang)
            && let Some(spans) = native.highlight_lines(lines)
        {
            return spans;
        }
        lines
            .iter()
            .map(|line| self.highlight_line(path, line))
            .collect()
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

        // Optional root manifest: grammars.json listing native Tree-sitter libraries.
        let manifest_path = dir.join("grammars.json");
        if let Some(bytes) = read_bounded_regular_file(&manifest_path, MAX_GRAMMAR_JSON_BYTES)
            && let Ok(manifest) = serde_json::from_slice::<GrammarManifestFile>(&bytes)
        {
            for entry in manifest.languages {
                self.try_register_manifest_entry(dir, entry);
            }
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
                self.try_load_file(dir, &entry, None);
            } else if entry_meta.is_dir() {
                self.try_load_subdir(&entry);
            }
        }
    }

    fn try_register_manifest_entry(&mut self, root: &Path, entry: GrammarManifestEntry) {
        let lang = entry.name.trim().to_ascii_lowercase();
        if lang.is_empty() || lang.len() > 48 {
            return;
        }
        let Some(library_path) = confine_relative_path(root, &entry.library) else {
            return;
        };
        let Some(highlights_path) = confine_relative_path(root, &entry.highlights) else {
            return;
        };
        let symbol = entry
            .symbol
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| default_symbol_for_language(&lang));
        let extensions = if entry.extensions.is_empty() {
            default_extensions_for_language(&lang)
                .iter()
                .map(|s| (*s).to_owned())
                .collect()
        } else {
            entry.extensions
        };
        self.try_install_native(NativeGrammarSpec {
            language: lang,
            library_path,
            symbol,
            highlights_path,
            extensions,
        });
    }

    fn try_install_native(&mut self, spec: NativeGrammarSpec) {
        let lang = spec.language.clone();
        let exts = spec.extensions.clone();
        let Ok(loaded) = load_native_grammar(&spec) else {
            return;
        };
        let info = loaded.info().clone();
        for item in &exts {
            let normalized = item.trim().trim_start_matches('.').to_ascii_lowercase();
            if !normalized.is_empty() && normalized.len() <= 16 {
                self.ext_to_lang.insert(normalized, lang.clone());
            }
        }
        self.native_info.insert(lang.clone(), info);
        self.native_loaded.insert(lang, loaded);
    }

    fn try_load_subdir(&mut self, subdir: &Path) {
        let dir_lang = subdir
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::to_ascii_lowercase);
        let Ok(entries) = std::fs::read_dir(subdir) else {
            return;
        };
        let highlights_path = subdir.join("highlights.scm");
        let has_highlights = std::fs::symlink_metadata(&highlights_path)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file());

        // Optional per-language native config in grammar.json
        let cfg_path = subdir.join("grammar.json");
        if let Some(bytes) = read_bounded_regular_file(&cfg_path, MAX_GRAMMAR_JSON_BYTES)
            && let Ok(cfg) = serde_json::from_slice::<NativeGrammarSubdirConfig>(&bytes)
            && let Some(lib_rel) = cfg.library
        {
            let lang = cfg
                .name
                .or_else(|| dir_lang.clone())
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_default();
            if !lang.is_empty()
                && lang.len() <= 48
                && let Some(library_path) = confine_relative_path(subdir, &lib_rel)
                && let Some(hl_path) = cfg
                    .highlights
                    .as_deref()
                    .and_then(|rel| confine_relative_path(subdir, rel))
                    .or_else(|| has_highlights.then(|| highlights_path.clone()))
            {
                let symbol = cfg
                    .symbol
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| default_symbol_for_language(&lang));
                let extensions = if cfg.extensions.is_empty() {
                    default_extensions_for_language(&lang)
                        .iter()
                        .map(|s| (*s).to_owned())
                        .collect()
                } else {
                    cfg.extensions
                };
                self.try_install_native(NativeGrammarSpec {
                    language: lang,
                    library_path,
                    symbol,
                    highlights_path: hl_path,
                    extensions,
                });
            }
        }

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
                subdir,
                &file,
                has_highlights.then_some(dir_lang.as_deref()).flatten(),
            );
        }
    }

    fn try_load_file(&mut self, parent_dir: &Path, path: &Path, subdir_lang: Option<&str>) {
        let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
            return;
        };
        if path.file_name().is_some_and(|n| n == "grammars.json") {
            return;
        }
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
                    self.ext_to_lang
                        .entry(normalized)
                        .or_insert_with(|| lang.clone());
                }
            }
            self.declarative.insert(lang, grammar);
        } else if ext.eq_ignore_ascii_case(std::env::consts::DLL_EXTENSION) {
            let Some(lang) = normalize_native_lib_language(path) else {
                return;
            };
            if self.native_loaded.contains_key(&lang) {
                return;
            }
            let hl_path = if subdir_lang.is_some() {
                let candidate = parent_dir.join("highlights.scm");
                std::fs::symlink_metadata(&candidate)
                    .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
                    .then_some(candidate)
            } else {
                let flat = parent_dir.join(format!("{lang}.scm"));
                let nested = parent_dir.join(&lang).join("highlights.scm");
                if std::fs::symlink_metadata(&flat)
                    .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
                {
                    Some(flat)
                } else if std::fs::symlink_metadata(&nested)
                    .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file())
                {
                    Some(nested)
                } else {
                    None
                }
            };
            let Some(highlights_path) = hl_path else {
                return;
            };
            let extensions = default_extensions_for_language(&lang)
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
            self.try_install_native(NativeGrammarSpec {
                symbol: default_symbol_for_language(&lang),
                language: lang,
                library_path: path.to_path_buf(),
                highlights_path,
                extensions,
            });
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

fn normalize_native_lib_language(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    let stripped = stem
        .strip_prefix("libtree-sitter-")
        .or_else(|| stem.strip_prefix("tree-sitter-"))
        .or_else(|| stem.strip_prefix("lib"))
        .unwrap_or(stem)
        .to_ascii_lowercase();
    (!stripped.is_empty() && stripped.len() <= 48).then_some(stripped)
}

pub fn default_extensions_for_language(lang: &str) -> &'static [&'static str] {
    match lang {
        "rust" => &["rs"],
        "typescript" => &["ts", "mts", "cts"],
        "tsx" => &["tsx"],
        "javascript" => &["js", "mjs", "cjs", "jsx"],
        "python" => &["py", "pyi"],
        "go" => &["go"],
        "c" => &["c", "h"],
        "cpp" => &["cc", "cpp", "cxx", "hpp", "hh", "hxx"],
        "json" => &["json"],
        "toml" => &["toml"],
        "yaml" => &["yml", "yaml"],
        "markdown" => &["md", "markdown"],
        "bash" | "shell" | "sh" => &["sh", "bash", "zsh"],
        "java" => &["java"],
        "kotlin" => &["kt", "kts"],
        "swift" => &["swift"],
        "ruby" => &["rb"],
        "zig" => &["zig"],
        "lua" => &["lua"],
        "html" => &["html", "htm"],
        "css" => &["css"],
        "sql" => &["sql"],
        "proto" | "protobuf" => &["proto"],
        "nix" => &["nix"],
        _ => &[],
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
