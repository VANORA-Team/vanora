#!/usr/bin/env bash
set -euo pipefail

usage() {
  printf 'Usage: %s [path to Vanora.app] [--verify-revocation] [--verify-clipboard] [--verify-negative-origin] [--verify-provider <evidence directory>] [--verify-input <evidence directory>]\n' "$0" >&2
  printf '       %s [path to Vanora.app] --verify-native-picker\n' "$0" >&2
  printf 'The default installation is /Applications/Vanora.app.\n' >&2
  exit 2
}

installation=/Applications/Vanora.app
if [[ $# -gt 0 && $1 != --* ]]; then
  installation=$1
  shift
fi
verify_revocation=false
verify_clipboard=false
native_picker=false
negative_origin=0
provider_evidence=
input_evidence=
while [[ $# -gt 0 ]]; do
  case "$1" in
    --verify-revocation) verify_revocation=true ;;
    --verify-clipboard) verify_clipboard=true ;;
    --verify-native-picker) native_picker=true ;;
    --verify-negative-origin) negative_origin=1 ;;
    --verify-provider)
      [[ -z $provider_evidence && -n ${2:-} && ${2:-} != --* ]] || usage
      provider_evidence=$2
      shift
      ;;
    --verify-input)
      [[ -z $input_evidence && -n ${2:-} && ${2:-} != --* ]] || usage
      input_evidence=$2
      shift
      ;;
    *) usage ;;
  esac
  shift
done
if $native_picker && { $verify_revocation || $verify_clipboard || (( negative_origin )) || [[ -n $provider_evidence || -n $input_evidence ]]; }; then
  usage
fi

source_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
provider_smoke="$source_dir/../../../vanora/src/runtime/computer_use_transport/fixtures/installed_provider_smoke.py"
installation=$(cd -- "$installation" && pwd -P)
vanora="$installation/Contents/MacOS/vanora"
helper="$installation/Contents/MacOS/vanora-computer-use"
if [[ ! -x $vanora ]]; then
  printf '%s is unavailable. Install the macOS release before running the desktop smoke test.\n' "$vanora" >&2
  exit 1
fi
if [[ ! -x $helper ]]; then
  printf '%s is unavailable. Reinstall the complete Vanora.app before running the desktop smoke test.\n' "$helper" >&2
  exit 1
fi
codesign --verify --deep --strict "$installation"

