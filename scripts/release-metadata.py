#!/usr/bin/env python3
"""Copy release licenses and record the exact source revisions."""

import argparse
from pathlib import Path
import shutil
import subprocess


ROOT = Path(__file__).resolve().parent.parent
UPSTREAM = "https://github.com/VANORA-Team"
SUBMODULES = {
    "vanora-sandbox": "crates/vanora-sandbox",
    "teahouse": "crates/teahouse",
    "tenon": "crates/tenon",
}


def install_license(source, destination):
    shutil.copyfile(ROOT / source, destination)
    destination.chmod(0o644)


def revision(ref):
    return subprocess.check_output(
        ["git", "rev-parse", "--verify", ref], cwd=ROOT, text=True
    ).strip()


def stage(destination, *, termux=None):
    licenses = destination / "third-party-licenses"
    licenses.mkdir(parents=True, exist_ok=True)
    for name in ("LICENSE", "THIRD_PARTY_NOTICES.md"):
        install_license(name, destination / name)
    for name, path in SUBMODULES.items():
        install_license(Path(path) / "LICENSE", licenses / f"{name}.txt")
    install_license(
        "crates/vanora-core/src/runtime/storage/transcript/LICENSE", licenses / "vanora-session.txt"
    )
    install_license("crates/vanora-tui/assets/lovely-mermaid.LICENSE", licenses / "lovely-mermaid.txt")
    vendored = Path("crates/vanora-datachannel/vendor")
    for name in ("libdatachannel", "libjuice", "mbedtls", "plog"):
        install_license(vendored / name / "LICENSE", licenses / f"{name}.txt")
    install_license(vendored / "usrsctp/LICENSE.md", licenses / "usrsctp.txt")

    commit = revision("HEAD")
    build = "python3 scripts/build-release.py"
    if termux:
        targets = ("aarch64-linux-android", "x86_64-linux-android") if termux == "universal" else (termux,)
        commands = ["# See docs/termux.md for NDK and libclang prerequisites.",
                    "rustup target add " + " ".join(targets)]
        for target in targets:
            commands.extend([f"bash scripts/build-termux.sh {target}",
                             f"bash scripts/package-termux.sh {target}"])
        if termux == "universal":
            commands.append("bash scripts/package-termux.sh universal")
        build = "\n".join(commands)
    source = f"""Vanora source

{UPSTREAM}/vanora/tree/{commit}

git clone {UPSTREAM}/vanora.git
cd vanora
git checkout {commit}
git submodule update --init --recursive
cargo fetch --locked
{build}

Pinned submodule source

"""
    for name, path in SUBMODULES.items():
        pinned = revision(f"HEAD:{path}")
        source += f"{UPSTREAM}/{name}/tree/{pinned}\n"
    (destination / "SOURCE.txt").write_bytes(source.encode("utf-8"))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("destination", type=Path)
    parser.add_argument(
        "--termux", nargs="?", const="aarch64-linux-android",
        choices=("aarch64-linux-android", "x86_64-linux-android", "universal"),
        help="Record the Android NDK build instructions",
    )
    args = parser.parse_args()
    stage(args.destination, termux=args.termux)
