use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use libloading::Library;
use streaming_iterator::StreamingIterator as _;
use tree_sitter::{
    LANGUAGE_VERSION, Language, MIN_COMPATIBLE_LANGUAGE_VERSION, Parser, Query, QueryCursor,
};

use super::{StyledSpan, TokenKind};

pub const MAX_GRAMMAR_NATIVE_BYTES: u64 = 32 * 1024 * 1024;
pub const MAX_HIGHLIGHTS_QUERY_BYTES: u64 = 512 * 1024;
pub const MAX_TREE_SITTER_PARSE_BYTES: usize = 512 * 1024;
pub const MAX_CAPTURE_ITERATIONS: usize = 250_000;
pub const MAX_SYMBOL_NAME_LEN: usize = 96;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeGrammarSpec {
    pub language: String,
    pub library_path: PathBuf,
    pub symbol: String,
    pub highlights_path: PathBuf,
    pub extensions: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeGrammarInfo {
    pub language: String,
    pub library_path: PathBuf,
    pub highlights_path: PathBuf,
    pub symbol: String,
    pub abi_version: usize,
}

enum GrammarBacking {
    Static,
    #[expect(
        dead_code,
        reason = "retains loaded dynamic library until grammar drops"
    )]
    Dynamic(Arc<Library>),
}

/// Compiled Tree-sitter grammar paired with its `highlights.scm` query,
/// supporting both statically linked built-in grammars and dynamically loaded
/// user grammar libraries.
///
/// Field declaration order matters: `query` and `language` may borrow symbols
/// from a loaded dynamic library and MUST be dropped before `_backing` unloads.
pub struct TreeSitterGrammar {
    language: Language,
    query: Query,
    capture_kinds: Vec<TokenKind>,
    info: Option<NativeGrammarInfo>,
    _backing: GrammarBacking,
}

impl TreeSitterGrammar {
    pub fn from_static(
        _language: &str,
        ts_lang: Language,
        highlights_query: &str,
    ) -> Result<Self, String> {
        let abi_version = ts_lang.abi_version();
        if !(MIN_COMPATIBLE_LANGUAGE_VERSION..=LANGUAGE_VERSION).contains(&abi_version) {
            return Err(format!(
                "incompatible Tree-sitter ABI version {abi_version} (supported {MIN_COMPATIBLE_LANGUAGE_VERSION}..={LANGUAGE_VERSION})"
            ));
        }
        let query = Query::new(&ts_lang, highlights_query)
            .map_err(|err| format!("invalid highlights.scm query: {err}"))?;
        let capture_kinds = query
            .capture_names()
            .iter()
            .map(|name| capture_name_to_token_kind(name))
            .collect::<Vec<TokenKind>>();
        Ok(Self {
            language: ts_lang,
            query,
            capture_kinds,
            info: None,
            _backing: GrammarBacking::Static,
        })
    }

    pub fn info(&self) -> Option<&NativeGrammarInfo> {
        self.info.as_ref()
    }

    pub fn highlight_lines(&self, lines: &[String]) -> Option<Vec<Vec<StyledSpan>>> {
        if lines.is_empty() {
            return Some(Vec::new());
        }
        let mut total_bytes = 0usize;
        let mut line_starts = Vec::with_capacity(lines.len());
        for (idx, line) in lines.iter().enumerate() {
            line_starts.push(total_bytes);
            total_bytes = total_bytes.checked_add(line.len())?;
            if idx + 1 < lines.len() {
                total_bytes = total_bytes.checked_add(1)?;
            }
            if total_bytes > MAX_TREE_SITTER_PARSE_BYTES {
                return None;
            }
        }

        let mut source = String::with_capacity(total_bytes);
        for (idx, line) in lines.iter().enumerate() {
            if idx > 0 {
                source.push('\n');
            }
            source.push_str(line);
        }

        let mut parser = Parser::new();
        parser.set_language(&self.language).ok()?;
        let tree = parser.parse(source.as_bytes(), None)?;

        let mut per_line_ranges: Vec<Vec<(usize, usize, TokenKind)>> =
            vec![Vec::new(); lines.len()];
        let mut cursor = QueryCursor::new();
        let mut captures = cursor.captures(&self.query, tree.root_node(), source.as_bytes());
        let mut iterations = 0usize;

        while let Some((mat, capture_index)) = captures.next() {
            iterations += 1;
            if iterations > MAX_CAPTURE_ITERATIONS {
                break;
            }
            let Some(capture) = mat.captures().get(*capture_index) else {
                continue;
            };
            let kind = self
                .capture_kinds
                .get(capture.index as usize)
                .copied()
                .unwrap_or(TokenKind::Plain);
            if kind == TokenKind::Plain {
                continue;
            }
            let range = capture.node.byte_range();
            if range.start >= range.end || range.start >= source.len() {
                continue;
            }
            let cap_end = range.end.min(source.len());
            map_byte_range_to_lines(
                &line_starts,
                lines,
                range.start,
                cap_end,
                kind,
                &mut per_line_ranges,
            );
        }

        let mut output = Vec::with_capacity(lines.len());
        for (idx, line) in lines.iter().enumerate() {
            output.push(resolve_line_spans(line, &per_line_ranges[idx]));
        }
        Some(output)
    }
}

