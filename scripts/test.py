#!/usr/bin/env python3
"""Run Vanora workspace tests in tiered, diff-aware modes.

Prefers `cargo-nextest` when available and falls back cleanly to `cargo test`.
"""

import argparse
from pathlib import Path
import shlex
import shutil
import subprocess
import sys


ROOT = Path(__file__).resolve().parent.parent

ALL_PACKAGES = (
    "vanora-plugin-sdk",
    "vanora-datachannel",
    "vanora-core",
    "vanora-tui",
    "vanora",
)

# Direct package ownership by workspace or submodule directory prefix.
PATH_TO_DIRECT_PACKAGE = (
    ("crates/vanora-plugin-sdk/", "vanora-plugin-sdk"),
    ("crates/vanora-datachannel/", "vanora-datachannel"),
    ("crates/vanora-sandbox/", "vanora-core"),
    ("crates/tenon/", "vanora-core"),
    ("crates/teahouse/", "vanora-tui"),
    ("crates/vanora-core/", "vanora-core"),
    ("crates/vanora-tui/", "vanora-tui"),
    ("crates/vanora/", "vanora"),
)

# Reverse workspace dependency closure for each package.
REVERSE_DEPENDENTS = {
    "vanora-plugin-sdk": ("vanora-plugin-sdk", "vanora-core", "vanora-tui", "vanora"),
    "vanora-datachannel": ("vanora-datachannel", "vanora-core", "vanora-tui", "vanora"),
    "vanora-core": ("vanora-core", "vanora-tui", "vanora"),
    "vanora-tui": ("vanora-tui", "vanora"),
    "vanora": ("vanora",),
}

ROOT_BUILD_EXACT = {
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    ".config/nextest.toml",
}
ROOT_BUILD_PREFIXES = (".cargo/",)


def parse_porcelain_z(raw: bytes) -> list[str]:
    """Extract all affected repo-relative paths from `git status --porcelain -z -uall`."""
    entries = [part for part in raw.decode("utf-8", errors="replace").split("\0") if part]
    paths: list[str] = []
    index = 0
    while index < len(entries):
        entry = entries[index]
        if len(entry) >= 3:
            status = entry[:2]
            path = entry[3:]
            paths.append(path)
            # Renames and copies emit the original path as the next NUL-delimited record.
            if ("R" in status or "C" in status) and index + 1 < len(entries):
                paths.append(entries[index + 1])
                index += 1
        index += 1
    return paths


