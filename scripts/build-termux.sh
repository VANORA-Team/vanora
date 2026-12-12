#!/usr/bin/env bash
# Cross-compile the Termux CLI and TUI with the Linux Android NDK.
set -euo pipefail
cd "$(dirname "$0")/.."

target=${1:-aarch64-linux-android}
case "$target" in
  aarch64-linux-android|x86_64-linux-android) ;;
  *) echo "Unsupported Termux target: $target" >&2; exit 2 ;;
esac
toolchain="${ANDROID_NDK_HOME:?Set ANDROID_NDK_HOME to the Android NDK directory}/toolchains/llvm/prebuilt/linux-x86_64"
key=${target//-/_}
compiler="$toolchain/bin/${target}24-clang"
export "CC_${key}=$compiler" "CXX_${key}=$compiler++" "AR_${key}=$toolchain/bin/llvm-ar"
export "CARGO_TARGET_${key^^}_LINKER=$compiler"
# QuickJS bindgen runs on the host and needs the target's Bionic headers.
export "BINDGEN_EXTRA_CLANG_ARGS_${key}=--target=${target}24 --sysroot=$toolchain/sysroot"
# NDK r28 and later already align binaries for 16 KiB Android devices.
if [[ -f "$ANDROID_NDK_HOME/source.properties" ]]; then
  ndk_major=$(sed -nE 's/^Pkg\.Revision *= *([0-9]+)\..*/\1/p' "$ANDROID_NDK_HOME/source.properties")
  if [[ -n "$ndk_major" ]] && (( ndk_major < 28 )); then
    export RUSTFLAGS="${RUSTFLAGS:-} -C link-arg=-Wl,-z,max-page-size=16384"
  fi
fi
python3 scripts/build-release.py --target "$target"
