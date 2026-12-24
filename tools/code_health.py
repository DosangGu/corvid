#!/usr/bin/env python3
"""Collect deterministic repository code health metrics and render reports.

Usage:
  python3 tools/code_health.py --mode static
  python3 tools/code_health.py --mode full --xvfb --baseline prev/health.json
  python3 tools/code_health.py update-issue --health-json target/code-health/health.json --summary-md target/code-health/summary.md --repo-slug owner/repo
"""

from __future__ import annotations

import argparse
import collections
import datetime as dt
import json
import os
import platform
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path
from typing import Any

SCHEMA_VERSION = 1

HISTORY_START = "<!-- code-health-history:start -->"
HISTORY_END = "<!-- code-health-history:end -->"
HISTORY_HEADER = (
    "| Date | Commit | Mode | Lines % | Fn % | Cmp | Unwrap | Unsafe(M) | Dup Deps | Top Hotspot | Run |\n"
    "| --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | --- | --- |"
)

COMPLEXITY_LINTS = (
    "clippy::cognitive_complexity",
    "clippy::too_many_lines",
    "clippy::too_many_arguments",
    "clippy::type_complexity",
    "clippy::large_enum_variant",
    "clippy::large_futures",
)

EXTENDED_CLIPPY_ARGS = [
    "-W", "clippy::cognitive_complexity",
    "-W", "clippy::too_many_lines",
    "-W", "clippy::too_many_arguments",
    "-W", "clippy::type_complexity",
    "-W", "clippy::large_enum_variant",
    "-W", "clippy::large_futures",
    "-W", "clippy::unwrap_used",
    "-W", "clippy::expect_used",
    "-W", "clippy::panic",
    "-W", "clippy::todo",
    "-W", "clippy::dbg_macro",
    "-W", "clippy::pedantic",
]

UNSAFE_RE = re.compile(r"\bunsafe\s*(?:\{|fn\b|impl\b|trait\b|extern\b)")
UNWRAP_RE = re.compile(r"\.\s*unwrap\s*\(")
EXPECT_RE = re.compile(r"\.\s*expect\s*\(")
PANIC_RE = re.compile(r"\bpanic\s*!")
TODO_MACRO_RE = re.compile(r"\btodo\s*!")
UNIMPL_RE = re.compile(r"\bunimplemented\s*!")
ALLOW_RE = re.compile(r"#\s*!?\s*\[\s*allow\s*\(([^]]+)\)\s*\]")
TEST_ATTR_RE = re.compile(
    r"#\s*\[\s*(?:(?:[a-zA-Z0-9_]+::)+test|test)\s*(?:\([^)]*\))?\s*\]"
)
DEBT_RE = re.compile(r"\b(TODO|FIXME|HACK)\s*:")
ISSUE_URL_RE = re.compile(r"Issue URL\s*:", re.IGNORECASE)
CFG_TEST_RE = re.compile(r"#\s*\[\s*cfg\s*\(\s*(?:all\s*\(\s*)?test\b")
FIX_COMMIT_RE = re.compile(r"^fix(?:\([^)]*\))?!?:")
DUP_HDR_RE = re.compile(r"^([a-zA-Z0-9_-]+) v([0-9][^ ]*)")
TEST_RESULT_RE = re.compile(
    r"^test result: (\w+)\. (\d+) passed; (\d+) failed; (\d+) ignored; (\d+) measured; (\d+) filtered out"
)
TEST_FAIL_RE = re.compile(r"^test (\S+) \.\.\. FAILED")

METRIC_PATTERNS = {
    "clippy::cognitive_complexity": re.compile(r"complexity of \((\d+)/"),
    "clippy::too_many_lines": re.compile(r"has too many lines \((\d+)/"),
    "clippy::too_many_arguments": re.compile(r"too many arguments \((\d+)/"),
    "clippy::large_enum_variant": re.compile(r"at least (\d+) bytes"),
    "clippy::large_futures": re.compile(r"size of (\d+) bytes"),
}


def run_cmd(
    args: list[str],
    cwd: Path,
    env: dict[str, str] | None = None,
    stdout_path: Path | None = None,
    stderr_path: Path | None = None,
    combine_stderr: bool = False,
) -> tuple[int, str, str]:
    """Run a command without raising on non-zero exit codes."""
    if stdout_path is not None:
        stdout_path.parent.mkdir(parents=True, exist_ok=True)
        err_target = stderr_path if (stderr_path is not None and not combine_stderr) else None
        if err_target is not None:
            err_target.parent.mkdir(parents=True, exist_ok=True)
            with stdout_path.open("w", encoding="utf-8") as out_fh, err_target.open("w", encoding="utf-8") as err_fh:
                proc = subprocess.run(args, cwd=cwd, env=env, stdout=out_fh, stderr=err_fh, text=True)
            return proc.returncode, "", ""
        with stdout_path.open("w", encoding="utf-8") as out_fh:
            err_pipe = subprocess.STDOUT if combine_stderr else subprocess.PIPE
            proc = subprocess.run(args, cwd=cwd, env=env, stdout=out_fh, stderr=err_pipe, text=True, errors="replace")
        return proc.returncode, "", proc.stderr or ""

    proc = subprocess.run(
        args,
        cwd=cwd,
        env=env,
        capture_output=True,
        text=True,
        errors="replace",
    )
    return proc.returncode, proc.stdout, proc.stderr


def run_git(repo: Path, args: list[str]) -> str:
    code, out, err = run_cmd(["git", *args], cwd=repo)
    if code != 0:
        raise RuntimeError(f"git {' '.join(args)} failed ({code}): {err.strip()}")
    return out


def strip_strings_and_comments(text: str) -> tuple[list[str], list[str]]:
    """Return (code_only_lines, comment_lines_raw) preserving line count."""
    n = len(text)
    i = 0
    in_block = 0
    in_str = False
    raw_hashes = -1
    code_chars: list[str] = []
    comment_chars: list[str] = []

    while i < n:
        ch = text[i]
        nxt = text[i + 1] if i + 1 < n else ""

        if in_block > 0:
            if ch == "/" and nxt == "*":
                in_block += 1
                code_chars.append("  ")
                comment_chars.append("/*")
                i += 2
            elif ch == "*" and nxt == "/":
                in_block -= 1
                code_chars.append("  ")
                comment_chars.append("*/")
                i += 2
            elif ch == "\n":
                code_chars.append("\n")
                comment_chars.append("\n")
                i += 1
            else:
                code_chars.append(" ")
                comment_chars.append(ch)
                i += 1
            continue

        if raw_hashes >= 0:
            if ch == '"':
                j = i + 1
                cnt = 0
                while j < n and text[j] == "#" and cnt < raw_hashes:
                    cnt += 1
                    j += 1
                if cnt == raw_hashes:
                    code_chars.append('"' + ("#" * raw_hashes))
                    comment_chars.append(" " * (1 + raw_hashes))
                    raw_hashes = -1
                    i = j
                    continue
            if ch == "\n":
                code_chars.append("\n")
                comment_chars.append("\n")
            else:
                code_chars.append(" ")
                comment_chars.append(" ")
            i += 1
            continue

        if in_str:
            if ch == "\\" and i + 1 < n:
                if text[i + 1] == "\n":
                    code_chars.append(" \n")
                    comment_chars.append(" \n")
                else:
                    code_chars.append("  ")
                    comment_chars.append("  ")
                i += 2
                continue
            if ch == '"':
                in_str = False
                code_chars.append('"')
                comment_chars.append(" ")
                i += 1
                continue
            if ch == "\n":
                code_chars.append("\n")
                comment_chars.append("\n")
            else:
                code_chars.append(" ")
                comment_chars.append(" ")
            i += 1
            continue

        if ch == "/" and nxt == "/":
            j = i
            while j < n and text[j] != "\n":
                code_chars.append(" ")
                comment_chars.append(text[j])
                j += 1
            i = j
            continue

        if ch == "/" and nxt == "*":
            in_block = 1
            code_chars.append("  ")
            comment_chars.append("/*")
            i += 2
            continue

        if ch == "r":
            prev_ok = i == 0 or not (text[i - 1].isalnum() or text[i - 1] == "_")
            byte_raw_ok = (
                i >= 1
                and text[i - 1] == "b"
                and (i == 1 or not (text[i - 2].isalnum() or text[i - 2] == "_"))
            )
            if prev_ok or byte_raw_ok:
                j = i + 1
                while j < n and text[j] == "#":
                    j += 1
                if j < n and text[j] == '"':
                    raw_hashes = j - (i + 1)
                    code_chars.append(text[i : j + 1])
                    comment_chars.append(" " * (j + 1 - i))
                    i = j + 1
                    continue

        if ch == "'" and i + 2 < n:
            if text[i + 1] == "\\" and i + 3 < n and text[i + 3] == "'":
                code_chars.append("    ")
                comment_chars.append("    ")
                i += 4
                continue
            if text[i + 1] != "\\" and text[i + 2] == "'":
                code_chars.append("   ")
                comment_chars.append("   ")
                i += 3
                continue

        if ch == '"':
            in_str = True
            code_chars.append('"')
            comment_chars.append(" ")
            i += 1
            continue

        code_chars.append(ch)
        comment_chars.append("\n" if ch == "\n" else " ")
        i += 1

    code_lines = "".join(code_chars).split("\n")
    comment_lines = "".join(comment_chars).split("\n")
    if text.endswith("\n") and code_lines and code_lines[-1] == "":
        code_lines.pop()
        comment_lines.pop()
    return code_lines, comment_lines


def find_cfg_test_lines(code_lines: list[str]) -> set[int]:
    """Return 1-indexed line numbers inside #[cfg(test)] items or modules."""
    test_lines: set[int] = set()
    n = len(code_lines)
    i = 0
    while i < n:
        if CFG_TEST_RE.search(code_lines[i]):
            brace_depth = 0
            saw_open = False
            j = i
            while j < n:
                line = code_lines[j]
                opens = line.count("{")
                closes = line.count("}")
                test_lines.add(j + 1)
                if not saw_open:
                    if opens > 0:
                        saw_open = True
                        brace_depth += opens - closes
                        if brace_depth <= 0:
                            break
                    elif ";" in line:
                        break
                else:
                    brace_depth += opens - closes
                    if brace_depth <= 0:
                        break
                j += 1
            i = j + 1
            continue
        i += 1
    return test_lines


def is_test_path(rel_path: str, pkg_dir: str = "") -> bool:
    """Return True if a repository-relative Rust file is a test/bench/example file."""
    sub = rel_path
    if pkg_dir and rel_path.startswith(pkg_dir + "/"):
        sub = rel_path[len(pkg_dir) + 1 :]
    parts = sub.split("/")
    base = parts[-1]
    return (
        parts[0] in ("tests", "benches", "examples")
        or "tests" in parts[:-1]
        or base == "tests.rs"
        or base.endswith("_tests.rs")
        or base.endswith("_test.rs")
    )


