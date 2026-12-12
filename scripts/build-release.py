#!/usr/bin/env python3
"""Build the Vanora release binary with Cargo's default release profile."""

from pathlib import Path
import subprocess
import sys


def main():
    root = Path(__file__).resolve().parent.parent
    command = ["cargo", "build", "--release", "--locked", "-p", "vanora", "--bin", "vanora"]
    return subprocess.run(command + sys.argv[1:], cwd=root).returncode


if __name__ == "__main__":
    sys.exit(main())