pub fn load_native_grammar(spec: &NativeGrammarSpec) -> Result<TreeSitterGrammar, String> {
    if !valid_symbol_name(&spec.symbol) {
        return Err(format!("invalid Tree-sitter symbol name '{}'", spec.symbol));
    }

    let lib_meta = std::fs::symlink_metadata(&spec.library_path)
        .map_err(|err| format!("failed to stat grammar library: {err}"))?;
    if lib_meta.file_type().is_symlink() || !lib_meta.is_file() {
        return Err("grammar library must be a regular non-symlink file".to_owned());
    }
    if lib_meta.len() == 0 || lib_meta.len() > MAX_GRAMMAR_NATIVE_BYTES {
        return Err(format!(
            "grammar library size {} exceeds limit {MAX_GRAMMAR_NATIVE_BYTES}",
            lib_meta.len()
        ));
    }

    let query_bytes = read_bounded_regular_file(&spec.highlights_path, MAX_HIGHLIGHTS_QUERY_BYTES)
        .ok_or_else(|| "highlights.scm must be a regular non-symlink UTF-8 file".to_owned())?;
    let query_src = String::from_utf8(query_bytes)
        .map_err(|err| format!("highlights.scm is not valid UTF-8: {err}"))?;

    // SAFETY: User-configured native Tree-sitter grammar inside the isolated
    // OffscreenPane OS sandbox. The file path was validated as a bounded,
    // non-symlink regular file before loading.
    let library = unsafe { Library::new(&spec.library_path) }
        .map_err(|err| format!("failed to load grammar library: {err}"))?;
    let library = Arc::new(library);

    let sym_bytes = spec.symbol.as_bytes();
    type LangFn = unsafe extern "C" fn() -> *const tree_sitter::ffi::TSLanguage;
    // SAFETY: Symbol name is strictly validated as a C identifier and matches
    // the standard Tree-sitter grammar export signature.
    let raw_lang = unsafe {
        let func: libloading::Symbol<'_, LangFn> = library
            .get(sym_bytes)
            .map_err(|err| format!("symbol '{}' not found: {err}", spec.symbol))?;
        func()
    };
    if raw_lang.is_null() {
        return Err(format!("symbol '{}' returned NULL TSLanguage", spec.symbol));
    }

    // SAFETY: `raw_lang` is non-null and backed by `library`, which is retained
    // for the full lifetime of `LoadedNativeGrammar`.
    let language = unsafe { Language::from_raw(raw_lang) };
    let abi_version = language.abi_version();
    if !(MIN_COMPATIBLE_LANGUAGE_VERSION..=LANGUAGE_VERSION).contains(&abi_version) {
        return Err(format!(
            "incompatible Tree-sitter ABI version {abi_version} (supported {MIN_COMPATIBLE_LANGUAGE_VERSION}..={LANGUAGE_VERSION})"
        ));
    }

    let query = Query::new(&language, &query_src)
        .map_err(|err| format!("invalid highlights.scm query: {err}"))?;
    let capture_kinds = query
        .capture_names()
        .iter()
        .map(|name| capture_name_to_token_kind(name))
        .collect::<Vec<TokenKind>>();

    Ok(TreeSitterGrammar {
        language,
        query,
        capture_kinds,
        info: Some(NativeGrammarInfo {
            language: spec.language.clone(),
            library_path: spec.library_path.clone(),
            highlights_path: spec.highlights_path.clone(),
            symbol: spec.symbol.clone(),
            abi_version,
        }),
        _backing: GrammarBacking::Dynamic(library),
    })
}

