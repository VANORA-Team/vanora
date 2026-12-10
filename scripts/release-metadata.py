#!/usr/bin/env python3
"""Copy release licenses and record the exact source revisions."""

from pathlib import Path
import shutil
import subprocess
import sys


ROOT = Path(__file__).resolve().parent.parent
UPSTREAM = "https://github.com/VANORA-Team"
SUBMODULES = {
    "vanora-sandbox": "crates/vanora-sandbox",
    "vanora-tui-sdk": "crates/teahouse",
    "tenon": "crates/tenon",
}


def install_license(source, destination):
    shutil.copyfile(ROOT / source, destination)
    destination.chmod(0o644)


def revision(ref):
    return subprocess.check_output(
        ["git", "rev-parse", "--verify", ref], cwd=ROOT, text=True
    ).strip()


def stage(destination):
    licenses = destination / "third-party-licenses"
    licenses.mkdir(parents=True, exist_ok=True)
    for name in ("LICENSE", "THIRD_PARTY_NOTICES.md"):
        install_license(name, destination / name)
    for name, path in SUBMODULES.items():
        # The release supplies Vanora's root GPL text for Tenon's declared license.
        source = "LICENSE" if name == "tenon" else Path(path) / "LICENSE"
        install_license(source, licenses / f"{name}.txt")
    install_license(
        "crates/vanora/src/runtime/storage/transcript/LICENSE", licenses / "vanora-session.txt"
    )
    install_license("crates/vanora/assets/lovely-mermaid.LICENSE", licenses / "lovely-mermaid.txt")

    commit = revision("HEAD")
    source = f"""Vanora source

{UPSTREAM}/vanora/tree/{commit}

git clone {UPSTREAM}/vanora.git
cd vanora
git checkout {commit}
git submodule update --init --recursive
cargo fetch --locked
python3 scripts/build-release.py

Pinned submodule source

"""
    for name, path in SUBMODULES.items():
        pinned = revision(f"HEAD:{path}")
        source += f"{UPSTREAM}/{name}/tree/{pinned}\n"
    (destination / "SOURCE.txt").write_bytes(source.encode("utf-8"))


if __name__ == "__main__":
    if len(sys.argv) != 2:
        print(f"Usage: {sys.argv[0]} <package directory>", file=sys.stderr)
        sys.exit(2)
    stage(Path(sys.argv[1]))
