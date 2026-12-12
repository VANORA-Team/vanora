#!/usr/bin/env bash
# Assemble the universal archive using the two verified CI artifacts.
set -euo pipefail
cd "$(dirname "$0")/.."
target=${1:?Expected a Rust Android target or universal}
staging=$(mktemp -d)
trap 'rm -rf "$staging"' EXIT

verify_binary() {
  local binary=$1 machine
  case "$2" in
    aarch64) machine=AArch64 ;;
    x86_64) machine='Advanced Micro Devices X86-64' ;;
    *) echo "Unsupported Termux architecture: $2" >&2; exit 2 ;;
  esac
  LC_ALL=C readelf -h "$binary" | grep -E "Machine: +$machine$"
  LC_ALL=C readelf -l "$binary" | grep -F 'Requesting program interpreter: /system/bin/linker64'
}

case "$target" in
  aarch64-linux-android|x86_64-linux-android)
    binary="target/$target/release/vanora"
    verify_binary "$binary" "${target%%-*}"
    install -m 755 "$binary" "$staging/vanora"
    ;;
  universal)
    for arch in aarch64 x86_64; do
      mkdir -p "$staging/bin/$arch"
      tar -xzf "target/vanora-$arch-linux-android.tar.gz" -C "$staging/bin/$arch" vanora
      verify_binary "$staging/bin/$arch/vanora" "$arch"
    done
    install -m 755 scripts/termux-launcher.sh "$staging/vanora"
    ;;
  *) echo "Unsupported Termux target: $target" >&2; exit 2 ;;
esac
python3 scripts/release-metadata.py "$staging" --termux "$target"
if [[ "$target" == universal ]]; then
  target=universal-linux-android
fi
archive="$PWD/target/vanora-$target.tar.gz"
(cd "$staging" && tar -czf "$archive" *)
