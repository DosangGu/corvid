use tree_sitter::Language;

use super::native::TreeSitterGrammar;

struct BuiltinSpec {
    language: &'static str,
    extensions: &'static [&'static str],
    language_fn: fn() -> Language,
    highlights_query: &'static str,
}

fn rust_lang() -> Language {
    tree_sitter_rust::LANGUAGE.into()
}

fn typescript_lang() -> Language {
    tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()
}

fn tsx_lang() -> Language {
    tree_sitter_typescript::LANGUAGE_TSX.into()
}

fn javascript_lang() -> Language {
    tree_sitter_javascript::LANGUAGE.into()
}

fn python_lang() -> Language {
    tree_sitter_python::LANGUAGE.into()
}

fn go_lang() -> Language {
    tree_sitter_go::LANGUAGE.into()
}

fn c_lang() -> Language {
    tree_sitter_c::LANGUAGE.into()
}

fn cpp_lang() -> Language {
    tree_sitter_cpp::LANGUAGE.into()
}

fn json_lang() -> Language {
    tree_sitter_json::LANGUAGE.into()
}

fn toml_lang() -> Language {
    tree_sitter_toml_ng::LANGUAGE.into()
}

fn yaml_lang() -> Language {
    tree_sitter_yaml::LANGUAGE.into()
}

fn bash_lang() -> Language {
    tree_sitter_bash::LANGUAGE.into()
}

fn markdown_lang() -> Language {
    tree_sitter_md::LANGUAGE.into()
}

const BUILTIN_SPECS: &[BuiltinSpec] = &[
    BuiltinSpec {
        language: "rust",
        extensions: &["rs"],
        language_fn: rust_lang,
        highlights_query: tree_sitter_rust::HIGHLIGHTS_QUERY,
    },
    BuiltinSpec {
        language: "typescript",
        extensions: &["ts", "mts", "cts"],
        language_fn: typescript_lang,
        highlights_query: tree_sitter_typescript::HIGHLIGHTS_QUERY,
    },
    BuiltinSpec {
        language: "tsx",
        extensions: &["tsx"],
        language_fn: tsx_lang,
        highlights_query: tree_sitter_typescript::HIGHLIGHTS_QUERY,
    },
    BuiltinSpec {
        language: "javascript",
        extensions: &["js", "mjs", "cjs", "jsx"],
        language_fn: javascript_lang,
        highlights_query: tree_sitter_javascript::HIGHLIGHT_QUERY,
    },
    BuiltinSpec {
        language: "python",
        extensions: &["py", "pyi"],
        language_fn: python_lang,
        highlights_query: tree_sitter_python::HIGHLIGHTS_QUERY,
    },
    BuiltinSpec {
        language: "go",
        extensions: &["go"],
        language_fn: go_lang,
        highlights_query: tree_sitter_go::HIGHLIGHTS_QUERY,
    },
    BuiltinSpec {
        language: "c",
        extensions: &["c", "h"],
        language_fn: c_lang,
        highlights_query: tree_sitter_c::HIGHLIGHT_QUERY,
    },
    BuiltinSpec {
        language: "cpp",
        extensions: &["cc", "cpp", "cxx", "hpp", "hh", "hxx"],
        language_fn: cpp_lang,
        highlights_query: tree_sitter_cpp::HIGHLIGHT_QUERY,
    },
    BuiltinSpec {
        language: "json",
        extensions: &["json"],
        language_fn: json_lang,
        highlights_query: tree_sitter_json::HIGHLIGHTS_QUERY,
    },
    BuiltinSpec {
        language: "toml",
        extensions: &["toml"],
        language_fn: toml_lang,
        highlights_query: tree_sitter_toml_ng::HIGHLIGHTS_QUERY,
    },
    BuiltinSpec {
        language: "yaml",
        extensions: &["yml", "yaml"],
        language_fn: yaml_lang,
        highlights_query: tree_sitter_yaml::HIGHLIGHTS_QUERY,
    },
    BuiltinSpec {
        language: "bash",
        extensions: &["sh", "bash", "zsh"],
        language_fn: bash_lang,
        highlights_query: tree_sitter_bash::HIGHLIGHT_QUERY,
    },
    BuiltinSpec {
        language: "markdown",
        extensions: &["md", "markdown"],
        language_fn: markdown_lang,
        highlights_query: tree_sitter_md::HIGHLIGHT_QUERY_BLOCK,
    },
];

pub(super) fn load_builtin_grammars() -> Vec<(String, &'static [&'static str], TreeSitterGrammar)> {
    let mut out = Vec::with_capacity(BUILTIN_SPECS.len());
    for spec in BUILTIN_SPECS {
        if let Ok(grammar) = TreeSitterGrammar::from_static(
            spec.language,
            (spec.language_fn)(),
            spec.highlights_query,
        ) {
            out.push((spec.language.to_owned(), spec.extensions, grammar));
        }
    }
    out
}
