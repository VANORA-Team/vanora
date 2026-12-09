#!/usr/bin/env bash
set -euo pipefail

repo_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
cd "$repo_root"
cargo_home_path=${CARGO_HOME:-"$HOME/.cargo"}

# Rust records source locations even in stripped builds. Normalize both our
# source tree and Cargo's dependency cache, including native Windows paths.
remaps=(
  "--remap-path-prefix=$repo_root=/vanora"
  "--remap-path-prefix=$cargo_home_path=/cargo"
)
if command -v cygpath >/dev/null 2>&1; then
  remaps+=(
    "--remap-path-prefix=$(cygpath -aw "$repo_root")=/vanora"
    "--remap-path-prefix=$(cygpath -aw "$cargo_home_path")=/cargo"
    "--remap-path-prefix=$(cygpath -am "$repo_root")=/vanora"
    "--remap-path-prefix=$(cygpath -am "$cargo_home_path")=/cargo"
  )
fi

separator=$'\x1f'
encoded_flags=${CARGO_ENCODED_RUSTFLAGS:-}
if [[ -z "$encoded_flags" && -n "${RUSTFLAGS:-}" ]]; then
  read -r -a existing_flags <<< "$RUSTFLAGS"
  encoded_flags=$(IFS="$separator"; printf '%s' "${existing_flags[*]}")
fi
for flag in "${remaps[@]}"; do
  encoded_flags="${encoded_flags:+$encoded_flags$separator}$flag"
done
export CARGO_ENCODED_RUSTFLAGS="$encoded_flags"

# QuickJS and other native libraries can embed absolute paths through __FILE__.
# QuickJS supplies its own CFLAGS on Windows, so use cc's target-specific flags.
export CC_SHELL_ESCAPED_FLAGS=1
native_flags_var=CFLAGS
if command -v cygpath >/dev/null 2>&1; then
  native_host=$(rustc -vV | sed -n 's/^host: //p')
  if [[ "$native_host" == *-windows-msvc ]]; then
    native_flags_var="CFLAGS_${native_host//-/_}"
    native_remaps=(
      "/d1trimfile:$(cygpath -aw "$repo_root")"
      "/d1trimfile:$(cygpath -aw "$cargo_home_path")"
    )
  else
    native_remaps=(
      "-ffile-prefix-map=$(cygpath -am "$repo_root")=/vanora"
      "-ffile-prefix-map=$(cygpath -am "$cargo_home_path")=/cargo"
    )
  fi
  export MSYS2_ENV_CONV_EXCL="${MSYS2_ENV_CONV_EXCL:+$MSYS2_ENV_CONV_EXCL;}CARGO_ENCODED_RUSTFLAGS;$native_flags_var"
else
  native_remaps=(
    "-ffile-prefix-map=$repo_root=/vanora"
    "-ffile-prefix-map=$cargo_home_path=/cargo"
  )
fi
native_flags=${!native_flags_var:-}
for flag in "${native_remaps[@]}"; do
  printf -v escaped_flag '%q' "$flag"
  native_flags="${native_flags:+$native_flags }$escaped_flag"
done
export "$native_flags_var=$native_flags"

exec cargo build --release --locked -p vanora --bin vanora "$@"