def is_generated_text(text: str) -> bool:
    """Return True if the file header indicates generated source code."""
    head = "\n".join(text.splitlines()[:5]).lower()
    return "automatically generated" in head or "@generated" in head


def parse_allow_lints(attr_inner: str) -> list[str]:
    """Extract lint identifiers from #[allow(...)] ignoring reason/key=value args."""
    items: list[str] = []
    cur: list[str] = []
    depth = 0
    in_str = False
    i = 0
    n = len(attr_inner)
    while i < n:
        ch = attr_inner[i]
        if in_str:
            cur.append(ch)
            if ch == "\\" and i + 1 < n:
                cur.append(attr_inner[i + 1])
                i += 2
                continue
            if ch == '"':
                in_str = False
            i += 1
            continue
        if ch == '"':
            in_str = True
            cur.append(ch)
        elif ch == "(":
            depth += 1
            cur.append(ch)
        elif ch == ")":
            depth = max(0, depth - 1)
            cur.append(ch)
        elif ch == "," and depth == 0:
            items.append("".join(cur).strip())
            cur = []
        else:
            cur.append(ch)
        i += 1
    tail = "".join(cur).strip()
    if tail:
        items.append(tail)

    lints: list[str] = []
    for item in items:
        if not item or "=" in item:
            continue
        lints.append(item)
    return lints


def parse_show_env(sh_text: str) -> dict[str, str]:
    """Parse `export KEY=VAL` lines emitted by `cargo llvm-cov show-env --sh`."""
    env_vars: dict[str, str] = {}
    for line in sh_text.splitlines():
        stripped = line.strip()
        if not stripped.startswith("export "):
            continue
        tokens = shlex.split(stripped[len("export ") :])
        for tok in tokens:
            if "=" not in tok:
                continue
            key, value = tok.split("=", 1)
            if key:
                env_vars[key] = value
    return env_vars


def load_workspace_metadata(
    repo: Path, raw_dir: Path
) -> tuple[dict[str, Any], dict[str, str], dict[str, str]]:
    meta_path = raw_dir / "metadata.json"
    code, _, err = run_cmd(
        ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"],
        cwd=repo,
        stdout_path=meta_path,
    )
    if code != 0:
        raise RuntimeError(f"cargo metadata failed ({code}): {err.strip()}")
    meta = json.loads(meta_path.read_text(encoding="utf-8"))
    ws_members = set(meta["workspace_members"])
    dir_to_pkg: dict[str, str] = {}
    pkg_to_dir: dict[str, str] = {}
    repo_resolved = repo.resolve()
    for pkg in meta["packages"]:
        if pkg["id"] not in ws_members:
            continue
        name = pkg["name"]
        rel_dir = str(Path(pkg["manifest_path"]).resolve().parent.relative_to(repo_resolved))
        dir_to_pkg[rel_dir] = name
        pkg_to_dir[name] = rel_dir
    return meta, dir_to_pkg, pkg_to_dir


def map_file_to_pkg(rel_path: str, dir_to_pkg: dict[str, str]) -> str:
    best_len = -1
    best_pkg = "(outside-workspace)"
    for pkg_dir, pkg_name in dir_to_pkg.items():
        if rel_path == pkg_dir or rel_path.startswith(pkg_dir + "/"):
            if len(pkg_dir) > best_len:
                best_len = len(pkg_dir)
                best_pkg = pkg_name
    return best_pkg


def parse_dup_deps(path: Path) -> dict[str, Any]:
    if not path.is_file():
        return {"duplicate_crate_count": 0, "total_extra_versions": 0, "top_duplicates": [], "all_duplicates": {}}
    crate_versions: dict[str, list[str]] = collections.defaultdict(list)
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        match = DUP_HDR_RE.match(line)
        if not match:
            continue
        name, ver = match.group(1), match.group(2)
        if ver not in crate_versions[name]:
            crate_versions[name].append(ver)
    dups = {k: v for k, v in sorted(crate_versions.items()) if len(v) > 1}
    top = sorted(dups.items(), key=lambda kv: (-len(kv[1]), kv[0]))[:25]
    return {
        "duplicate_crate_count": len(dups),
        "total_extra_versions": sum(len(v) - 1 for v in dups.values()),
        "top_duplicates": [{"crate": k, "versions": v} for k, v in top],
        "all_duplicates": dups,
    }


def parse_rustdoc(path: Path) -> dict[str, Any]:
    if not path.is_file():
        return {"total_warnings": 0, "by_lint": [], "by_crate": [], "samples": []}
    seen: set[tuple[str, str, int, str]] = set()
    by_lint: collections.Counter[str] = collections.Counter()
    by_crate: collections.Counter[str] = collections.Counter()
    samples: list[dict[str, Any]] = []
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        if not line.startswith("{"):
            continue
        try:
            obj = json.loads(line)
        except json.JSONDecodeError:
            continue
        if obj.get("reason") != "compiler-message":
            continue
        msg = obj.get("message", {})
        if msg.get("level") != "warning":
            continue
        code = (msg.get("code") or {}).get("code") or "(no-code)"
        spans = msg.get("spans") or []
        primary = next((s for s in spans if s.get("is_primary")), spans[0] if spans else None)
        fname = primary.get("file_name", "") if primary else ""
        ln = int(primary.get("line_start", 0)) if primary else 0
        text = msg.get("message", "")
        key = (code, fname, ln, text)
        if key in seen:
            continue
        seen.add(key)
        by_lint[code] += 1
        by_crate[(obj.get("target") or {}).get("name", "?")] += 1
        if len(samples) < 20:
            samples.append({"code": code, "file": fname, "line": ln, "message": text})
    return {
        "total_warnings": sum(by_lint.values()),
        "by_lint": by_lint.most_common(20),
        "by_crate": by_crate.most_common(20),
        "samples": samples,
    }


def run_baseline_gates(repo: Path, raw_dir: Path) -> tuple[dict[str, Any], dict[str, Any]]:
    gates: dict[str, Any] = {}

    fmt_code, _, _ = run_cmd(
        ["cargo", "fmt", "--all", "--", "--check"],
        cwd=repo,
        stdout_path=raw_dir / "fmt.txt",
        combine_stderr=True,
    )
    gates["fmt"] = fmt_code == 0

    if shutil.which("cargo-deny"):
        strict_code, _, _ = run_cmd(
            ["cargo", "deny", "--locked", "check", "advisories", "licenses", "sources", "bans"],
            cwd=repo,
            stdout_path=raw_dir / "deny_strict.txt",
            combine_stderr=True,
        )
        info_code, _, _ = run_cmd(
            ["cargo", "deny", "--locked", "--config", "/dev/null", "check", "advisories"],
            cwd=repo,
            stdout_path=raw_dir / "deny_info.txt",
            combine_stderr=True,
        )
        gates["deny_strict"] = strict_code == 0
        gates["deny_info"] = info_code == 0
    else:
        gates["deny_strict"] = "skipped"
        gates["deny_info"] = "skipped"

    run_cmd(
        ["cargo", "tree", "--locked", "--duplicates", "--edges", "normal,build"],
        cwd=repo,
        stdout_path=raw_dir / "dup_deps_prod.txt",
        combine_stderr=True,
    )
    run_cmd(
        ["cargo", "tree", "--locked", "--duplicates"],
        cwd=repo,
        stdout_path=raw_dir / "dup_deps_all.txt",
        combine_stderr=True,
    )
    dup_prod = parse_dup_deps(raw_dir / "dup_deps_prod.txt")
    dup_all = parse_dup_deps(raw_dir / "dup_deps_all.txt")

    arch_checks = {
        "tokio": (
            ["cargo", "tree", "--locked", "--workspace", "--all-features", "--edges", "normal,build,dev", "--prefix", "none", "--format", "{p}"],
            re.compile(r"^tokio( |[-_])"),
        ),
        "corvid_tui_forbidden": (
            ["cargo", "tree", "--locked", "-p", "corvid-tui", "--edges", "normal,build", "--prefix", "none"],
            re.compile(r"^(corvid-daemon|corvid-vt|corvid-ghostty-vt(-sys)?|ghostty-vt(-sys)?|vt100) "),
        ),
        "corvid_desktop_forbidden": (
            ["cargo", "tree", "--locked", "-p", "corvid-desktop", "--edges", "normal,build", "--prefix", "none"],
            re.compile(r"^(corvid-daemon|vt100) "),
        ),
    }
    arch_results: dict[str, dict[str, Any]] = {}
    arch_ok = True
    for name, (cmd, pattern) in arch_checks.items():
        code, out, err = run_cmd(cmd, cwd=repo)
        matches = [ln for ln in out.splitlines() if pattern.search(ln)]
        ok = code == 0 and not matches
        if not ok:
            arch_ok = False
        arch_results[name] = {"ok": ok, "matches": matches[:20], "error": err.strip()[:200] if code != 0 else ""}
    gates["arch_invariants"] = arch_ok

    doc_env = os.environ.copy()
    doc_env["RUSTDOCFLAGS"] = "-W rustdoc::broken_intra_doc_links -W rustdoc::bare_urls -W rustdoc::invalid_html_tags"
    doc_code, _, _ = run_cmd(
        ["cargo", "doc", "--locked", "--workspace", "--no-deps", "--message-format=json"],
        cwd=repo,
        env=doc_env,
        stdout_path=raw_dir / "rustdoc.jsonl",
        stderr_path=raw_dir / "rustdoc_stderr.txt",
    )
    rustdoc = parse_rustdoc(raw_dir / "rustdoc.jsonl")
    gates["rustdoc_ok"] = doc_code == 0
    gates["rustdoc_warnings"] = rustdoc["total_warnings"]

    dep_info = {
        "arch_checks": arch_results,
        "dup_deps_prod": {k: v for k, v in dup_prod.items() if k != "all_duplicates"},
        "dup_deps_all": {k: v for k, v in dup_all.items() if k != "all_duplicates"},
        "rustdoc": rustdoc,
    }
    return gates, dep_info


def analyze_dep_graph(meta: dict[str, Any]) -> dict[str, Any]:
    ws_ids = set(meta["workspace_members"])
    pkg_id_to_name = {p["id"]: p["name"] for p in meta["packages"]}
    ws_names = sorted(pkg_id_to_name[i] for i in ws_ids)

    fan_out_prod: dict[str, set[str]] = {n: set() for n in ws_names}
    fan_in_prod: dict[str, set[str]] = {n: set() for n in ws_names}
    fan_out_dev: dict[str, set[str]] = {n: set() for n in ws_names}
    fan_in_dev: dict[str, set[str]] = {n: set() for n in ws_names}

    for pkg in meta["packages"]:
        if pkg["id"] not in ws_ids:
            continue
        src = pkg["name"]
        for dep in pkg["dependencies"]:
            dst = dep["name"]
            if dst not in fan_out_prod:
                continue
            if dep.get("kind") == "dev":
                fan_out_dev[src].add(dst)
                fan_in_dev[dst].add(src)
            else:
                fan_out_prod[src].add(dst)
                fan_in_prod[dst].add(src)

    return {
        name: {
            "fan_in_prod": len(fan_in_prod[name]),
            "fan_out_prod": len(fan_out_prod[name]),
            "fan_in_dev": len(fan_in_dev[name]),
            "fan_out_dev": len(fan_out_dev[name]),
            "deps_prod": sorted(fan_out_prod[name]),
            "dependents_prod": sorted(fan_in_prod[name]),
        }
        for name in ws_names
    }