def detect_changed_paths(base_ref: str) -> list[str]:
    """Return modified/untracked paths in the working tree, or fall back to `<base>..HEAD`."""
    status = subprocess.run(
        ["git", "status", "--porcelain", "-z", "-uall"],
        cwd=ROOT,
        capture_output=True,
        check=False,
    )
    if status.returncode == 0:
        paths = parse_porcelain_z(status.stdout)
        if paths:
            return paths

    diff = subprocess.run(
        ["git", "diff", "--name-only", f"{base_ref}..HEAD"],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    if diff.returncode == 0:
        return [line.strip() for line in diff.stdout.splitlines() if line.strip()]
    return []


def resolve_packages(paths: list[str], *, transitive: bool) -> list[str]:
    """Map changed repository paths to workspace crates in canonical dependency order."""
    selected: set[str] = set()
    for raw_path in paths:
        path = raw_path.replace("\\", "/")
        if path in ROOT_BUILD_EXACT or any(path.startswith(prefix) for prefix in ROOT_BUILD_PREFIXES):
            return list(ALL_PACKAGES)
        for prefix, pkg in PATH_TO_DIRECT_PACKAGE:
            # Git reports a changed submodule as its directory without a slash.
            if f"{path}/".startswith(prefix):
                if transitive:
                    selected.update(REVERSE_DEPENDENTS[pkg])
                else:
                    selected.add(pkg)
                break
    return [pkg for pkg in ALL_PACKAGES if pkg in selected]


def select_runner(requested: str, *, coverage: bool) -> str | None:
    """Resolve the test execution backend (`nextest` or `cargo`)."""
    has_nextest = shutil.which("cargo-nextest") is not None
    if coverage and shutil.which("cargo-llvm-cov") is None:
        print(
            "error: cargo-llvm-cov is not installed; install it with "
            "'cargo install cargo-llvm-cov --locked'",
            file=sys.stderr,
        )
        return None

    if requested == "nextest":
        if not has_nextest:
            print(
                "error: cargo-nextest is not installed; install it with "
                "'cargo install cargo-nextest --locked'",
                file=sys.stderr,
            )
            return None
        return "nextest"
    if requested == "cargo":
        return "cargo"

    if has_nextest:
        return "nextest"
    print(
        "note: cargo-nextest not found; falling back to cargo test "
        "(install with 'cargo install cargo-nextest --locked')",
        file=sys.stderr,
    )
    return "cargo"


def scope_args(packages: list[str]) -> list[str]:
    if len(packages) == len(ALL_PACKAGES):
        return ["--workspace"]
    args: list[str] = []
    for pkg in packages:
        args.extend(["-p", pkg])
    return args


def build_commands(
    *,
    mode: str,
    packages: list[str],
    runner: str,
    coverage: bool,
    color: str | None,
    filters: list[str],
) -> list[list[str]]:
    """Build the ordered Cargo command(s) to execute."""
    commands: list[list[str]] = []
    scope = scope_args(packages)

    if coverage:
        if runner == "nextest":
            cmd = ["cargo", "llvm-cov", "nextest", "--locked"]
            if mode == "fast":
                cmd.extend(["--profile", "fast", "--lib"])
            if color:
                cmd.extend(["--color", color])
            cmd.extend(scope)
            cmd.extend(filters)
        else:
            cmd = ["cargo", "llvm-cov", "--locked"]
            if mode == "fast":
                cmd.append("--lib")
            if color:
                cmd.extend(["--color", color])
            cmd.extend(scope)
            if filters:
                cmd.append("--")
                cmd.extend(filters)
        commands.append(cmd)
        return commands

    if runner == "nextest":
        cmd = ["cargo", "nextest", "run", "--locked"]
        if mode == "fast":
            cmd.extend(["--profile", "fast", "--lib"])
        if color:
            cmd.extend(["--color", color])
        cmd.extend(scope)
        cmd.extend(filters)
    else:
        cmd = ["cargo", "test", "--locked"]
        if mode == "fast":
            cmd.append("--lib")
        if color:
            cmd.extend(["--color", color])
        cmd.extend(scope)
        if filters:
            cmd.append("--")
            cmd.extend(filters)
    commands.append(cmd)

    if mode == "all" and not filters:
        doc_cmd = ["cargo", "test", "--doc", "--workspace", "--locked"]
        if color:
            doc_cmd.extend(["--color", color])
        commands.append(doc_cmd)

    return commands


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Run tiered, git-diff-aware workspace tests using nextest or cargo test."
    )
    tier = parser.add_mutually_exclusive_group()
    tier.add_argument(
        "--fast",
        action="store_true",
        help="Run only --lib unit tests for directly modified workspace crates.",
    )
    tier.add_argument(
        "--affected",
        action="store_true",
        help="Run unit and integration tests for modified crates and reverse dependents (default).",
    )
    tier.add_argument(
        "--all",
        action="store_true",
        help="Run the full workspace test suite (including doctests).",
    )
    parser.add_argument(
        "-p",
        "--package",
        action="append",
        dest="packages",
        choices=ALL_PACKAGES,
        help="Explicitly target one or more workspace crates instead of using git diff.",
    )
    parser.add_argument(
        "--base",
        default="HEAD~1",
        help="Git base ref used when the working tree is clean (default: HEAD~1).",
    )
    parser.add_argument(
        "--runner",
        choices=("auto", "nextest", "cargo"),
        default="auto",
        help="Test runner backend (default: auto).",
    )
    parser.add_argument(
        "--color",
        choices=("auto", "always", "never"),
        default=None,
        help="Color output option forwarded to the test runner.",
    )
    parser.add_argument(
        "--coverage",
        action="store_true",
        help="Run the selected scope under cargo-llvm-cov.",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Print resolved test command(s) without executing them.",
    )
    parser.add_argument(
        "filters",
        nargs="*",
        help="Optional test name filter arguments passed through to the runner.",
    )
    args = parser.parse_args()

    mode = "all" if args.all else ("fast" if args.fast else "affected")

    if mode == "all":
        packages = list(ALL_PACKAGES)
    elif args.packages:
        requested = set(args.packages)
        packages = [pkg for pkg in ALL_PACKAGES if pkg in requested]
    else:
        changed = detect_changed_paths(args.base)
        packages = resolve_packages(changed, transitive=(mode == "affected"))
        if not packages:
            print(
                "No affected Rust workspace crates detected; skipping tests "
                "(pass --all to run full suite)."
            )
            return 0

    runner = select_runner(args.runner, coverage=args.coverage)
    if runner is None:
        return 1

    commands = build_commands(
        mode=mode,
        packages=packages,
        runner=runner,
        coverage=args.coverage,
        color=args.color,
        filters=args.filters,
    )

    for cmd in commands:
        print(f"+ {shlex.join(cmd)}", flush=True)
        if args.dry_run:
            continue
        result = subprocess.run(cmd, cwd=ROOT)
        if result.returncode != 0:
            return result.returncode
    return 0


if __name__ == "__main__":
    sys.exit(main())
