#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 1 ]]; then
  printf 'Usage: %s <directory next to vanora>\n' "$0" >&2
  exit 2
fi

source_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
bundle="$1/VanoraDesktop.app"
executable="$bundle/Contents/MacOS/vanora-desktop-macos"
mkdir -p -- "$(dirname -- "$executable")"
temporary=$(mktemp "${executable}.XXXXXXXX")
trap 'rm -f -- "$temporary"' EXIT
arch=${VANORA_MACOS_HELPER_ARCH:-$(uname -m)}

xcrun --sdk macosx clang -arch "$arch" -O2 -fobjc-arc -fblocks -mmacosx-version-min=14.0 \
  -Wall -Wextra \
  -framework AppKit -framework ApplicationServices -framework Carbon -framework Foundation \
  -framework CoreMedia -framework CoreVideo -framework ImageIO -framework ScreenCaptureKit -framework VideoToolbox \
  "$source_dir/VanoraDesktop.m" -o "$temporary"
chmod 755 "$temporary"
mv -- "$temporary" "$executable"
cp -- "$source_dir/Info.plist" "$bundle/Contents/Info.plist"
codesign --force --sign "${VANORA_MACOS_HELPER_SIGNING_IDENTITY:--}" "$bundle"
codesign --verify --strict "$bundle"