def analyze_source_files(
    repo: Path,
    dir_to_pkg: dict[str, str],
    pkg_to_dir: dict[str, str],
) -> tuple[dict[str, Any], dict[str, set[int]], dict[str, dict[str, Any]]]:
    rs_files = [
        line.strip()
        for line in run_git(repo, ["ls-files", "*.rs"]).splitlines()
        if line.strip()
    ]

    crate_stats: dict[str, dict[str, int]] = {}
    file_stats: dict[str, dict[str, Any]] = {}
    cfg_test_map: dict[str, set[int]] = {}
    allow_by_lint: collections.Counter[str] = collections.Counter()
    allow_manual_by_lint: collections.Counter[str] = collections.Counter()
    allow_by_crate: dict[str, collections.Counter[str]] = collections.defaultdict(collections.Counter)
    debt_items: list[dict[str, Any]] = []

    def ensure_crate(pkg: str) -> dict[str, int]:
        if pkg not in crate_stats:
            crate_stats[pkg] = {
                "files": 0,
                "src_files": 0,
                "test_files": 0,
                "total_lines": 0,
                "sloc_total": 0,
                "sloc_prod": 0,
                "sloc_test": 0,
                "test_attrs": 0,
                "unsafe_prod": 0,
                "unsafe_prod_manual": 0,
                "unsafe_test": 0,
                "unwrap_prod": 0,
                "unwrap_test": 0,
                "expect_prod": 0,
                "expect_test": 0,
                "panic_prod": 0,
                "panic_test": 0,
                "todo_macro_prod": 0,
                "unimpl_prod": 0,
                "allow_prod": 0,
                "allow_prod_manual": 0,
                "allow_test": 0,
                "debt_tracked": 0,
                "debt_untracked": 0,
            }
        return crate_stats[pkg]

    for rel in rs_files:
        path = repo / rel
        if not path.is_file():
            continue
        text = path.read_text(encoding="utf-8", errors="replace")
        raw_lines = text.splitlines()
        code_lines, comment_lines = strip_strings_and_comments(text)
        while len(code_lines) < len(raw_lines):
            code_lines.append("")
            comment_lines.append("")

        pkg = map_file_to_pkg(rel, dir_to_pkg)
        pkg_dir = pkg_to_dir.get(pkg, "")
        sub = rel[len(pkg_dir) + 1 :] if pkg_dir and rel.startswith(pkg_dir + "/") else rel
        whole_file_test = is_test_path(rel, pkg_dir)
        is_build_rs = sub == "build.rs" or sub.startswith("build/")
        is_generated = is_generated_text(text)

        cfg_lines = find_cfg_test_lines(code_lines)
        cfg_test_map[rel] = cfg_lines

        cs = ensure_crate(pkg)
        cs["files"] += 1
        cs["test_files" if whole_file_test else "src_files"] += 1

        sloc_prod = 0
        sloc_test = 0
        test_attrs = 0
        f_unsafe_prod = 0
        f_unsafe_test = 0
        f_unwrap_prod = 0
        f_unwrap_test = 0
        f_expect_prod = 0
        f_expect_test = 0
        f_panic_prod = 0
        f_panic_test = 0
        f_todo_macro_prod = 0
        f_unimpl_prod = 0
        f_allow_prod = 0
        f_allow_test = 0

        for idx, cline in enumerate(code_lines):
            ln = idx + 1
            in_test = whole_file_test or (ln in cfg_lines)
            if cline.strip():
                if in_test:
                    sloc_test += 1
                else:
                    sloc_prod += 1

            test_attrs += len(TEST_ATTR_RE.findall(cline))
            u = len(UNSAFE_RE.findall(cline))
            uw = len(UNWRAP_RE.findall(cline))
            ex = len(EXPECT_RE.findall(cline))
            pn = len(PANIC_RE.findall(cline))
            td = len(TODO_MACRO_RE.findall(cline))
            ui = len(UNIMPL_RE.findall(cline))

            if in_test:
                f_unsafe_test += u
                f_unwrap_test += uw
                f_expect_test += ex
                f_panic_test += pn
            else:
                f_unsafe_prod += u
                f_unwrap_prod += uw
                f_expect_prod += ex
                f_panic_prod += pn
                f_todo_macro_prod += td
                f_unimpl_prod += ui

            for match in ALLOW_RE.finditer(cline):
                lints = parse_allow_lints(match.group(1))
                if in_test:
                    f_allow_test += len(lints)
                else:
                    f_allow_prod += len(lints)
                for lint in lints:
                    allow_by_lint[lint] += 1
                    if not is_generated:
                        allow_manual_by_lint[lint] += 1
                    allow_by_crate[pkg][lint] += 1

            com = comment_lines[idx]
            for dmatch in DEBT_RE.finditer(com):
                kind = dmatch.group(1)
                window = "\n".join(comment_lines[idx : min(idx + 12, len(comment_lines))])
                tracked = bool(ISSUE_URL_RE.search(window))
                cs["debt_tracked" if tracked else "debt_untracked"] += 1
                debt_items.append(
                    {
                        "file": rel,
                        "line": ln,
                        "crate": pkg,
                        "kind": kind,
                        "tracked": tracked,
                        "text": raw_lines[idx].strip()[:140],
                    }
                )

        cs["total_lines"] += len(raw_lines)
        cs["sloc_total"] += sloc_prod + sloc_test
        cs["sloc_prod"] += sloc_prod
        cs["sloc_test"] += sloc_test
        cs["test_attrs"] += test_attrs
        cs["unsafe_prod"] += f_unsafe_prod
        if not is_generated:
            cs["unsafe_prod_manual"] += f_unsafe_prod
            cs["allow_prod_manual"] += f_allow_prod
        cs["unsafe_test"] += f_unsafe_test
        cs["unwrap_prod"] += f_unwrap_prod
        cs["unwrap_test"] += f_unwrap_test
        cs["expect_prod"] += f_expect_prod
        cs["expect_test"] += f_expect_test
        cs["panic_prod"] += f_panic_prod
        cs["panic_test"] += f_panic_test
        cs["todo_macro_prod"] += f_todo_macro_prod
        cs["unimpl_prod"] += f_unimpl_prod
        cs["allow_prod"] += f_allow_prod
        cs["allow_test"] += f_allow_test

        file_stats[rel] = {
            "crate": pkg,
            "whole_file_test": whole_file_test,
            "is_build_rs": is_build_rs,
            "is_generated": is_generated,
            "total_lines": len(raw_lines),
            "sloc_prod": sloc_prod,
            "sloc_test": sloc_test,
            "test_attrs": test_attrs,
            "unsafe_prod": f_unsafe_prod,
            "unsafe_test": f_unsafe_test,
            "unwrap_prod": f_unwrap_prod,
            "expect_prod": f_expect_prod,
            "panic_prod": f_panic_prod,
            "allow_prod": f_allow_prod,
        }

    source_summary = {
        "crates": crate_stats,
        "allow_by_lint_top": allow_by_lint.most_common(25),
        "allow_manual_by_lint_top": allow_manual_by_lint.most_common(25),
        "allow_by_crate": {k: v.most_common(10) for k, v in allow_by_crate.items()},
        "debt_summary": {
            "total": len(debt_items),
            "tracked": sum(1 for d in debt_items if d["tracked"]),
            "untracked": sum(1 for d in debt_items if not d["tracked"]),
            "by_kind": dict(collections.Counter(d["kind"] for d in debt_items)),
            "items": debt_items[:40],
        },
        "largest_files_prod": sorted(
            [{"file": f, **s} for f, s in file_stats.items() if not s["whole_file_test"]],
            key=lambda x: x["sloc_prod"],
            reverse=True,
        )[:20],
        "unsafe_prod_files": sorted(
            [
                {
                    "file": f,
                    "crate": s["crate"],
                    "unsafe_prod": s["unsafe_prod"],
                    "sloc_prod": s["sloc_prod"],
                    "is_generated": s["is_generated"],
                }
                for f, s in file_stats.items()
                if s["unsafe_prod"] > 0
            ],
            key=lambda x: x["unsafe_prod"],
            reverse=True,
        )[:20],
        "unwrap_prod_files": sorted(
            [
                {
                    "file": f,
                    "crate": s["crate"],
                    "unwrap_prod": s["unwrap_prod"],
                    "expect_prod": s["expect_prod"],
                    "panic_prod": s["panic_prod"],
                }
                for f, s in file_stats.items()
                if (s["unwrap_prod"] + s["expect_prod"] + s["panic_prod"]) > 0
            ],
            key=lambda x: x["unwrap_prod"] + x["expect_prod"] + x["panic_prod"],
            reverse=True,
        )[:20],
    }
    return source_summary, cfg_test_map, file_stats


