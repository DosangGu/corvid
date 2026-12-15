"""Shared CLI parsing, case registry, and Cargo command helpers for platform tests."""
import argparse
from dataclasses import dataclass
from pathlib import Path

from harness import ROOT

SCOPES = ("all", "desktop", "agent-deck", "runtime")
SUITES = ("feature", "smoke", "qualify", "full")


@dataclass(frozen=True)
class CaseSpec:
    name: str
    scope: str
    needs_build: bool = False
    needs_assets: bool = False
    needs_binaries: bool = False


def build_parser(description, platform_name):
    parser = argparse.ArgumentParser(description=description)
    source = parser.add_mutually_exclusive_group()
    source.add_argument("--build", type=Path, help="directory containing built executables")
    source.add_argument("--assets", type=Path, help="directory containing release packages")
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument("--suite", choices=SUITES, default="smoke")
    selection.add_argument("--case", help="run one scenario on this platform")
    selection.add_argument("--list", action="store_true", help="list cases on this platform")
    parser.add_argument("--scope", choices=SCOPES, default="all",
                        help="filter suite or listing to one test scope")
    parser.add_argument("--target", help="Cargo target triple for Rust platform tests")
    parser.add_argument("--release", action="store_true",
                        help="run Cargo platform tests and helpers with --release")
    parser.add_argument("--artifacts", type=Path, default=ROOT / "target/platform-tests" / platform_name)
    return parser


def _case_supported(spec, build, assets):
    if spec.needs_build and not build:
        return False
    if spec.needs_assets and not assets:
        return False
    if spec.needs_binaries and not (build or assets):
        return False
    return True


def select_cases(parser, args, specs, suites):
    by_name = {spec.name: spec for spec in specs}
    if args.list:
        for spec in specs:
            if args.scope in ("all", spec.scope):
                print(spec.name)
        return None

    build = args.build.resolve() if args.build else None
    assets = args.assets.resolve() if args.assets else None

    if args.case:
        spec = by_name.get(args.case)
        if spec is None:
            available = ", ".join(spec.name for spec in specs)
            parser.error(f"unknown case: {args.case}; available: {available}")
        if spec.needs_build and not build:
            parser.error(f"{args.case} requires --build")
        if spec.needs_assets and not assets:
            parser.error(f"{args.case} requires --assets")
        if spec.needs_binaries and not (build or assets):
            parser.error(f"{args.case} requires --build or --assets")
        return (spec.name,)

    if args.suite == "full":
        selected = tuple(spec.name for spec in specs if _case_supported(spec, build, assets))
    else:
        selected = tuple(suites[args.suite])

    if args.scope != "all":
        selected = tuple(name for name in selected if by_name[name].scope == args.scope)

    for name in selected:
        spec = by_name[name]
        if spec.needs_build and not build:
            parser.error(f"{name} requires --build")
        if spec.needs_assets and not assets:
            parser.error(f"{name} requires --assets")
        if spec.needs_binaries and not (build or assets):
            parser.error(f"{name} requires --build or --assets")

    return selected


def is_release(args):
    return bool(args.release or args.assets or (args.build and args.build.name == "release"))


def cargo_test_command(package, extra_args=(), *, target=None, release=False, features=None):
    command = ["cargo", "test", "--locked"]
    if release:
        command.append("--release")
    if target:
        command += ["--target", target]
    command += ["-p", package]
    if features:
        command += ["--features", features]
    command += list(extra_args)
    return command
