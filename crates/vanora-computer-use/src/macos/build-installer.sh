#!/usr/bin/env bash
set -euo pipefail
umask 022

if [[ $# -ne 2 ]]; then
  printf 'Usage: %s <vanora executable> <output.pkg>\n' "$0" >&2
  exit 2
fi

source_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
binary=$1
output=$2
arch=$(xcrun lipo -archs "$binary")
case "$arch" in
  arm64|x86_64) ;;
  *) printf 'Expected an arm64 or x86_64 CLI, got %s\n' "$arch" >&2; exit 1 ;;
esac
package_id=$(cargo pkgid --locked --manifest-path "$source_dir/../../../vanora-cli/Cargo.toml" --package vanora-cli)
version=${package_id##*#}
version=${version##*@}
bundle_version=${version%%[-+]*}

temporary=$(mktemp -d)
trap 'rm -rf -- "$temporary"' EXIT
root="$temporary/root"
app="$root/Applications/Vanora.app"
mkdir -p "$app/Contents/MacOS" "$root/usr/local/bin"
cli="$app/Contents/MacOS/vanora"
install -m 755 "$binary" "$cli"
install -m 644 "$source_dir/Info.plist" "$app/Contents/Info.plist"
bash "$source_dir/../../../../scripts/release-metadata.sh" "$app/Contents/Resources"
plutil -replace CFBundleVersion -string "$bundle_version" "$app/Contents/Info.plist"
plutil -replace CFBundleShortVersionString -string "$bundle_version" "$app/Contents/Info.plist"
xcrun --sdk macosx clang -arch "$arch" -O2 -fobjc-arc -fblocks -mmacosx-version-min=14.0 \
  -Wall -Wextra \
  -framework AppKit -framework ApplicationServices -framework Carbon -framework Foundation \
  -framework CoreMedia -framework CoreVideo -framework ImageIO -framework ScreenCaptureKit -framework VideoToolbox \
  "$source_dir/computer-use.m" -o "$app/Contents/MacOS/vanora-computer-use"

# The bundle signature covers the native capture process. Sign the CLI before sealing it inside the bundle.
identity=${VANORA_MACOS_HELPER_SIGNING_IDENTITY:--}
sign=(codesign --force --sign "$identity")
if [[ $identity != - ]]; then
  sign+=(--options runtime --timestamp)
fi
"${sign[@]}" --identifier com.vanora.cli "$cli"
"${sign[@]}" "$app"
codesign --verify --deep --strict "$app"
ln -s /Applications/Vanora.app/Contents/MacOS/vanora "$root/usr/local/bin/vanora"

installer=(pkgbuild --root "$root" --install-location / --identifier com.vanora.pkg --version "$version"
  --component-plist "$source_dir/installer-components.plist" --scripts "$source_dir/installer-scripts")
if [[ -n ${VANORA_MACOS_INSTALLER_SIGNING_IDENTITY:-} ]]; then
  installer+=(--sign "$VANORA_MACOS_INSTALLER_SIGNING_IDENTITY" --timestamp)
fi
"${installer[@]}" "$output"
