#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 1 ]]; then
  printf 'Usage: %s <package directory>\n' "$0" >&2
  exit 2
fi

repo_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
destination=$1
mkdir -p "$destination/third-party-licenses"
install -m 644 "$repo_root/LICENSE" "$repo_root/THIRD_PARTY_NOTICES.md" "$destination/"

for crate in vanora-sandbox vanora-tui-sdk; do
  install -m 644 "$repo_root/crates/$crate/LICENSE" "$destination/third-party-licenses/$crate.txt"
done
install -m 644 "$repo_root/LICENSE" "$destination/third-party-licenses/tenon.txt"
install -m 644 "$repo_root/crates/vanora-core/src/storage/transcript/LICENSE" \
  "$destination/third-party-licenses/vanora-session.txt"
install -m 644 "$repo_root/crates/vanora-tui/assets/lovely-mermaid.LICENSE" \
  "$destination/third-party-licenses/lovely-mermaid.txt"

revision=$(git -C "$repo_root" rev-parse --verify HEAD)
{
  printf 'Vanora source\n\n'
  printf 'https://github.com/VANORA-Team/vanora/tree/%s\n\n' "$revision"
  printf 'git clone https://github.com/VANORA-Team/vanora.git\n'
  printf 'cd vanora\ngit checkout %s\ngit submodule update --init --recursive\n' "$revision"
  printf 'cargo fetch --locked\nbash scripts/build-release.sh\n\n'
  printf 'Pinned submodule source\n\n'
  for crate in vanora-sandbox vanora-tui-sdk tenon; do
    submodule_revision=$(git -C "$repo_root" rev-parse "HEAD:crates/$crate")
    printf 'https://github.com/VANORA-Team/%s/tree/%s\n' "$crate" "$submodule_revision"
  done
} > "$destination/SOURCE.txt"