temporary=$(mktemp -d)
fixture_pid=
revocation_started=false
stop_fixture() {
  if [[ -n $fixture_pid ]]; then
    kill "$fixture_pid" 2>/dev/null || true
    wait "$fixture_pid" 2>/dev/null || true
    fixture_pid=
  fi
}
wait_fixture_event() {
  local event_file=$1 expected=$2 deadline=$((SECONDS + 10))
  until [[ -f $event_file ]] && grep -Fxq "$expected" "$event_file"; do
    if ! kill -0 "$fixture_pid" 2>/dev/null || (( SECONDS >= deadline )); then
      printf 'The native fixture did not report %s.\n' "$expected" >&2
      exit 1
    fi
    sleep 0.1
  done
}
cleanup() {
  stop_fixture
  rm -rf -- "$temporary"
  if $revocation_started; then
    printf 'Restore Accessibility and Screen Recording for Vanora in System Settings.\n' >&2
  fi
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

# A copy makes current_exe resolve inside the incomplete bundle.
incomplete="$temporary/incomplete/Vanora.app/Contents/MacOS"
mkdir -p "$incomplete"
cp -p "$vanora" "$incomplete/vanora"
status=0
env -u VANORA_MACOS_DESKTOP_HELPER "$incomplete/vanora" computer-use status \
  > "$temporary/missing-helper.out" 2> "$temporary/missing-helper.err" || status=$?
if [[ $status != 1 || -s $temporary/missing-helper.out ]] ||
  ! grep -Fq 'Install the complete Vanora.app' \
    "$temporary/missing-helper.err"; then
  printf 'The installed CLI did not diagnose the missing vanora-computer-use executable.\n' >&2
  cat "$temporary/missing-helper.err" >&2
  exit 1
fi
ln -s "$vanora" "$temporary/vanora"
vanora="$temporary/vanora"
env -u VANORA_MACOS_DESKTOP_HELPER "$vanora" computer-use status

fixture="$temporary/vanora-desktop-fixture"
xcrun --sdk macosx clang -O2 -fobjc-arc -mmacosx-version-min=14.0 -Wall -Wextra \
  -framework AppKit -framework Carbon -framework CoreGraphics "$source_dir/SmokeFixture.m" -o "$fixture"

cargo test -p vanora --lib --locked --no-run
title="Vanora desktop installed smoke ${temporary##*/}"
if $native_picker; then
  env -u VANORA_MACOS_DESKTOP_HELPER -u VANORA_DESKTOP_SMOKE_X11_DISPLAY \
    VANORA_DESKTOP_SMOKE_BINARY="$vanora" VANORA_DESKTOP_SMOKE_WINDOW="$title" \
    VANORA_MACOS_DESKTOP_FIXTURE="$fixture" \
    cargo test -p vanora --lib --locked \
    runtime::computer_use_transport::installed_tests::macos_picker_smoke::installed_macos_picker_observes_and_revokes_one_source \
    -- --ignored --exact --nocapture | tee "$temporary/picker-tests.log"
  if ! grep -Fxq 'running 1 test' "$temporary/picker-tests.log"; then
    printf 'Expected the installed macOS system picker test.\n' >&2
    exit 1
  fi
  exit 0
fi

"$fixture" "$title" > "$temporary/events" &
fixture_pid=$!
wait_fixture_event "$temporary/events" ready

env -u VANORA_MACOS_DESKTOP_HELPER -u VANORA_DESKTOP_SMOKE_X11_DISPLAY \
  VANORA_DESKTOP_SMOKE_BINARY="$vanora" VANORA_DESKTOP_SMOKE_WINDOW="$title" \
  VANORA_DESKTOP_SMOKE_INITIAL_LABEL='Vanora press fixture' \
  VANORA_DESKTOP_SMOKE_ACTIVATED_LABEL='Vanora press fixture 1' \
  cargo test -p vanora --lib --locked installed_desktop_helper_ -- --ignored --test-threads=1 \
  | tee "$temporary/installed-tests.log"
if ! grep -Fxq 'running 2 tests' "$temporary/installed-tests.log"; then
  printf 'Expected two installed desktop smoke tests.\n' >&2
  exit 1
fi
if [[ -n $provider_evidence ]]; then
  env -u VANORA_MACOS_DESKTOP_HELPER \
    python3 "$provider_smoke" --ephemeral --vanora "$vanora" --window "$title" --evidence-dir "$provider_evidence"
fi
stop_fixture

if [[ -n $input_evidence ]]; then
  env -u VANORA_MACOS_DESKTOP_HELPER \
    python3 "$provider_smoke" --ephemeral --verify-input --vanora "$vanora" --evidence-dir "$input_evidence"
fi

if (( negative_origin )); then
  printf 'Testing a negative Quartz origin and the fixture display backing scale.\n' >&2
fi
VANORA_MACOS_DESKTOP_HELPER="$helper" VANORA_MACOS_DESKTOP_FIXTURE="$fixture" \
  VANORA_MACOS_DESKTOP_NEGATIVE_ORIGIN="$negative_origin" \
  cargo test -p vanora-computer-use --lib --locked macos::tests::native_desktop -- --ignored --exact --nocapture \
  | tee "$temporary/native-tests.log"
if ! grep -Fxq 'running 1 test' "$temporary/native-tests.log"; then
  printf 'Expected the native macOS desktop smoke test.\n' >&2
  exit 1
fi

if $verify_clipboard; then
  printf 'Testing clipboard paste replaces the current clipboard with fixture text.\n' >&2
  clipboard_title="Vanora desktop clipboard smoke ${temporary##*/}"
  clipboard_events="$temporary/clipboard-events"
  "$fixture" "$clipboard_title" > "$clipboard_events" <<< 'focus-paste' &
  fixture_pid=$!
  wait_fixture_event "$clipboard_events" ready
  wait_fixture_event "$clipboard_events" paste-focused

  env -u VANORA_MACOS_DESKTOP_HELPER -u VANORA_DESKTOP_SMOKE_X11_DISPLAY \
    VANORA_DESKTOP_SMOKE_BINARY="$vanora" VANORA_DESKTOP_SMOKE_WINDOW="$clipboard_title" \
    VANORA_DESKTOP_SMOKE_PASTE_EVENTS="$clipboard_events" \
    cargo test -p vanora --lib --locked \
    runtime::computer_use_transport::installed_tests::installed_clipboard_paste_reaches_the_native_editor \
    -- --ignored --exact --nocapture \
    | tee "$temporary/clipboard-tests.log"
  if ! grep -Fxq 'running 1 test' "$temporary/clipboard-tests.log"; then
    printf 'Expected the installed macOS clipboard paste test.\n' >&2
    exit 1
  fi
  stop_fixture
fi

if $verify_revocation; then
  revocation_started=true
  VANORA_MACOS_DESKTOP_HELPER="$helper" VANORA_MACOS_DESKTOP_FIXTURE="$fixture" \
    cargo test -p vanora-computer-use --lib --locked macos::tests::native_permission_revocation -- --ignored --exact --nocapture \
    | tee "$temporary/revocation-tests.log"
  if ! grep -Fxq 'running 1 test' "$temporary/revocation-tests.log"; then
    printf 'Expected the native macOS permission revocation test.\n' >&2
    exit 1
  fi
fi
