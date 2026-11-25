#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 1 ]]; then
  printf 'Usage: %s <directory containing the signed and authorized VanoraDesktop.app>\n' "$0" >&2
  exit 2
fi

source_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
bundle_dir=$(cd -- "$1" && pwd)
helper="$bundle_dir/VanoraDesktop.app/Contents/MacOS/vanora-desktop-macos"
if [[ ! -x $helper ]]; then
  printf '%s is unavailable. Build it with build-helper.sh and grant it Screen Recording and Accessibility.\n' "$helper" >&2
  exit 1
fi
temporary=$(mktemp -d)
trap 'rm -rf -- "$temporary"' EXIT
fixture="$temporary/vanora-desktop-fixture"
xcrun --sdk macosx clang -O2 -fobjc-arc -mmacosx-version-min=14.0 -Wall -Wextra \
  -framework AppKit -framework Carbon "$source_dir/SmokeFixture.m" -o "$fixture"

VANORA_MACOS_DESKTOP_HELPER="$helper" VANORA_MACOS_DESKTOP_FIXTURE="$fixture" \
  cargo test -p vanora-computer-use --locked macos::tests::native_desktop -- --ignored --nocapture