def parse_clippy_health(
    repo: Path,
    jsonl_path: Path,
    dir_to_pkg: dict[str, str],
    cfg_test_map: dict[str, set[int]],
    file_stats: dict[str, dict[str, Any]],
) -> dict[str, Any]:
    if not jsonl_path.is_file():
        return {"error": "clippy_health.jsonl missing"}

    seen: set[tuple[str, str, int, str]] = set()
    prod_by_lint: collections.Counter[str] = collections.Counter()
    test_by_lint: collections.Counter[str] = collections.Counter()
    prod_by_crate: collections.Counter[str] = collections.Counter()
    prod_unwrap_by_crate: collections.Counter[str] = collections.Counter()
    prod_complexity_by_crate: collections.Counter[str] = collections.Counter()
    prod_complexity_by_file: collections.Counter[str] = collections.Counter()
    complexity_items: list[dict[str, Any]] = []
    complexity_top: dict[str, list[dict[str, Any]]] = collections.defaultdict(list)
    errors_count = 0
    total_raw = 0
    line_cache: dict[str, list[str]] = {}
    complexity_set = set(COMPLEXITY_LINTS)

    def get_line(fname: str, ln: int) -> str:
        if fname not in line_cache:
            path = repo / fname
            line_cache[fname] = (
                path.read_text(encoding="utf-8", errors="replace").splitlines()
                if path.is_file()
                else []
            )
        lines = line_cache[fname]
        return lines[ln - 1].strip()[:120] if 1 <= ln <= len(lines) else ""

    for line in jsonl_path.read_text(encoding="utf-8", errors="replace").splitlines():
        if not line.startswith("{"):
            continue
        try:
            obj = json.loads(line)
        except json.JSONDecodeError:
            continue
        if obj.get("reason") != "compiler-message":
            continue
        total_raw += 1
        msg = obj.get("message", {})
        level = msg.get("level")
        if level == "error":
            errors_count += 1
            continue
        if level != "warning":
            continue
        code = (msg.get("code") or {}).get("code") or "(no-code)"
        spans = msg.get("spans") or []
        primary = next((s for s in spans if s.get("is_primary")), spans[0] if spans else None)
        if not primary:
            continue
        fname = primary.get("file_name", "")
        if fname.startswith("/") or fname.startswith("target/"):
            continue
        line_start = int(primary.get("line_start", 0))
        text = msg.get("message", "")
        key = (code, fname, line_start, text)
        if key in seen:
            continue
        seen.add(key)

        target = obj.get("target", {})
        kinds = set(target.get("kind") or [])
        target_is_test_only = bool(kinds) and kinds.isdisjoint(
            {"lib", "bin", "rlib", "dylib", "cdylib", "staticlib", "proc-macro"}
        )
        fstat = file_stats.get(fname)
        whole_file_test = fstat["whole_file_test"] if fstat else ("/tests/" in f"/{fname}")
        in_cfg_test = line_start in cfg_test_map.get(fname, set())
        is_test = target_is_test_only or whole_file_test or in_cfg_test
        pkg = map_file_to_pkg(fname, dir_to_pkg)

        if is_test:
            test_by_lint[code] += 1
            continue

        prod_by_lint[code] += 1
        prod_by_crate[pkg] += 1
        if code == "clippy::unwrap_used":
            prod_unwrap_by_crate[pkg] += 1
        if code in complexity_set:
            prod_complexity_by_crate[pkg] += 1
            prod_complexity_by_file[fname] += 1
            metric = None
            mre = METRIC_PATTERNS.get(code)
            if mre:
                mm = mre.search(text)
                if mm:
                    metric = int(mm.group(1))
            item = {
                "code": code,
                "file": fname,
                "line": line_start,
                "crate": pkg,
                "metric": metric,
                "message": text,
                "snippet": get_line(fname, line_start),
            }
            complexity_items.append(item)
            complexity_top[code].append(item)

    for items in complexity_top.values():
        items.sort(key=lambda x: (x["metric"] is not None, x["metric"] or 0), reverse=True)
    complexity_items.sort(key=lambda x: (x["code"], -(x["metric"] or 0), x["file"], x["line"]))

    return {
        "total_compiler_messages": total_raw,
        "unique_warnings_prod": sum(prod_by_lint.values()),
        "unique_warnings_test": sum(test_by_lint.values()),
        "errors_count": errors_count,
        "prod_by_lint_top": prod_by_lint.most_common(30),
        "test_by_lint_top": test_by_lint.most_common(15),
        "prod_by_crate": dict(prod_by_crate.most_common()),
        "prod_unwrap_by_crate": dict(prod_unwrap_by_crate.most_common()),
        "prod_unwrap_ast": prod_by_lint.get("clippy::unwrap_used", 0),
        "prod_expect_ast": prod_by_lint.get("clippy::expect_used", 0),
        "prod_panic_ast": prod_by_lint.get("clippy::panic", 0),
        "prod_complexity_by_crate": dict(prod_complexity_by_crate.most_common()),
        "prod_complexity_by_file": dict(prod_complexity_by_file.most_common(30)),
        "complexity_counts": {c: prod_by_lint.get(c, 0) for c in COMPLEXITY_LINTS},
        "complexity_top": {c: items[:20] for c, items in complexity_top.items()},
        "complexity_items": complexity_items,
    }


def run_clippy_checks(
    repo: Path,
    raw_dir: Path,
    dir_to_pkg: dict[str, str],
    cfg_test_map: dict[str, set[int]],
    file_stats: dict[str, dict[str, Any]],
) -> tuple[dict[str, bool], dict[str, Any]]:
    ci_code, _, _ = run_cmd(
        ["cargo", "clippy", "--locked", "--workspace", "--all-targets", "--", "-D", "warnings"],
        cwd=repo,
        stdout_path=raw_dir / "clippy_ci.txt",
        combine_stderr=True,
    )
    deck_code, _, _ = run_cmd(
        [
            "cargo", "clippy", "--locked", "-p", "corvid-agent-deck-ui",
            "--features", "platform-tests", "--all-targets", "--", "-D", "warnings",
        ],
        cwd=repo,
        stdout_path=raw_dir / "clippy_deck_platform.txt",
        combine_stderr=True,
    )
    health_jsonl = raw_dir / "clippy_health.jsonl"
    run_cmd(
        [
            "cargo", "clippy", "--locked", "--workspace", "--all-targets",
            "--message-format=json", "--", *EXTENDED_CLIPPY_ARGS,
        ],
        cwd=repo,
        stdout_path=health_jsonl,
        stderr_path=raw_dir / "clippy_health_stderr.txt",
    )
    clippy_health = parse_clippy_health(repo, health_jsonl, dir_to_pkg, cfg_test_map, file_stats)
    return {"clippy_ci": ci_code == 0, "clippy_deck_platform": deck_code == 0}, clippy_health


def extract_uncovered_functions(
    cov_entry: dict[str, Any],
    repo: Path,
    dir_to_pkg: dict[str, str],
    pkg_to_dir: dict[str, str],
    cfg_test_map: dict[str, set[int]],
    file_stats: dict[str, dict[str, Any]],
    limit: int = 50,
) -> list[dict[str, Any]]:
    """Return top uncovered production functions deduplicated across instantiations."""
    repo_prefix = str(repo.resolve()) + "/"
    grouped: dict[tuple[str, int], dict[str, Any]] = {}

    for fobj in cov_entry.get("functions", []):
        filenames = fobj.get("filenames") or []
        if not filenames:
            continue
        abs_name = filenames[0]
        if not abs_name.startswith(repo_prefix):
            continue
        rel = abs_name[len(repo_prefix) :]
        if rel.startswith("target/"):
            continue
        pkg = map_file_to_pkg(rel, dir_to_pkg)
        if pkg == "(outside-workspace)":
            continue
        pkg_dir = pkg_to_dir.get(pkg, "")
        sub = rel[len(pkg_dir) + 1 :] if pkg_dir and rel.startswith(pkg_dir + "/") else rel
        if not sub.startswith("src/") or is_test_path(rel, pkg_dir):
            continue
        if file_stats.get(rel, {}).get("is_generated"):
            continue

        main_regions = [r for r in (fobj.get("regions") or []) if len(r) >= 6 and r[5] == 0]
        if not main_regions:
            continue
        start_line = min(int(r[0]) for r in main_regions)
        if start_line in cfg_test_map.get(rel, set()):
            continue
        end_line = max(int(r[2]) for r in main_regions)
        span_lines = max(1, end_line - start_line + 1)
        count = int(fobj.get("count", 0))

        key = (rel, start_line)
        rec = grouped.get(key)
        if rec is None:
            grouped[key] = {
                "file": rel,
                "line": start_line,
                "end_line": end_line,
                "span_lines": span_lines,
                "crate": pkg,
                "max_count": count,
                "instantiations": 1,
            }
        else:
            rec["end_line"] = max(rec["end_line"], end_line)
            rec["span_lines"] = max(rec["span_lines"], span_lines)
            rec["max_count"] = max(rec["max_count"], count)
            rec["instantiations"] += 1

    uncovered = [rec for rec in grouped.values() if rec["max_count"] == 0]
    uncovered.sort(key=lambda x: (-x["span_lines"], x["file"], x["line"]))
    top = uncovered[:limit]

    line_cache: dict[str, list[str]] = {}
    for rec in top:
        fname = rec["file"]
        if fname not in line_cache:
            path = repo / fname
            line_cache[fname] = (
                path.read_text(encoding="utf-8", errors="replace").splitlines()
                if path.is_file()
                else []
            )
        lines = line_cache[fname]
        ln = rec["line"]
        rec["snippet"] = lines[ln - 1].strip()[:120] if 1 <= ln <= len(lines) else ""
    return top


def parse_test_log(log_path: Path) -> dict[str, Any]:
    passed = failed = ignored = suites = 0
    failed_tests: list[str] = []
    if not log_path.is_file():
        return {"suites": 0, "passed": 0, "failed": 0, "ignored": 0, "failed_tests": []}
    for line in log_path.read_text(encoding="utf-8", errors="replace").splitlines():
        stripped = line.strip()
        match = TEST_RESULT_RE.match(stripped)
        if match:
            suites += 1
            passed += int(match.group(2))
            failed += int(match.group(3))
            ignored += int(match.group(4))
            continue
        fmatch = TEST_FAIL_RE.match(stripped)
        if fmatch:
            failed_tests.append(fmatch.group(1))
    return {
        "suites": suites,
        "passed": passed,
        "failed": failed,
        "ignored": ignored,
        "failed_tests": failed_tests,
    }


def prepare_short_tmpdir() -> str:
    candidate = Path.home() / ".corvid-tests"
    if len(str(candidate)) <= 60:
        candidate.mkdir(parents=True, exist_ok=True)
        os.chmod(candidate, 0o700)
        return str(candidate)
    tmp = Path(tempfile.mkdtemp(prefix="cvd-", dir="/tmp"))
    os.chmod(tmp, 0o700)
    return str(tmp)


