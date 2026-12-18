//! Generate `crates/corvid-ghostty-vt-sys/src/bindings.rs` from official
//! libghostty-vt C headers.
//!
//! Run with:
//! `GHOSTTY_SOURCE_DIR=/path/to/libghostty-vt-X.Y.Z cargo run --manifest-path tools/ghostty-bindgen/Cargo.toml`
//!
//! Adapted from ghostty-vt-sys 0.9.0 (Apache-2.0) and libghostty-vt-sys 0.2.2
//! (MIT OR Apache-2.0).

use std::env;
use std::path::PathBuf;

use bindgen::EnumVariation;
use bindgen::callbacks::{EnumVariantValue, IntKind, ItemInfo, ItemKind, ParseCallbacks};
use heck::ToShoutySnakeCase;

fn main() {
    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"));

    let include_dir = if let Ok(dir) = env::var("GHOSTTY_INCLUDE_DIR") {
        PathBuf::from(dir)
    } else if let Ok(src) = env::var("GHOSTTY_SOURCE_DIR") {
        PathBuf::from(src).join("include")
    } else {
        panic!("set GHOSTTY_INCLUDE_DIR or GHOSTTY_SOURCE_DIR to the libghostty-vt headers");
    };

    let header = include_dir.join("ghostty").join("vt.h");
    let out = manifest_dir
        .join("..")
        .join("..")
        .join("crates")
        .join("corvid-ghostty-vt-sys")
        .join("src")
        .join("bindings.rs");

    let builder = bindgen::Builder::default()
        .header(header.to_string_lossy())
        .clang_arg(format!("-I{}", include_dir.to_string_lossy()))
        .clang_arg("-DGHOSTTY_STATIC")
        .clang_arg("-std=c23")
        .allowlist_function("[Gg]hostty.*")
        .allowlist_type("[Gg]hostty.*")
        .allowlist_var("GHOSTTY_.*")
        .generate_cstr(true)
        .derive_default(true)
        .size_t_is_usize(true)
        .default_enum_style(EnumVariation::ModuleConsts)
        .parse_callbacks(Box::new(Callbacks));

    let bindings = builder
        .generate()
        .expect("failed to generate bindings from include/ghostty/vt.h");

    bindings
        .write_to_file(&out)
        .unwrap_or_else(|error| panic!("failed to write bindings to {}: {error}", out.display()));
}

const PREFIXES: &[(&str, &str)] = &[
    ("GhosttyOptimizeMode", "GHOSTTY_OPTIMIZE"),
    ("GhosttyKeyEncoderOption", "GHOSTTY_KEY_ENCODER_OPT"),
    ("GhosttyMouseTrackingMode", "GHOSTTY_MOUSE_TRACKING"),
    ("GhosttyMouseEncoderOption", "GHOSTTY_MOUSE_ENCODER_OPT"),
    ("GhosttySgrAttributeTag", "GHOSTTY_SGR_ATTR"),
    ("GhosttyOscCommandData", "GHOSTTY_OSC_DATA"),
    ("GhosttyOscCommandType", "GHOSTTY_OSC_COMMAND"),
    ("GhosttyTerminalOption", "GHOSTTY_TERMINAL_OPT"),
    ("GhosttyStyleColorTag", "GHOSTTY_STYLE_COLOR"),
    ("GhosttyRowSemanticPrompt", "GHOSTTY_ROW_SEMANTIC"),
    ("GhosttyCellSemanticContent", "GHOSTTY_CELL_SEMANTIC"),
    ("GhosttyCellContentTag", "GHOSTTY_CELL_CONTENT"),
    ("GhosttySizeReportStyle", "GHOSTTY_SIZE_REPORT"),
    ("GhosttyModeReportState", "GHOSTTY_MODE_REPORT"),
    ("GhosttyFocusEvent", "GHOSTTY_FOCUS"),
    ("GhosttyResult", "GHOSTTY_"),
    (
        "GhosttySelectionGestureEventOption",
        "GHOSTTY_SELECTION_GESTURE_EVENT_OPT",
    ),
    ("GhosttySearchOption", "GHOSTTY_SEARCH_OPT"),
    (
        "GhosttySnapshotDecoderOption",
        "GHOSTTY_SNAPSHOT_DECODER_OPT",
    ),
    ("GhosttySysOption", "GHOSTTY_SYS_OPT"),
    (
        "GhosttyTerminalUnknownSequenceTag",
        "GHOSTTY_TERMINAL_UNKNOWN_SEQUENCE",
    ),
];

#[derive(Debug)]
struct Callbacks;

impl ParseCallbacks for Callbacks {
    fn item_name(&self, item_info: ItemInfo) -> Option<String> {
        let prefix = match item_info.kind {
            // Do not rename functions since bindgen unconditionally prefixes
            // the `link_name` with `\u{1}`, which breaks on Apple platforms.
            ItemKind::Function => return None,
            ItemKind::Var => "GHOSTTY_",
            _ => "Ghostty",
        };
        Some(item_info.name.trim_start_matches(prefix).to_string())
    }

    fn enum_variant_name(
        &self,
        enum_name: Option<&str>,
        original_variant_name: &str,
        _variant_value: EnumVariantValue,
    ) -> Option<String> {
        let enum_name = enum_name?;

        let shouty = enum_name.to_shouty_snake_case();
        let mut candidates: Vec<String> = PREFIXES
            .iter()
            .filter(|(name, _)| *name == enum_name)
            .map(|(_, prefix)| (*prefix).to_string())
            .collect();
        candidates.push(shouty.clone());
        if let Some(base) = shouty.strip_suffix("_OPTION") {
            candidates.push(format!("{base}_OPT"));
        }
        for suffix in ["_TAG", "_KIND"] {
            if let Some(base) = shouty.strip_suffix(suffix) {
                candidates.push(base.to_string());
            }
        }
        let transformed = candidates
            .iter()
            .find_map(|prefix| {
                let prefix = format!("{}_", prefix.trim_end_matches('_'));
                original_variant_name.strip_prefix(prefix.as_str())
            })
            .unwrap_or(original_variant_name);

        Some(transformed.to_string())
    }

    fn process_comment(&self, comment: &str) -> Option<String> {
        Some(
            comment
                .lines()
                .filter(|line| !line.trim().starts_with('@'))
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }

    fn int_macro(&self, name: &str, _value: i64) -> Option<IntKind> {
        if name.starts_with("GHOSTTY_DA_") || name.starts_with("GHOSTTY_MODS_") {
            Some(IntKind::U16)
        } else if name.starts_with("GHOSTTY_KITTY_KEY_") || name.starts_with("GHOSTTY_COLOR_NAMED_")
        {
            Some(IntKind::U8)
        } else {
            None
        }
    }
}
