# Corvid Rust LSP Usage

- Prefer the `corvid-rust-lsp` MCP tools (`get_inlay_hints`, `get_hover`, `get_definition`, `go_to_type_definition`, `go_to_implementation`, `get_references`) over text search when resolving non-obvious inferred Rust types, trait implementations, or cross-crate references.
- Prefer `symbol_name` addressing over counting columns, and use `get_inlay_hints` over a range instead of repeated per-line `get_hover` calls.
- `rust-analyzer` starts on demand (`mcpls.toml`), so avoid invoking LSP tools for trivial doc/text edits or types that are already obvious at the call site.