pub fn valid_symbol_name(name: &str) -> bool {
    if name.is_empty() || name.len() > MAX_SYMBOL_NAME_LEN {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

pub fn default_symbol_for_language(lang: &str) -> String {
    format!("tree_sitter_{}", lang.replace('-', "_"))
}

pub fn confine_relative_path(base: &Path, rel: &str) -> Option<PathBuf> {
    if rel.is_empty() || rel.contains('\0') {
        return None;
    }
    let candidate_rel = Path::new(rel);
    if candidate_rel.is_absolute() {
        return None;
    }
    let mut resolved = base.to_path_buf();
    for component in candidate_rel.components() {
        match component {
            Component::Normal(part) => resolved.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    let meta = std::fs::symlink_metadata(&resolved).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    Some(resolved)
}

pub fn capture_name_to_token_kind(name: &str) -> TokenKind {
    match name {
        "variable.builtin" | "constant.builtin" => return TokenKind::Constant,
        "keyword.operator" | "punctuation" | "punctuation.bracket" | "punctuation.delimiter" => {
            return TokenKind::Operator;
        }
        "type.builtin" => return TokenKind::Type,
        "function.builtin" | "function.macro" | "text.uri" => return TokenKind::Function,
        "text.title" | "markup.heading" => return TokenKind::Keyword,
        "text.literal" | "markup.raw" | "markup.inline" => return TokenKind::String,
        "markup.link" => return TokenKind::Function,
        "markup.italic" | "markup.bold" => return TokenKind::Type,
        _ => {}
    }
    let head = name.split('.').next().unwrap_or(name);
    match head {
        "comment" => TokenKind::Comment,
        "string" | "escape" | "character" => TokenKind::String,
        "number" | "float" | "boolean" => TokenKind::Number,
        "keyword" | "conditional" | "repeat" | "include" | "exception" => TokenKind::Keyword,
        "type" | "constructor" | "namespace" | "module" => TokenKind::Type,
        "function" | "method" => TokenKind::Function,
        "attribute" | "property" | "field" | "label" | "tag" => TokenKind::Attribute,
        "constant" => TokenKind::Constant,
        "operator" | "punctuation" => TokenKind::Operator,
        "embedded" => TokenKind::Plain,
        _ => TokenKind::Plain,
    }
}

fn map_byte_range_to_lines(
    line_starts: &[usize],
    lines: &[String],
    cap_start: usize,
    cap_end: usize,
    kind: TokenKind,
    per_line_ranges: &mut [Vec<(usize, usize, TokenKind)>],
) {
    let first_line = match line_starts.binary_search(&cap_start) {
        Ok(idx) => idx,
        Err(idx) => idx.saturating_sub(1),
    };
    for line_idx in first_line..lines.len() {
        let line_start = line_starts[line_idx];
        if line_start >= cap_end {
            break;
        }
        let line_len = lines[line_idx].len();
        let local_start = cap_start.saturating_sub(line_start).min(line_len);
        let local_end = cap_end.saturating_sub(line_start).min(line_len);
        if local_start < local_end {
            per_line_ranges[line_idx].push((local_start, local_end, kind));
        }
    }
}

pub(crate) fn resolve_line_spans(
    line: &str,
    raw_ranges: &[(usize, usize, TokenKind)],
) -> Vec<StyledSpan> {
    if line.is_empty() {
        return Vec::new();
    }
    if raw_ranges.is_empty() {
        return vec![StyledSpan {
            start: 0,
            end: line.len(),
            kind: TokenKind::Plain,
        }];
    }

    let mut sorted: Vec<(usize, usize, TokenKind)> = raw_ranges.to_vec();
    // Paint wider outer captures before narrower inner captures so specific child
    // tokens (e.g. `@escape` inside `@string`) are not clobbered.
    sorted.sort_by(|a, b| {
        let len_a = a.1.saturating_sub(a.0);
        let len_b = b.1.saturating_sub(b.0);
        len_b.cmp(&len_a)
    });

    let mut per_byte = vec![TokenKind::Plain; line.len()];
    for (start, end, kind) in sorted {
        let s = start.min(line.len());
        let e = end.min(line.len());
        if s >= e || !line.is_char_boundary(s) || !line.is_char_boundary(e) {
            continue;
        }
        for slot in &mut per_byte[s..e] {
            *slot = kind;
        }
    }

    let mut spans = Vec::new();
    let mut run_start = 0usize;
    let mut run_kind = per_byte[0];
    for (idx, &kind) in per_byte.iter().enumerate().skip(1) {
        if kind != run_kind && line.is_char_boundary(idx) {
            spans.push(StyledSpan {
                start: run_start,
                end: idx,
                kind: run_kind,
            });
            run_start = idx;
            run_kind = kind;
        }
    }
    spans.push(StyledSpan {
        start: run_start,
        end: line.len(),
        kind: run_kind,
    });
    spans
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_tree_sitter_capture_names_to_token_kinds() {
        assert_eq!(capture_name_to_token_kind("comment"), TokenKind::Comment);
        assert_eq!(
            capture_name_to_token_kind("comment.documentation"),
            TokenKind::Comment
        );
        assert_eq!(
            capture_name_to_token_kind("string.special"),
            TokenKind::String
        );
        assert_eq!(capture_name_to_token_kind("number"), TokenKind::Number);
        assert_eq!(capture_name_to_token_kind("boolean"), TokenKind::Number);
        assert_eq!(
            capture_name_to_token_kind("keyword.function"),
            TokenKind::Keyword
        );
        assert_eq!(capture_name_to_token_kind("type.builtin"), TokenKind::Type);
        assert_eq!(
            capture_name_to_token_kind("function.method"),
            TokenKind::Function
        );
        assert_eq!(
            capture_name_to_token_kind("attribute"),
            TokenKind::Attribute
        );
        assert_eq!(
            capture_name_to_token_kind("constant.builtin"),
            TokenKind::Constant
        );
        assert_eq!(capture_name_to_token_kind("operator"), TokenKind::Operator);
        assert_eq!(capture_name_to_token_kind("variable"), TokenKind::Plain);
    }

    #[test]
    fn resolves_overlapping_and_multiline_utf8_spans_cleanly() {
        let line = "fn 한글()";
        let spans = resolve_line_spans(
            line,
            &[
                (0, line.len(), TokenKind::Plain),
                (0, 2, TokenKind::Keyword),
                (3, 9, TokenKind::Function),
            ],
        );
        assert_eq!(
            spans,
            vec![
                StyledSpan {
                    start: 0,
                    end: 2,
                    kind: TokenKind::Keyword,
                },
                StyledSpan {
                    start: 2,
                    end: 3,
                    kind: TokenKind::Plain,
                },
                StyledSpan {
                    start: 3,
                    end: 9,
                    kind: TokenKind::Function,
                },
                StyledSpan {
                    start: 9,
                    end: 11,
                    kind: TokenKind::Plain,
                },
            ]
        );

        let lines = vec!["/* a".to_owned(), "b */ x".to_owned()];
        let starts = vec![0usize, 5usize];
        let mut per_line = vec![Vec::new(); 2];
        map_byte_range_to_lines(&starts, &lines, 0, 9, TokenKind::Comment, &mut per_line);
        assert_eq!(per_line[0], vec![(0, 4, TokenKind::Comment)]);
        assert_eq!(per_line[1], vec![(0, 4, TokenKind::Comment)]);
    }

    #[test]
    fn validates_symbol_names_and_confines_relative_paths() {
        assert!(valid_symbol_name("tree_sitter_rust"));
        assert!(valid_symbol_name("_ts_lang_1"));
        assert!(!valid_symbol_name(""));
        assert!(!valid_symbol_name("123bad"));
        assert!(!valid_symbol_name("foo;rm"));
        assert!(!valid_symbol_name(&"a".repeat(MAX_SYMBOL_NAME_LEN + 1)));
        assert_eq!(
            default_symbol_for_language("c-sharp"),
            "tree_sitter_c_sharp"
        );

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("highlights.scm");
        std::fs::write(&file, "(id) @keyword").unwrap();
        assert_eq!(
            confine_relative_path(dir.path(), "highlights.scm"),
            Some(file)
        );
        assert_eq!(confine_relative_path(dir.path(), "../escape.so"), None);
        assert_eq!(confine_relative_path(dir.path(), "/etc/passwd"), None);
        assert_eq!(confine_relative_path(dir.path(), "missing.so"), None);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_null_and_bad_abi_and_loads_valid_native_shared_library() {
        use std::process::Command;

        if Command::new("cc").arg("--version").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let src_path = dir.path().join("mini.c");
        let so_path = dir
            .path()
            .join(format!("libmini.{}", std::env::consts::DLL_EXTENSION));
        let query_path = dir.path().join("highlights.scm");
        std::fs::write(&query_path, "(word) @keyword\n").unwrap();

        let c_src = format!(
            r#"
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

typedef uint16_t TSStateId;
typedef uint16_t TSSymbol;
typedef uint16_t TSFieldId;

typedef struct {{
  bool visible;
  bool named;
  bool supertype;
}} TSSymbolMetadata;

typedef struct {{
  uint16_t lex_state;
  uint16_t external_lex_state;
  uint16_t reserved_word_set_id;
}} TSLexerMode;

typedef enum {{
  TSParseActionTypeShift,
  TSParseActionTypeReduce,
  TSParseActionTypeAccept,
  TSParseActionTypeRecover,
}} TSParseActionType;

typedef union {{
  struct {{
    uint8_t type;
    TSStateId state;
    bool extra;
    bool repetition;
  }} shift;
  struct {{
    uint8_t type;
    uint8_t child_count;
    TSSymbol symbol;
    int16_t dynamic_precedence;
    uint16_t production_id;
  }} reduce;
  uint8_t type;
}} TSParseAction;

typedef union {{
  TSParseAction action;
  struct {{
    uint8_t count;
    bool reusable;
  }} entry;
}} TSParseActionEntry;

typedef struct {{
  uint16_t index;
  uint16_t length;
}} TSMapSlice;

typedef struct {{
  uint16_t field_id;
  uint8_t child_index;
  bool inherited;
}} TSFieldMapEntry;

typedef struct TSLexer TSLexer;
struct TSLexer {{
  int32_t lookahead;
  TSSymbol result_symbol;
  void (*advance)(TSLexer *, bool);
  void (*mark_end)(TSLexer *);
  uint32_t (*get_column)(TSLexer *);
  bool (*is_at_included_range_start)(const TSLexer *);
  bool (*eof)(const TSLexer *);
  void (*log)(const TSLexer *, const char *, ...);
}};

typedef struct {{
  uint8_t major_version;
  uint8_t minor_version;
  uint8_t patch_version;
}} TSLanguageMetadata;

typedef struct {{
  uint32_t abi_version;
  uint32_t symbol_count;
  uint32_t alias_count;
  uint32_t token_count;
  uint32_t external_token_count;
  uint32_t state_count;
  uint32_t large_state_count;
  uint32_t production_id_count;
  uint32_t field_count;
  uint16_t max_alias_sequence_length;
  const uint16_t *parse_table;
  const uint16_t *small_parse_table;
  const uint32_t *small_parse_table_map;
  const TSParseActionEntry *parse_actions;
  const char * const *symbol_names;
  const char * const *field_names;
  const TSMapSlice *field_map_slices;
  const TSFieldMapEntry *field_map_entries;
  const TSSymbolMetadata *symbol_metadata;
  const TSSymbol *public_symbol_map;
  const uint16_t *alias_map;
  const TSSymbol *alias_sequences;
  const TSLexerMode *lex_modes;
  bool (*lex_fn)(TSLexer *, TSStateId);
  bool (*keyword_lex_fn)(TSLexer *, TSStateId);
  TSSymbol keyword_capture_token;
  struct {{
    const bool *states;
    const TSSymbol *symbol_map;
    void *(*create)(void);
    void (*destroy)(void *);
    bool (*scan)(void *, TSLexer *, const bool *);
    unsigned (*serialize)(void *, char *);
    void (*deserialize)(void *, const char *, unsigned);
  }} external_scanner;
  const TSStateId *primary_state_ids;
  const char *name;
  const TSSymbol *reserved_words;
  uint16_t max_reserved_word_set_size;
  uint32_t supertype_count;
  const TSSymbol *supertype_symbols;
  const TSMapSlice *supertype_map_slices;
  const TSSymbol *supertype_map_entries;
  TSLanguageMetadata metadata;
}} TSLanguage;

static const TSLanguage BAD_ABI_LANG = {{
  .abi_version = 1,
}};

const TSLanguage *tree_sitter_null(void) {{
  return NULL;
}}

const TSLanguage *tree_sitter_bad_abi(void) {{
  return &BAD_ABI_LANG;
}}

enum {{
  sym_word = 1,
  sym_source_file = 2,
}};

static const char * const ts_symbol_names[] = {{
  [0] = "end",
  [sym_word] = "word",
  [sym_source_file] = "source_file",
}};

static const TSSymbol ts_symbol_map[] = {{
  [0] = 0,
  [sym_word] = sym_word,
  [sym_source_file] = sym_source_file,
}};

static const TSSymbolMetadata ts_symbol_metadata[] = {{
  [0] = {{ .visible = false, .named = true }},
  [sym_word] = {{ .visible = true, .named = true }},
  [sym_source_file] = {{ .visible = true, .named = true }},
}};

static const TSStateId ts_primary_state_ids[] = {{
  [0] = 0,
  [1] = 1,
  [2] = 2,
  [3] = 3,
}};

static const uint16_t ts_parse_table[] = {{
  /* state 0 (error recovery placeholder) */
  0, 0, 0,
  /* state 1 (start): end -> 0, word -> shift(3) at 1, source_file -> goto state 2 */
  0, 1, 2,
  /* state 2 (after source_file): end -> accept at 3 */
  3, 0, 0,
  /* state 3 (after word): end -> reduce(source_file, 1) at 5 */
  5, 0, 0,
}};

static const TSParseActionEntry ts_parse_actions[] = {{
  [0] = {{ .entry = {{ .count = 0, .reusable = false }} }},
  [1] = {{ .entry = {{ .count = 1, .reusable = true }} }},
  [2] = {{ .action = {{ .shift = {{ .type = TSParseActionTypeShift, .state = 3 }} }} }},
  [3] = {{ .entry = {{ .count = 1, .reusable = true }} }},
  [4] = {{ .action = {{ .type = TSParseActionTypeAccept }} }},
  [5] = {{ .entry = {{ .count = 1, .reusable = true }} }},
  [6] = {{ .action = {{ .reduce = {{ .type = TSParseActionTypeReduce, .symbol = sym_source_file, .child_count = 1 }} }} }},
}};

static const TSLexerMode ts_lex_modes[] = {{
  [0] = {{ .lex_state = 0, .external_lex_state = 0, .reserved_word_set_id = 0 }},
  [1] = {{ .lex_state = 0, .external_lex_state = 0, .reserved_word_set_id = 0 }},
  [2] = {{ .lex_state = 0, .external_lex_state = 0, .reserved_word_set_id = 0 }},
  [3] = {{ .lex_state = 0, .external_lex_state = 0, .reserved_word_set_id = 0 }},
}};

static bool ts_lex(TSLexer *lexer, TSStateId state) {{
  (void)state;
  while (lexer->lookahead == ' ' || lexer->lookahead == '\n' || lexer->lookahead == '\r' || lexer->lookahead == '\t') {{
    lexer->advance(lexer, true);
  }}
  if (lexer->eof(lexer)) {{
    lexer->result_symbol = 0;
    return true;
  }}
  if ((lexer->lookahead >= 'a' && lexer->lookahead <= 'z') || (lexer->lookahead >= 'A' && lexer->lookahead <= 'Z')) {{
    while ((lexer->lookahead >= 'a' && lexer->lookahead <= 'z') || (lexer->lookahead >= 'A' && lexer->lookahead <= 'Z')) {{
      lexer->advance(lexer, false);
    }}
    lexer->result_symbol = sym_word;
    return true;
  }}
  return false;
}}

static const uint16_t ts_alias_map[] = {{ 0 }};

static const TSLanguage MINI_LANG = {{
  .abi_version = {abi},
  .symbol_count = 3,
  .alias_count = 0,
  .token_count = 2,
  .external_token_count = 0,
  .state_count = 4,
  .large_state_count = 4,
  .production_id_count = 0,
  .field_count = 0,
  .max_alias_sequence_length = 0,
  .parse_table = ts_parse_table,
  .small_parse_table = NULL,
  .small_parse_table_map = NULL,
  .parse_actions = ts_parse_actions,
  .symbol_names = ts_symbol_names,
  .field_names = NULL,
  .field_map_slices = NULL,
  .field_map_entries = NULL,
  .symbol_metadata = ts_symbol_metadata,
  .public_symbol_map = ts_symbol_map,
  .alias_map = ts_alias_map,
  .alias_sequences = NULL,
  .lex_modes = ts_lex_modes,
  .lex_fn = ts_lex,
  .keyword_lex_fn = NULL,
  .keyword_capture_token = 0,
  .external_scanner = {{0}},
  .primary_state_ids = ts_primary_state_ids,
  .name = "mini",
  .reserved_words = NULL,
  .max_reserved_word_set_size = 0,
  .supertype_count = 0,
  .supertype_symbols = NULL,
  .supertype_map_slices = NULL,
  .supertype_map_entries = NULL,
  .metadata = {{ .major_version = 0, .minor_version = 1, .patch_version = 0 }},
}};

const TSLanguage *tree_sitter_mini(void) {{
  return &MINI_LANG;
}}
"#,
            abi = LANGUAGE_VERSION
        );
        std::fs::write(&src_path, c_src).unwrap();
        let status = Command::new("cc")
            .args(["-shared", "-fPIC", "-o"])
            .arg(&so_path)
            .arg(&src_path)
            .status()
            .unwrap();
        assert!(
            status.success(),
            "cc failed to compile mini grammar fixture"
        );

        let null_err = load_native_grammar(&NativeGrammarSpec {
            language: "null".into(),
            library_path: so_path.clone(),
            symbol: "tree_sitter_null".into(),
            highlights_path: query_path.clone(),
            extensions: vec!["mini".into()],
        })
        .err()
        .expect("NULL symbol must be rejected");
        assert!(null_err.contains("NULL"), "unexpected error: {null_err}");

        let abi_err = load_native_grammar(&NativeGrammarSpec {
            language: "badabi".into(),
            library_path: so_path.clone(),
            symbol: "tree_sitter_bad_abi".into(),
            highlights_path: query_path.clone(),
            extensions: vec!["mini".into()],
        })
        .err()
        .expect("incompatible ABI must be rejected");
        assert!(abi_err.contains("ABI"), "unexpected error: {abi_err}");

        // Reject symlinked library path.
        let link_path = dir.path().join("linked.so");
        std::os::unix::fs::symlink(&so_path, &link_path).unwrap();
        let sym_err = load_native_grammar(&NativeGrammarSpec {
            language: "mini".into(),
            library_path: link_path,
            symbol: "tree_sitter_mini".into(),
            highlights_path: query_path.clone(),
            extensions: vec!["mini".into()],
        })
        .err()
        .expect("symlinked library must be rejected");
        assert!(sym_err.contains("symlink"), "unexpected error: {sym_err}");

        // Valid native grammar loads cleanly through GrammarPackRegistry and highlights tokens.
        std::fs::write(
            dir.path().join("grammars.json"),
            serde_json::json!({
                "languages": [{
                    "name": "mini",
                    "extensions": ["mini"],
                    "library": so_path.file_name().unwrap().to_str().unwrap(),
                    "symbol": "tree_sitter_mini",
                    "highlights": "highlights.scm"
                }]
            })
            .to_string(),
        )
        .unwrap();
        let reg = crate::syntax::GrammarPackRegistry::load_from_dir(dir.path());
        assert!(reg.native_grammars().contains_key("mini"));
        let doc = reg.highlight_document("demo.mini", &["hello".to_owned()]);
        assert_eq!(doc.len(), 1);
        assert_eq!(
            doc[0],
            vec![StyledSpan {
                start: 0,
                end: 5,
                kind: TokenKind::Keyword,
            }]
        );
    }

    #[test]
    fn resolve_line_spans_preserves_narrower_inner_captures() {
        let line = "\"hi\\n\"";
        // Simulate narrower @escape (Constant/Number) inside outer @string (String),
        // arriving BEFORE or AFTER the outer capture.
        let spans = resolve_line_spans(
            line,
            &[(3, 5, TokenKind::Number), (0, 6, TokenKind::String)],
        );
        assert_eq!(
            spans,
            vec![
                StyledSpan {
                    start: 0,
                    end: 3,
                    kind: TokenKind::String,
                },
                StyledSpan {
                    start: 3,
                    end: 5,
                    kind: TokenKind::Number,
                },
                StyledSpan {
                    start: 5,
                    end: 6,
                    kind: TokenKind::String,
                },
            ]
        );
    }
}