def parse_coverage_json(
    cov_json_path: Path,
    repo: Path,
    dir_to_pkg: dict[str, str],
    pkg_to_dir: dict[str, str],
    cfg_test_map: dict[str, set[int]],
    file_stats: dict[str, dict[str, Any]],
    test_log_path: Path,
) -> tuple[dict[str, Any], dict[str, dict[str, Any]]]:
    data = json.loads(cov_json_path.read_text(encoding="utf-8"))
    entry = data["data"][0]
    totals = entry.get("totals", {})
    repo_prefix = str(repo.resolve()) + "/"

    by_crate_src: dict[str, dict[str, int]] = collections.defaultdict(
        lambda: {
            "files": 0,
            "lines_count": 0,
            "lines_covered": 0,
            "regions_count": 0,
            "regions_covered": 0,
            "functions_count": 0,
            "functions_covered": 0,
        }
    )
    src_files: list[dict[str, Any]] = []
    file_cov_map: dict[str, dict[str, Any]] = {}

    for fobj in entry.get("files", []):
        abs_name = fobj["filename"]
        if not abs_name.startswith(repo_prefix):
            continue
        rel = abs_name[len(repo_prefix) :]
        if rel.startswith("target/"):
            continue
        pkg = map_file_to_pkg(rel, dir_to_pkg)
        if pkg == "(outside-workspace)":
            continue
        summary = fobj["summary"]
        lc = int(summary.get("lines", {}).get("count", 0))
        lv = int(summary.get("lines", {}).get("covered", 0))
        rc = int(summary.get("regions", {}).get("count", 0))
        rv = int(summary.get("regions", {}).get("covered", 0))
        fc = int(summary.get("functions", {}).get("count", 0))
        fv = int(summary.get("functions", {}).get("covered", 0))

        pct_l = round(lv / lc * 100.0, 2) if lc > 0 else 0.0
        pct_r = round(rv / rc * 100.0, 2) if rc > 0 else 0.0
        pct_f = round(fv / fc * 100.0, 2) if fc > 0 else 0.0
        file_cov_map[rel] = {
            "lines_count": lc,
            "lines_covered": lv,
            "lines_pct": pct_l,
            "regions_pct": pct_r,
            "functions_pct": pct_f,
        }

        pkg_dir = pkg_to_dir.get(pkg, "")
        sub = rel[len(pkg_dir) + 1 :] if pkg_dir and rel.startswith(pkg_dir + "/") else rel
        if sub.startswith("src/") and not is_test_path(rel, pkg_dir):
            bs = by_crate_src[pkg]
            bs["files"] += 1
            bs["lines_count"] += lc
            bs["lines_covered"] += lv
            bs["regions_count"] += rc
            bs["regions_covered"] += rv
            bs["functions_count"] += fc
            bs["functions_covered"] += fv
            src_files.append(
                {
                    "file": rel,
                    "crate": pkg,
                    "lines_count": lc,
                    "lines_covered": lv,
                    "lines_missed": lc - lv,
                    "lines_pct": pct_l,
                    "regions_pct": pct_r,
                    "functions_pct": pct_f,
                    "functions_count": fc,
                    "functions_covered": fv,
                }
            )

    crate_table = {
        pkg: {
            **vals,
            "lines_pct": round(vals["lines_covered"] / vals["lines_count"] * 100.0, 2) if vals["lines_count"] else 0.0,
            "regions_pct": round(vals["regions_covered"] / vals["regions_count"] * 100.0, 2) if vals["regions_count"] else 0.0,
            "functions_pct": round(vals["functions_covered"] / vals["functions_count"] * 100.0, 2) if vals["functions_count"] else 0.0,
        }
        for pkg, vals in sorted(by_crate_src.items())
    }

    lowest_src = sorted(
        [f for f in src_files if f["lines_count"] >= 100],
        key=lambda x: (x["lines_pct"], -x["lines_missed"]),
    )[:20]
    most_missed_src = sorted(src_files, key=lambda x: x["lines_missed"], reverse=True)[:20]
    uncovered_functions = extract_uncovered_functions(
        entry, repo, dir_to_pkg, pkg_to_dir, cfg_test_map, file_stats
    )
    cov_data = {
        "totals": totals,
        "test_run": parse_test_log(test_log_path),
        "by_crate_src": crate_table,
        "lowest_coverage_src_100plus": lowest_src,
        "most_missed_lines_src": most_missed_src,
        "uncovered_functions": uncovered_functions,
    }
    return cov_data, file_cov_map


def run_coverage(
    repo: Path,
    raw_dir: Path,
    dir_to_pkg: dict[str, str],
    pkg_to_dir: dict[str, str],
    cfg_test_map: dict[str, set[int]],
    file_stats: dict[str, dict[str, Any]],
    use_xvfb: bool,
) -> tuple[dict[str, Any], dict[str, dict[str, Any]]]:
    cov_target = repo / "target" / "llvm-cov-target"
    cov_target.mkdir(parents=True, exist_ok=True)
    # Remove stale profile files while keeping compiled artifacts warm.
    for stale in list(cov_target.glob("*.profraw")) + list(cov_target.glob("*.profdata")):
        stale.unlink(missing_ok=True)

    base_env = os.environ.copy()
    base_env["CARGO_TARGET_DIR"] = str(cov_target)
    show_code, show_out, show_err = run_cmd(
        ["cargo", "llvm-cov", "show-env", "--sh"],
        cwd=repo,
        env=base_env,
    )
    if show_code != 0:
        raise RuntimeError(f"cargo llvm-cov show-env failed ({show_code}): {show_err.strip()}")
    inst_env = base_env.copy()
    inst_env.update(parse_show_env(show_out))
    inst_env["TMPDIR"] = prepare_short_tmpdir()

    # Pre-build sibling runtime binaries so corvid-tui integration tests find corvidd.
    build_code, _, _ = run_cmd(
        [
            "cargo", "build", "--locked",
            "-p", "corvid-daemon", "--bin", "corvidd",
            "-p", "corvid-agent-deck-ui", "--bin", "corvid-agent-deck",
        ],
        cwd=repo,
        env=inst_env,
        stdout_path=raw_dir / "cov_build_bins.txt",
        combine_stderr=True,
    )
    if build_code != 0:
        raise RuntimeError(f"instrumented companion binary build failed ({build_code})")

    test_cmd = ["cargo", "test", "--locked", "--workspace", "--no-fail-fast"]
    if use_xvfb and shutil.which("xvfb-run"):
        test_cmd = ["xvfb-run", "-a", *test_cmd]
    test_log = raw_dir / "cov_test_run.txt"
    test_code, _, _ = run_cmd(
        test_cmd,
        cwd=repo,
        env=inst_env,
        stdout_path=test_log,
        combine_stderr=True,
    )

    run_cmd(
        ["cargo", "llvm-cov", "report", "--summary-only"],
        cwd=repo,
        env=base_env,
        stdout_path=raw_dir / "cov_summary.txt",
        combine_stderr=True,
    )
    cov_json = raw_dir / "cov_export.json"
    rep_code, _, rep_err = run_cmd(
        ["cargo", "llvm-cov", "report", "--json", "--output-path", str(cov_json)],
        cwd=repo,
        env=base_env,
    )
    if rep_code != 0 or not cov_json.is_file():
        raise RuntimeError(f"cargo llvm-cov report --json failed ({rep_code}): {rep_err.strip()}")

    cov_data, file_cov_map = parse_coverage_json(
        cov_json, repo, dir_to_pkg, pkg_to_dir, cfg_test_map, file_stats, test_log
    )
    cov_data["test_run"]["exit_code"] = test_code
    return cov_data, file_cov_map


def analyze_git_churn(repo: Path, dir_to_pkg: dict[str, str], window_days: int) -> dict[str, Any]:
    dates = [line.strip() for line in run_git(repo, ["log", "--format=%cs", "--reverse"]).splitlines() if line.strip()]
    total_commits = len(dates)
    first_date = dates[0] if dates else ""
    head_date_str = dates[-1] if dates else dt.date.today().isoformat()
    head_date = dt.date.fromisoformat(head_date_str)
    since_date = (head_date - dt.timedelta(days=window_days)).isoformat()
    until_date = (head_date + dt.timedelta(days=1)).isoformat()

    def parse_window(extra_args: list[str]) -> dict[str, Any]:
        out = run_git(repo, ["log", "--numstat", "--format=__COMMIT__%H\t%cs\t%s", *extra_args])
        file_commits: collections.Counter[str] = collections.Counter()
        file_fix_commits: collections.Counter[str] = collections.Counter()
        file_added: collections.Counter[str] = collections.Counter()
        file_deleted: collections.Counter[str] = collections.Counter()
        crate_commits: dict[str, set[str]] = collections.defaultdict(set)
        crate_fix_commits: dict[str, set[str]] = collections.defaultdict(set)
        crate_lines: collections.Counter[str] = collections.Counter()
        commit_count = 0
        fix_commit_count = 0
        cur_hash = ""
        cur_is_fix = False

        for line in out.splitlines():
            if line.startswith("__COMMIT__"):
                parts = line[len("__COMMIT__") :].split("\t", 2)
                cur_hash = parts[0]
                subj = parts[2] if len(parts) > 2 else ""
                commit_count += 1
                cur_is_fix = bool(FIX_COMMIT_RE.match(subj.strip()))
                if cur_is_fix:
                    fix_commit_count += 1
                continue
            if not line.strip():
                continue
            cols = line.split("\t")
            if len(cols) != 3:
                continue
            add_s, del_s, fpath = cols
            if not fpath.endswith(".rs") or " => " in fpath:
                continue
            add = int(add_s) if add_s.isdigit() else 0
            dele = int(del_s) if del_s.isdigit() else 0
            file_commits[fpath] += 1
            file_added[fpath] += add
            file_deleted[fpath] += dele
            if cur_is_fix:
                file_fix_commits[fpath] += 1
            pkg = map_file_to_pkg(fpath, dir_to_pkg)
            crate_commits[pkg].add(cur_hash)
            if cur_is_fix:
                crate_fix_commits[pkg].add(cur_hash)
            crate_lines[pkg] += add + dele

        top_files = [
            {
                "file": f,
                "crate": map_file_to_pkg(f, dir_to_pkg),
                "commits": c,
                "fix_commits": file_fix_commits[f],
                "added": file_added[f],
                "deleted": file_deleted[f],
                "churn_lines": file_added[f] + file_deleted[f],
            }
            for f, c in file_commits.most_common(30)
        ]
        by_crate = {
            pkg: {
                "commits": len(crate_commits[pkg]),
                "fix_commits": len(crate_fix_commits[pkg]),
                "churn_lines": crate_lines[pkg],
            }
            for pkg in sorted(set(crate_commits) | set(crate_lines))
        }
        return {
            "commit_count": commit_count,
            "fix_commit_count": fix_commit_count,
            "fix_ratio_pct": round(fix_commit_count / commit_count * 100.0, 1) if commit_count else 0.0,
            "file_commits": dict(file_commits),
            "file_fix_commits": dict(file_fix_commits),
            "file_churn_lines": {f: file_added[f] + file_deleted[f] for f in file_commits},
            "top_files": top_files,
            "by_crate": by_crate,
        }

    window = parse_window([f"--since={since_date}", f"--until={until_date}"])
    last_500 = parse_window(["-n", "500"])
    return {
        "total_commits": total_commits,
        "first_commit_date": first_date,
        "head_commit_date": head_date_str,
        "window_days": window_days,
        "window_start": since_date,
        "window": window,
        "last_500": {k: v for k, v in last_500.items() if k not in ("file_commits", "file_fix_commits", "file_churn_lines")},
    }


