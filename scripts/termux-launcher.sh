#!/system/bin/sh
set -eu
arch=$(uname -m)
case "$arch" in
  aarch64|x86_64) ;;
  *) echo "Unsupported Termux architecture: $arch" >&2; exit 1 ;;
esac
root=$(dirname "$(readlink -f "$0")")
exec "$root/bin/$arch/vanora" "$@"
