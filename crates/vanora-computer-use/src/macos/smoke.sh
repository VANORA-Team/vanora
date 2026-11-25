#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 1 ]]; then
  printf 'Usage: %s <installation directory containing vanora and the authorized VanoraDesktop.app>\n' "$0" >&2
  exit 2
fi

source_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
bundle_dir=$(cd -- "$1" && pwd)
vanora="$bundle_dir/vanora"
bundle="$bundle_dir/VanoraDesktop.app"
helper="$bundle/Contents/MacOS/vanora-desktop-macos"
if [[ ! -x $vanora ]]; then
  printf '%s is unavailable. Extract the release archive before running the desktop smoke test.\n' "$vanora" >&2
  exit 1
fi
if [[ ! -x $helper ]]; then
  printf '%s is unavailable. Build it with build-helper.sh and grant it Screen Recording and Accessibility.\n' "$helper" >&2
  exit 1
fi
codesign --verify --strict "$bundle"
env -u VANORA_MACOS_DESKTOP_HELPER "$vanora" computer-use status

temporary=$(mktemp -d)
fixture_pid=
stop_fixture() {
  if [[ -n $fixture_pid ]]; then
    kill "$fixture_pid" 2>/dev/null || true
    wait "$fixture_pid" 2>/dev/null || true
    fixture_pid=
  fi
}
cleanup() {
  stop_fixture
  rm -rf -- "$temporary"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
fixture="$temporary/vanora-desktop-fixture"
xcrun --sdk macosx clang -O2 -fobjc-arc -mmacosx-version-min=14.0 -Wall -Wextra \
  -framework AppKit -framework Carbon "$source_dir/SmokeFixture.m" -o "$fixture"

cargo test -p vanora-core --lib --locked --no-run
title="Vanora desktop installed smoke ${temporary##*/}"
"$fixture" "$title" > "$temporary/events" &
fixture_pid=$!
deadline=$((SECONDS + 10))
until grep -Fxq ready "$temporary/events"; do
  if ! kill -0 "$fixture_pid" 2>/dev/null || (( SECONDS >= deadline )); then
    printf 'The native fixture did not become the foreground window.\n' >&2
    exit 1
  fi
  sleep 0.1
done

env -u VANORA_MACOS_DESKTOP_HELPER -u VANORA_DESKTOP_SMOKE_X11_DISPLAY \
  VANORA_DESKTOP_SMOKE_BINARY="$vanora" VANORA_DESKTOP_SMOKE_WINDOW="$title" \
  VANORA_DESKTOP_SMOKE_INITIAL_LABEL='Vanora press fixture' \
  VANORA_DESKTOP_SMOKE_ACTIVATED_LABEL='Vanora press fixture 1' \
  cargo test -p vanora-core --lib --locked installed_desktop_helper_ -- --ignored --test-threads=1 \
  | tee "$temporary/installed-tests.log"
if ! grep -Fxq 'running 2 tests' "$temporary/installed-tests.log"; then
  printf 'Expected two installed desktop smoke tests.\n' >&2
  exit 1
fi
stop_fixture

VANORA_MACOS_DESKTOP_HELPER="$helper" VANORA_MACOS_DESKTOP_FIXTURE="$fixture" \
  cargo test -p vanora-computer-use --locked macos::tests::native_desktop -- --ignored --nocapture
