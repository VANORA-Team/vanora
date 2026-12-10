#!/usr/bin/env python3
"""Build Vanora for release with reproducible Rust and native source paths."""

import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys


def main():
    root = Path(__file__).resolve().parent.parent
    os.chdir(root)
    env = os.environ.copy()
    paths = [str(root), env.get("CARGO_HOME") or str(Path.home() / ".cargo")]
    replacements = ["/vanora", "/cargo"]
    rust_paths = [paths]
    native_paths = paths
    native_var = "CFLAGS"
    msvc = False
    args = sys.argv[1:]
    target = None
    for index, arg in enumerate(args):
        if arg == "--target" and index + 1 < len(args):
            target = args[index + 1]
        elif arg.startswith("--target="):
            target = arg.split("=", 1)[1]

    cygpath = shutil.which("cygpath")
    if cygpath or os.name == "nt":
        if cygpath:
            # A Windows build can record MSYS, backslash, and forward-slash paths.
            def convert(option):
                return [
                    subprocess.check_output([cygpath, option, path], text=True).strip()
                    for path in paths
                ]

            if os.name == "nt":
                rust_paths.append(convert("-au"))
            windows_paths = convert("-aw")
            mixed_paths = convert("-am")
        else:
            windows_paths = [str(Path(path).resolve()) for path in paths]
            mixed_paths = [Path(path).as_posix() for path in windows_paths]
        rust_paths.extend([windows_paths, mixed_paths])
        version = subprocess.check_output(["rustc", "-vV"], text=True)
        host = next(line[6:] for line in version.splitlines() if line.startswith("host: "))
        # A cross-compiled MSVC target needs that target's CFLAGS name, not the host's.
        effective_target = target or host
        msvc = effective_target.endswith("-windows-msvc")
        native_paths = windows_paths if msvc else mixed_paths
        if msvc:
            # QuickJS sets generic CFLAGS on Windows. cc honors target-specific flags first.
            native_var = "CFLAGS_" + effective_target.replace("-", "_")
        excluded = [env.get("MSYS2_ENV_CONV_EXCL"), "CARGO_ENCODED_RUSTFLAGS", native_var]
        env["MSYS2_ENV_CONV_EXCL"] = ";".join(filter(None, excluded))

    encoded = env.get("CARGO_ENCODED_RUSTFLAGS")
    flags = encoded.split("\x1f") if encoded else env.get("RUSTFLAGS", "").split()
    for variants in rust_paths:
        flags.extend(
            f"--remap-path-prefix={path}={replacement}"
            for path, replacement in zip(variants, replacements)
        )
    env["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(flags)

    native_flags = [
        f"/d1trimfile:{path}" if msvc else f"-ffile-prefix-map={path}={replacement}"
        for path, replacement in zip(native_paths, replacements)
    ]
    env["CC_SHELL_ESCAPED_FLAGS"] = "1"
    env[native_var] = " ".join(filter(None, [env.get(native_var), shlex.join(native_flags)]))
    command = ["cargo", "build", "--release", "--locked", "-p", "vanora", "--bin", "vanora"]
    return subprocess.run(command + args, env=env).returncode


if __name__ == "__main__":
    sys.exit(main())