def compute_hotspots(
    file_stats: dict[str, dict[str, Any]],
    git_churn: dict[str, Any],
    clippy_health: dict[str, Any],
    file_cov_map: dict[str, dict[str, Any]],
) -> list[dict[str, Any]]:
    window = git_churn["window"]
    commits_map = window.get("file_commits", {})
    fix_map = window.get("file_fix_commits", {})
    churn_lines_map = window.get("file_churn_lines", {})
    comp_map = clippy_health.get("prod_complexity_by_file", {})

    max_commits = max(commits_map.values(), default=1)
    max_sloc = max(
        (s["sloc_prod"] for s in file_stats.values() if not s["whole_file_test"] and not s["is_generated"]),
        default=1,
    )
    max_comp = max(comp_map.values(), default=1) if comp_map else 1

    candidates: list[dict[str, Any]] = []
    for rel, stat in file_stats.items():
        if stat["whole_file_test"] or stat["is_generated"]:
            continue
        commits = commits_map.get(rel, 0)
        sloc = stat["sloc_prod"]
        if commits == 0 or sloc < 100:
            continue
        comp = comp_map.get(rel, 0)
        fcov = file_cov_map.get(rel)
        uncov_frac = (100.0 - fcov["lines_pct"]) / 100.0 if fcov and fcov["lines_count"] >= 30 else 0.5
        score = 100.0 * (
            0.35 * (commits / max_commits)
            + 0.25 * (sloc / max_sloc)
            + 0.25 * (comp / max_comp)
            + 0.15 * uncov_frac
        )
        candidates.append(
            {
                "file": rel,
                "crate": stat["crate"],
                "score": round(score, 1),
                "commits_window": commits,
                "fix_commits_window": fix_map.get(rel, 0),
                "churn_lines_window": churn_lines_map.get(rel, 0),
                "sloc_prod": sloc,
                "complexity_warns": comp,
                "line_cov_pct": fcov["lines_pct"] if fcov else None,
                "exec_lines": fcov["lines_count"] if fcov else 0,
            }
        )
    candidates.sort(key=lambda x: x["score"], reverse=True)
    return candidates[:25]


def compute_delta_and_regressions(
    current: dict[str, Any],
    baseline: dict[str, Any],
) -> tuple[dict[str, Any], dict[str, Any]]:
    cur_meta = current.get("meta", {})
    base_meta = baseline.get("meta", {})
    os_mismatch = bool(cur_meta.get("os") and base_meta.get("os") and cur_meta["os"] != base_meta["os"])

    cur_sum = current.get("summary", {})
    base_sum = baseline.get("summary", {})
    keys = (
        "cov_lines_pct",
        "cov_regions_pct",
        "cov_functions_pct",
        "complexity_total",
        "too_many_lines",
        "large_futures",
        "cognitive_complexity",
        "prod_unwrap_ast",
        "prod_expect_ast",
        "manual_unsafe_prod",
        "dup_deps_prod",
        "rustdoc_warnings",
        "prod_sloc",
    )
    delta: dict[str, Any] = {
        "baseline_commit": base_meta.get("commit", ""),
        "baseline_date": str(base_meta.get("measured_at", ""))[:10],
        "baseline_mode": base_meta.get("mode", ""),
        "baseline_os": base_meta.get("os", ""),
        "os_mismatch": os_mismatch,
    }
    for key in keys:
        cv = cur_sum.get(key)
        bv = base_sum.get(key)
        if isinstance(cv, (int, float)) and isinstance(bv, (int, float)):
            diff = cv - bv
            delta[key] = round(diff, 2) if isinstance(diff, float) else diff
        else:
            delta[key] = None

    crates_cov_dropped: list[dict[str, Any]] = []
    if not os_mismatch and cur_meta.get("mode") == "full" and base_meta.get("mode") == "full":
        cur_cov = current.get("coverage", {}).get("by_crate_src", {})
        base_cov = baseline.get("coverage", {}).get("by_crate_src", {})
        for pkg, cvals in sorted(cur_cov.items()):
            bvals = base_cov.get(pkg)
            if not bvals:
                continue
            drop = round(cvals.get("lines_pct", 0.0) - bvals.get("lines_pct", 0.0), 2)
            if drop <= -2.0:
                crates_cov_dropped.append(
                    {
                        "crate": pkg,
                        "prev_pct": bvals.get("lines_pct", 0.0),
                        "curr_pct": cvals.get("lines_pct", 0.0),
                        "delta_pct": drop,
                    }
                )

    base_comp_keys = {
        (item.get("code"), item.get("file"), item.get("snippet"))
        for item in baseline.get("clippy_health", {}).get("complexity_items", [])
    }
    new_complexity_items = [
        item
        for item in current.get("clippy_health", {}).get("complexity_items", [])
        if (item.get("code"), item.get("file"), item.get("snippet")) not in base_comp_keys
    ]

    cur_uw = current.get("clippy_health", {}).get("prod_unwrap_by_crate", {})
    base_uw = baseline.get("clippy_health", {}).get("prod_unwrap_by_crate", {})
    crates_unwrap_increased: list[dict[str, Any]] = []
    for pkg, ccnt in sorted(cur_uw.items()):
        bcnt = int(base_uw.get(pkg, 0))
        if ccnt > bcnt:
            crates_unwrap_increased.append(
                {"crate": pkg, "prev": bcnt, "curr": ccnt, "delta": ccnt - bcnt}
            )

    regressions = {
        "crates_coverage_dropped": crates_cov_dropped,
        "new_complexity_items": new_complexity_items[:30],
        "crates_unwrap_increased": crates_unwrap_increased,
    }
    return delta, regressions


def fmt_delta(val: Any, suffix: str = "", lower_is_better: bool = False) -> str:
    if val is None:
        return "—"
    if val == 0:
        return f"0{suffix}"
    sign = "+" if val > 0 else ""
    if isinstance(val, float):
        text = f"{sign}{val:.2f}{suffix}"
    else:
        text = f"{sign}{val}{suffix}"
    if lower_is_better:
        return f"{text} (worse)" if val > 0 else f"{text} (better)"
    return f"{text} (better)" if val > 0 else f"{text} (worse)"


def gate_label(value: Any) -> str:
    if value is True:
        return "pass"
    if value is False:
        return "fail"
    return str(value)


def render_summary_md(health: dict[str, Any]) -> str:
    meta = health["meta"]
    gates = health["gates"]
    s = health["summary"]
    delta = health.get("delta") or {}
    regs = health.get("regressions") or {}
    has_delta = bool(delta)
    lines: list[str] = []

    lines.append(f"# Code Health Report ({meta['commit']} · {meta['measured_at'][:10]})")
    lines.append("")
    lines.append(
        f"> Mode: `{meta['mode']}` · OS: `{meta['os']}/{meta['arch']}` · "
        f"Rust: `{meta['rustc']}` · Window: `{health['git_churn']['window_days']}d`"
    )
    if meta.get("run_url"):
        lines.append(f"> Workflow Run: [{meta.get('run_id', 'link')}]({meta['run_url']})")
    if has_delta:
        mismatch = " (**OS mismatch — compare same OS only**)" if delta.get("os_mismatch") else ""
        lines.append(
            f"> Baseline: `{delta.get('baseline_commit', '')}` ({delta.get('baseline_date', '')}, "
            f"`{delta.get('baseline_os', '')}`, `{delta.get('baseline_mode', '')}`){mismatch}"
        )
    lines.append("")

    if has_delta:
        lines.append("| Metric | Value | Δ vs Baseline |")
        lines.append("| --- | ---: | ---: |")
    else:
        lines.append("| Metric | Value |")
        lines.append("| --- | ---: |")

    def kpi_row(label: str, val: str, dkey: str | None = None, suffix: str = "", lower_better: bool = False) -> None:
        if has_delta:
            dv = fmt_delta(delta.get(dkey), suffix=suffix, lower_is_better=lower_better) if dkey else "—"
            lines.append(f"| {label} | {val} | {dv} |")
        else:
            lines.append(f"| {label} | {val} |")

    kpi_row("Gates (`fmt` / `clippy` / `deck` / `deny` / `arch`)", f"{gate_label(gates.get('fmt'))} / {gate_label(gates.get('clippy_ci'))} / {gate_label(gates.get('clippy_deck_platform'))} / {gate_label(gates.get('deny_strict'))} / {gate_label(gates.get('arch_invariants'))}")
    kpi_row("Rustdoc warnings", str(s["rustdoc_warnings"]), "rustdoc_warnings", lower_better=True)
    kpi_row("Prod SLOC / Test SLOC", f"{s['prod_sloc']:,} / {s['test_sloc']:,}", "prod_sloc", lower_better=True)
    if meta["mode"] == "full":
        kpi_row("Tests (passed / failed / ignored)", f"{s['test_passed']} / {s['test_failed']} / {s['test_ignored']}")
        kpi_row("Line coverage", f"{s['cov_lines_pct']:.2f}%", "cov_lines_pct", suffix="pp")
        kpi_row("Region coverage", f"{s['cov_regions_pct']:.2f}%", "cov_regions_pct", suffix="pp")
        kpi_row("Function coverage", f"{s['cov_functions_pct']:.2f}%", "cov_functions_pct", suffix="pp")
    kpi_row("Complexity warns (prod)", str(s["complexity_total"]), "complexity_total", lower_better=True)
    kpi_row("`too_many_lines` / `large_futures` / `cognitive_complexity`", f"{s['too_many_lines']} / {s['large_futures']} / {s['cognitive_complexity']}")
    kpi_row("Prod `unwrap_used` / `expect_used` (AST)", f"{s['prod_unwrap_ast']} / {s['prod_expect_ast']}", "prod_unwrap_ast", lower_better=True)
    kpi_row("Manual `unsafe` (prod, excl. generated)", str(s["manual_unsafe_prod"]), "manual_unsafe_prod", lower_better=True)
    kpi_row("Duplicate deps (prod)", str(s["dup_deps_prod"]), "dup_deps_prod", lower_better=True)
    kpi_row(f"Git `fix:` ratio ({health['git_churn']['window_days']}d)", f"{s['fix_ratio_window_pct']:.1f}% ({s['fix_commits_window']}/{s['commits_window']})")
    lines.append("")

    if has_delta:
        dropped = regs.get("crates_coverage_dropped") or []
        new_cmp = regs.get("new_complexity_items") or []
        inc_uw = regs.get("crates_unwrap_increased") or []
        if dropped or new_cmp or inc_uw:
            lines.append("## Regressions vs Baseline")
            lines.append("")
            if dropped:
                lines.append("- **Coverage drops (>= 2.0pp)**: " + ", ".join(f"`{d['crate']}` ({d['prev_pct']:.2f}% -> {d['curr_pct']:.2f}%)" for d in dropped))
            if inc_uw:
                lines.append("- **Prod `unwrap_used` increases**: " + ", ".join(f"`{d['crate']}` ({d['prev']} -> {d['curr']})" for d in inc_uw))
            if new_cmp:
                lines.append(f"- **New complexity findings**: {len(new_cmp)} (showing up to 5)")
                for item in new_cmp[:5]:
                    metric = f" ({item['metric']})" if item.get("metric") is not None else ""
                    lines.append(f"  - `{item['code']}`{metric} at `{item['file']}:{item['line']}`")
            lines.append("")

    lines.append("## Crate Matrix")
    lines.append("")
    lines.append("| Crate | Prod SLOC | Test SLOC | Cov L% | Cov F% | Unsafe(M) | Unwrap(AST) | Cmp | Churn | Fix |")
    lines.append("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")
    cov_by_crate = health.get("coverage", {}).get("by_crate_src", {})
    uw_by_crate = health.get("clippy_health", {}).get("prod_unwrap_by_crate", {})
    cmp_by_crate = health.get("clippy_health", {}).get("prod_complexity_by_crate", {})
    churn_by_crate = health.get("git_churn", {}).get("window", {}).get("by_crate", {})
    for pkg, cstat in sorted(health["source"]["crates"].items()):
        if pkg == "(outside-workspace)":
            continue
        cv = cov_by_crate.get(pkg)
        cov_l = f"{cv['lines_pct']:.1f}%" if cv and meta["mode"] == "full" else "—"
        cov_f = f"{cv['functions_pct']:.1f}%" if cv and meta["mode"] == "full" else "—"
        ch = churn_by_crate.get(pkg, {})
        lines.append(
            f"| `{pkg}` | {cstat['sloc_prod']:,} | {cstat['sloc_test']:,} | {cov_l} | {cov_f} | "
            f"{cstat['unsafe_prod_manual']} | {uw_by_crate.get(pkg, 0)} | {cmp_by_crate.get(pkg, 0)} | "
            f"{ch.get('commits', 0)} | {ch.get('fix_commits', 0)} |"
        )
    lines.append("")

    hotspots = health.get("hotspots") or []
    if hotspots:
        lines.append("## Top 10 Hotspots")
        lines.append("")
        lines.append("| Score | Commits (fix) | Prod SLOC | Cmp | Cov L% | File |")
        lines.append("| ---: | ---: | ---: | ---: | ---: | --- |")
        for h in hotspots[:10]:
            cov_s = f"{h['line_cov_pct']:.1f}%" if h.get("line_cov_pct") is not None else "—"
            lines.append(
                f"| {h['score']:.1f} | {h['commits_window']} ({h['fix_commits_window']}) | "
                f"{h['sloc_prod']:,} | {h['complexity_warns']} | {cov_s} | `{h['file']}` |"
            )
        lines.append("")

    comp_top = health.get("clippy_health", {}).get("complexity_top", {})
    if comp_top:
        lines.append("## Top Complexity Findings")
        lines.append("")
        for lint, unit in (
            ("clippy::cognitive_complexity", "CC"),
            ("clippy::too_many_lines", "lines"),
            ("clippy::large_futures", "bytes"),
        ):
            items = comp_top.get(lint) or []
            if not items:
                continue
            lines.append(f"### `{lint}` (top 5)")
            lines.append("")
            lines.append(f"| {unit} | Location | Snippet |")
            lines.append("| ---: | --- | --- |")
            for item in items[:5]:
                snip = item.get("snippet", "").replace("|", "\\|")
                lines.append(f"| {item.get('metric', '—')} | `{item['file']}:{item['line']}` | `{snip}` |")
            lines.append("")

    if meta["mode"] == "full":
        uncov_funcs = health.get("coverage", {}).get("uncovered_functions") or []
        if uncov_funcs:
            lines.append("## Top 10 Uncovered Functions (by span)")
            lines.append("")
            lines.append("| Span | Location | Snippet |")
            lines.append("| ---: | --- | --- |")
            for fn in uncov_funcs[:10]:
                snip = fn.get("snippet", "").replace("|", "\\|")
                lines.append(f"| {fn['span_lines']}L | `{fn['file']}:{fn['line']}` | `{snip}` |")
            lines.append("")

    if meta.get("run_id"):
        lines.append("## Agent Handoff")
        lines.append("")
        lines.append("```sh")
        lines.append(f"gh run download {meta['run_id']} -n code-health-report -D target/code-health/latest")
        lines.append("```")
        lines.append("")

    return "\n".join(lines).rstrip() + "\n"


