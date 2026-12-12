#!/usr/bin/env bash
# Cross-compile the Termux CLI and TUI with the Linux Android NDK.
set -euo pipefail
cd "$(dirname "$0")/.."

toolchain="${ANDROID_NDK_HOME:?Set ANDROID_NDK_HOME to the Android NDK directory}/toolchains/llvm/prebuilt/linux-x86_64"
target=aarch64-linux-android
api=24
export CC_aarch64_linux_android="$toolchain/bin/$target$api-clang"
export CXX_aarch64_linux_android="$toolchain/bin/$target$api-clang++"
export AR_aarch64_linux_android="$toolchain/bin/llvm-ar"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$CC_aarch64_linux_android"
# QuickJS bindgen runs on the host and needs the target's Bionic headers.
export BINDGEN_EXTRA_CLANG_ARGS_aarch64_linux_android="--target=$target$api --sysroot=$toolchain/sysroot"
# Support both 4 KiB and 16 KiB Android page sizes on older NDKs.
export RUSTFLAGS="${RUSTFLAGS:-} -C link-arg=-Wl,-z,max-page-size=16384"
# Keep peak link memory within the limits of hosted CI runners.
export CARGO_PROFILE_RELEASE_LTO="${CARGO_PROFILE_RELEASE_LTO:-off}"
export CARGO_PROFILE_RELEASE_CODEGEN_UNITS="${CARGO_PROFILE_RELEASE_CODEGEN_UNITS:-16}"
python3 scripts/build-release.py --target "$target" --no-default-features
