#!/usr/bin/env bash
set -euo pipefail

usage() {
  printf 'Usage: %s [path to Vanora.app] [--verify-provider <evidence directory>] [--verify-input <evidence directory>]\n' "$0" >&2
  printf 'The default installation is /Applications/Vanora.app.\n' >&2
  exit 2
}

installation=/Applications/Vanora.app
if [[ $# -gt 0 && $1 != --* ]]; then
  installation=$1
  shift
fi
provider_evidence=
input_evidence=
while [[ $# -gt 0 ]]; do
  case "$1" in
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

source_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
provider_smoke="$source_dir/../../runtime/computer_use_transport/fixtures/installed_provider_smoke.py"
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

if [[ -n $provider_evidence ]]; then
  fixture="$temporary/vanora-desktop-fixture"
  xcrun --sdk macosx clang -O2 -fobjc-arc -mmacosx-version-min=14.0 -Wall -Wextra \
    -framework AppKit -framework Carbon -framework CoreGraphics "$source_dir/SmokeFixture.m" -o "$fixture"
  title="Vanora desktop installed smoke ${temporary##*/}"
  "$fixture" "$title" > "$temporary/events" &
  fixture_pid=$!
  wait_fixture_event "$temporary/events" ready
  env -u VANORA_MACOS_DESKTOP_HELPER \
    python3 "$provider_smoke" --ephemeral --vanora "$vanora" --window "$title" --evidence-dir "$provider_evidence"
  stop_fixture
fi

if [[ -n $input_evidence ]]; then
  env -u VANORA_MACOS_DESKTOP_HELPER \
    python3 "$provider_smoke" --ephemeral --verify-input --vanora "$vanora" --evidence-dir "$input_evidence"
fi