def render_report_md(health: dict[str, Any]) -> str:
    """Render detailed factual report artifact."""
    lines = [render_summary_md(health).rstrip(), ""]
    meta = health["meta"]
    src = health["source"]
    clippy = health["clippy_health"]
    deps = health["dependencies"]

    lines.append("## Largest Production Files (top 15)")
    lines.append("")
    lines.append("| Prod SLOC | Total Lines | Generated | File |")
    lines.append("| ---: | ---: | :---: | --- |")
    for item in src.get("largest_files_prod", [])[:15]:
        gen = "yes" if item.get("is_generated") else "no"
        lines.append(f"| {item['sloc_prod']:,} | {item['total_lines']:,} | {gen} | `{item['file']}` |")
    lines.append("")

    lines.append("## `unsafe` Production Files (top 15)")
    lines.append("")
    lines.append("| Count | Generated | File |")
    lines.append("| ---: | :---: | --- |")
    for item in src.get("unsafe_prod_files", [])[:15]:
        gen = "yes" if item.get("is_generated") else "no"
        lines.append(f"| {item['unsafe_prod']} | {gen} | `{item['file']}` |")
    lines.append("")

    lines.append("## Production `unwrap` / `expect` / `panic!` Files (top 15)")
    lines.append("")
    lines.append("| Total | `unwrap` | `expect` | `panic!` | File |")
    lines.append("| ---: | ---: | ---: | ---: | --- |")
    for item in src.get("unwrap_prod_files", [])[:15]:
        tot = item["unwrap_prod"] + item["expect_prod"] + item["panic_prod"]
        lines.append(f"| {tot} | {item['unwrap_prod']} | {item['expect_prod']} | {item['panic_prod']} | `{item['file']}` |")
    lines.append("")

    lines.append("## Manual `#[allow(...)]` Inventory (top 15)")
    lines.append("")
    lines.append("| Count | Lint |")
    lines.append("| ---: | --- |")
    for lint, cnt in src.get("allow_manual_by_lint_top", [])[:15]:
        lines.append(f"| {cnt} | `{lint}` |")
    lines.append("")

    debt = src.get("debt_summary", {})
    lines.append(f"## Debt Markers (`total={debt.get('total', 0)}`, `tracked={debt.get('tracked', 0)}`, `untracked={debt.get('untracked', 0)}`)")
    lines.append("")
    for item in debt.get("items", [])[:20]:
        flag = "tracked" if item["tracked"] else "untracked"
        lines.append(f"- [{flag}] `{item['file']}:{item['line']}` `{item['kind']}` — `{item['text']}`")
    lines.append("")

    lines.append("## Extended Clippy Production Lints (top 20)")
    lines.append("")
    lines.append("| Count | Lint |")
    lines.append("| ---: | --- |")
    for lint, cnt in clippy.get("prod_by_lint_top", [])[:20]:
        lines.append(f"| {cnt} | `{lint}` |")
    lines.append("")

    if meta["mode"] == "full":
        lowest = health.get("coverage", {}).get("lowest_coverage_src_100plus", [])
        if lowest:
            lines.append("## Lowest-Coverage Production `src/` Files (>= 100 exec lines, top 20)")
            lines.append("")
            lines.append("| Line % | Covered / Total | Missed | File |")
            lines.append("| ---: | ---: | ---: | --- |")
            for item in lowest:
                lines.append(
                    f"| {item['lines_pct']:.2f}% | {item['lines_covered']} / {item['lines_count']} | "
                    f"{item['lines_missed']} | `{item['file']}` |"
                )
            lines.append("")

    dup = deps.get("dup_deps_prod", {})
    lines.append(f"## Duplicate Production Dependencies ({dup.get('duplicate_crate_count', 0)} crates, +{dup.get('total_extra_versions', 0)} versions)")
    lines.append("")
    for item in dup.get("top_duplicates", []):
        lines.append(f"- `{item['crate']}`: {', '.join(f'`{v}`' for v in item['versions'])}")
    lines.append("")

    rdoc = deps.get("rustdoc", {})
    lines.append(f"## Rustdoc Warnings ({rdoc.get('total_warnings', 0)})")
    lines.append("")
    for sample in rdoc.get("samples", []):
        lines.append(f"- `{sample['code']}` at `{sample['file']}:{sample['line']}`: {sample['message']}")
    lines.append("")

    return "\n".join(lines).rstrip() + "\n"


def render_issue_body(
    existing_body: str | None,
    health: dict[str, Any],
    summary_md: str,
    max_rows: int = 26,
) -> str:
    """Build rolling GitHub Issue body keeping up to max_rows trend entries."""
    meta = health["meta"]
    s = health["summary"]
    date_str = str(meta.get("measured_at", ""))[:10]
    commit = meta.get("commit", "")
    mode = meta.get("mode", "")
    lines_pct = f"{s['cov_lines_pct']:.2f}%" if s.get("cov_lines_pct") is not None else "—"
    fn_pct = f"{s['cov_functions_pct']:.2f}%" if s.get("cov_functions_pct") is not None else "—"
    hotspots = health.get("hotspots") or []
    top_hs = f"`{hotspots[0]['file']}` ({hotspots[0]['score']:.1f})" if hotspots else "—"
    run_cell = f"[{meta['run_id']}]({meta['run_url']})" if meta.get("run_id") and meta.get("run_url") else "local"

    new_row = (
        f"| {date_str} | `{commit}` | `{mode}` | {lines_pct} | {fn_pct} | "
        f"{s.get('complexity_total', 0)} | {s.get('prod_unwrap_ast', 0)} | "
        f"{s.get('manual_unsafe_prod', 0)} | {s.get('dup_deps_prod', 0)} | {top_hs} | {run_cell} |"
    )

    existing_rows: list[str] = []
    if existing_body and HISTORY_START in existing_body and HISTORY_END in existing_body:
        inner = existing_body.split(HISTORY_START, 1)[1].split(HISTORY_END, 1)[0]
        for line in inner.splitlines():
            stripped = line.strip()
            if not stripped.startswith("|"):
                continue
            if stripped.startswith("| Date ") or stripped.startswith("| ---"):
                continue
            cols = [c.strip() for c in stripped.strip("|").split("|")]
            if len(cols) >= 2 and cols[0] == date_str and cols[1].strip("`") == commit:
                continue
            existing_rows.append(stripped)

    rows = [new_row, *existing_rows][:max_rows]
    history_block = "\n".join([HISTORY_START, HISTORY_HEADER, *rows, HISTORY_END])
    return "\n".join(
        [
            summary_md.rstrip(),
            "",
            "## Trend History (recent 26 reports)",
            "",
            history_block,
            "",
        ]
    )


def cmd_measure(args: argparse.Namespace) -> int:
    repo = Path(args.repo).resolve()
    out_dir = Path(args.output_dir).resolve()
    raw_dir = out_dir / "raw"
    raw_dir.mkdir(parents=True, exist_ok=True)

    commit = run_git(repo, ["rev-parse", "--short=8", "HEAD"]).strip()
    branch = run_git(repo, ["branch", "--show-current"]).strip() or "detached"
    _, rustc_ver, _ = run_cmd(["rustc", "--version"], cwd=repo)
    measured_at = dt.datetime.now(dt.timezone.utc).replace(microsecond=0).isoformat().replace("+00:00", "Z")

    meta_json, dir_to_pkg, pkg_to_dir = load_workspace_metadata(repo, raw_dir)
    dep_graph = analyze_dep_graph(meta_json)
    gates, dep_info = run_baseline_gates(repo, raw_dir)
    source_summary, cfg_test_map, file_stats = analyze_source_files(repo, dir_to_pkg, pkg_to_dir)
    clippy_gates, clippy_health = run_clippy_checks(repo, raw_dir, dir_to_pkg, cfg_test_map, file_stats)
    gates.update(clippy_gates)

    file_cov_map: dict[str, dict[str, Any]] = {}
    coverage: dict[str, Any] = {}
    if args.mode == "full":
        coverage, file_cov_map = run_coverage(
            repo, raw_dir, dir_to_pkg, pkg_to_dir, cfg_test_map, file_stats, use_xvfb=args.xvfb
        )
        gates["tests_passed"] = coverage["test_run"]["failed"] == 0 and coverage["test_run"].get("exit_code", 0) == 0

    git_churn = analyze_git_churn(repo, dir_to_pkg, window_days=args.git_window_days)
    hotspots = compute_hotspots(file_stats, git_churn, clippy_health, file_cov_map)

    totals = coverage.get("totals", {}) if args.mode == "full" else {}
    test_run = coverage.get("test_run", {}) if args.mode == "full" else {}
    comp_counts = clippy_health.get("complexity_counts", {})
    summary = {
        "prod_sloc": sum(c["sloc_prod"] for c in source_summary["crates"].values()),
        "test_sloc": sum(c["sloc_test"] for c in source_summary["crates"].values()),
        "test_passed": test_run.get("passed") if args.mode == "full" else None,
        "test_failed": test_run.get("failed") if args.mode == "full" else None,
        "test_ignored": test_run.get("ignored") if args.mode == "full" else None,
        "cov_lines_pct": round(float(totals.get("lines", {}).get("percent", 0.0)), 2) if args.mode == "full" else None,
        "cov_regions_pct": round(float(totals.get("regions", {}).get("percent", 0.0)), 2) if args.mode == "full" else None,
        "cov_functions_pct": round(float(totals.get("functions", {}).get("percent", 0.0)), 2) if args.mode == "full" else None,
        "complexity_total": sum(comp_counts.values()),
        "too_many_lines": comp_counts.get("clippy::too_many_lines", 0),
        "large_futures": comp_counts.get("clippy::large_futures", 0),
        "cognitive_complexity": comp_counts.get("clippy::cognitive_complexity", 0),
        "prod_unwrap_ast": clippy_health.get("prod_unwrap_ast", 0),
        "prod_expect_ast": clippy_health.get("prod_expect_ast", 0),
        "manual_unsafe_prod": sum(c["unsafe_prod_manual"] for c in source_summary["crates"].values()),
        "dup_deps_prod": dep_info["dup_deps_prod"]["duplicate_crate_count"],
        "rustdoc_warnings": gates.get("rustdoc_warnings", 0),
        "commits_window": git_churn["window"]["commit_count"],
        "fix_commits_window": git_churn["window"]["fix_commit_count"],
        "fix_ratio_window_pct": git_churn["window"]["fix_ratio_pct"],
    }

    health: dict[str, Any] = {
        "schema_version": SCHEMA_VERSION,
        "meta": {
            "commit": commit,
            "branch": branch,
            "measured_at": measured_at,
            "os": platform.system().lower(),
            "arch": platform.machine().lower(),
            "rustc": rustc_ver.strip(),
            "mode": args.mode,
            "run_id": args.run_id or "",
            "run_url": args.run_url or "",
        },
        "gates": gates,
        "summary": summary,
        "delta": None,
        "regressions": None,
        "source": source_summary,
        "clippy_health": clippy_health,
        "coverage": coverage,
        "git_churn": {
            k: v for k, v in git_churn.items() if k != "window"
        } | {
            "window": {
                k: v for k, v in git_churn["window"].items()
                if k not in ("file_commits", "file_fix_commits", "file_churn_lines")
            }
        },
        "hotspots": hotspots,
        "dependencies": {**dep_info, "dep_graph": dep_graph},
    }

    if args.baseline:
        baseline_path = Path(args.baseline)
        if baseline_path.is_file():
            baseline = json.loads(baseline_path.read_text(encoding="utf-8"))
            delta, regressions = compute_delta_and_regressions(health, baseline)
            health["delta"] = delta
            health["regressions"] = regressions

    summary_md = render_summary_md(health)
    report_md = render_report_md(health)

    (out_dir / "health.json").write_text(json.dumps(health, indent=2) + "\n", encoding="utf-8")
    (out_dir / "summary.md").write_text(summary_md, encoding="utf-8")
    (out_dir / "report.md").write_text(report_md, encoding="utf-8")
    if args.summary_md:
        extra = Path(args.summary_md)
        extra.parent.mkdir(parents=True, exist_ok=True)
        with extra.open("a", encoding="utf-8") as fh:
            fh.write(summary_md)

    print(f"Wrote {out_dir / 'health.json'}, summary.md, report.md")
    if args.fail_on_gates:
        hard_keys = ("fmt", "clippy_ci", "clippy_deck_platform", "arch_invariants")
        failed = [k for k in hard_keys if gates.get(k) is False]
        if gates.get("deny_strict") is False:
            failed.append("deny_strict")
        if args.mode == "full" and gates.get("tests_passed") is False:
            failed.append("tests_passed")
        if failed:
            print(f"Failed gates: {', '.join(failed)}", file=sys.stderr)
            return 1
    return 0


def cmd_update_issue(args: argparse.Namespace) -> int:
    health = json.loads(Path(args.health_json).read_text(encoding="utf-8"))
    summary_md = Path(args.summary_md).read_text(encoding="utf-8")

    code, _, err = run_cmd(
        [
            "gh", "label", "create", args.label,
            "--repo", args.repo_slug,
            "--force",
            "--color", "0E8A16",
            "--description", "Automated weekly code health reports",
        ],
        cwd=Path.cwd(),
    )
    if code != 0:
        raise RuntimeError(f"gh label create failed ({code}): {err.strip()}")

    code, out, err = run_cmd(
        [
            "gh", "issue", "list",
            "--repo", args.repo_slug,
            "--label", args.label,
            "--state", "open",
            "--limit", "20",
            "--json", "number,title,body",
        ],
        cwd=Path.cwd(),
    )
    if code != 0:
        raise RuntimeError(f"gh issue list failed ({code}): {err.strip()}")
    issues = json.loads(out) if out.strip() else []
    target = next((it for it in issues if it.get("title") == args.title), issues[0] if issues else None)
    body = render_issue_body(target.get("body") if target else None, health, summary_md)

    with tempfile.NamedTemporaryFile("w", encoding="utf-8", suffix=".md", delete=False) as tmp:
        tmp.write(body)
        body_path = Path(tmp.name)
    try:
        if target:
            issue_num = str(target["number"])
            code, _, err = run_cmd(
                ["gh", "issue", "edit", issue_num, "--repo", args.repo_slug, "--body-file", str(body_path)],
                cwd=Path.cwd(),
            )
            if code != 0:
                raise RuntimeError(f"gh issue edit #{issue_num} failed ({code}): {err.strip()}")
        else:
            code, out, err = run_cmd(
                [
                    "gh", "issue", "create",
                    "--repo", args.repo_slug,
                    "--title", args.title,
                    "--label", args.label,
                    "--body-file", str(body_path),
                ],
                cwd=Path.cwd(),
            )
            if code != 0:
                raise RuntimeError(f"gh issue create failed ({code}): {err.strip()}")
            issue_num = out.strip().rstrip("/").split("/")[-1]
    finally:
        body_path.unlink(missing_ok=True)

    if args.post_comment:
        code, _, err = run_cmd(
            ["gh", "issue", "comment", issue_num, "--repo", args.repo_slug, "--body-file", str(Path(args.summary_md))],
            cwd=Path.cwd(),
        )
        if code != 0:
            raise RuntimeError(f"gh issue comment #{issue_num} failed ({code}): {err.strip()}")
    print(f"Updated rolling code health issue #{issue_num}")
    return 0


def build_measure_parser() -> argparse.ArgumentParser:
    default_repo = str(Path(__file__).resolve().parent.parent)
    parser = argparse.ArgumentParser(description="Collect Corvid code health metrics and generate reports.")
    parser.add_argument("--repo", default=default_repo, help="Repository root path")
    parser.add_argument("--mode", choices=("static", "full"), default="static", help="static skips coverage; full runs cargo-llvm-cov")
    parser.add_argument("--output-dir", default=None, help="Output directory (default: <repo>/target/code-health)")
    parser.add_argument("--baseline", default=None, help="Previous health.json for delta and regression comparison")
    parser.add_argument("--summary-md", default=None, help="Optional file to append compact Markdown summary to (e.g. GITHUB_STEP_SUMMARY)")
    parser.add_argument("--git-window-days", type=int, default=90, help="Git churn lookback window in days")
    parser.add_argument("--xvfb", action="store_true", help="Wrap cargo test in xvfb-run -a when available")
    parser.add_argument("--fail-on-gates", action="store_true", help="Exit non-zero if baseline gates or tests fail")
    parser.add_argument("--run-id", default="", help="Optional CI workflow run ID for artifact download snippet")
    parser.add_argument("--run-url", default="", help="Optional CI workflow run URL")
    return parser


def build_update_issue_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="code_health.py update-issue", description="Update the rolling code health tracking issue.")
    parser.add_argument("--health-json", required=True, help="Path to generated health.json")
    parser.add_argument("--summary-md", required=True, help="Path to generated summary.md")
    parser.add_argument("--repo-slug", required=True, help="GitHub repository slug (owner/repo)")
    parser.add_argument("--label", default="code-health", help="Issue label")
    parser.add_argument("--title", default="Weekly Code Health Report", help="Issue title")
    parser.add_argument("--no-comment", action="store_false", dest="post_comment", help="Skip posting a weekly comment")
    parser.set_defaults(post_comment=True)
    return parser


def main(argv: list[str] | None = None) -> int:
    raw_args = list(sys.argv[1:] if argv is None else argv)
    if raw_args and raw_args[0] == "update-issue":
        args = build_update_issue_parser().parse_args(raw_args[1:])
        return cmd_update_issue(args)
    args = build_measure_parser().parse_args(raw_args)
    if args.output_dir is None:
        args.output_dir = str(Path(args.repo).resolve() / "target" / "code-health")
    return cmd_measure(args)


if __name__ == "__main__":
    raise SystemExit(main())
