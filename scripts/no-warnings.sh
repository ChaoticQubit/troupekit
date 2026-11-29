#!/bin/sh
set -eu
[ "$#" -ge 1 ] || { echo "usage: sh scripts/no-warnings.sh <command> [args...]" >&2; exit 2; }
dir="$(mktemp -d)"
trap 'rm -rf "$dir"' EXIT

{ "$@" 2>&1 && echo 0 > "$dir/rc" || echo "$?" > "$dir/rc"; } | tee "$dir/log"
rc="$(cat "$dir/rc")"

warnings="$(tr -d '\033' < "$dir/log" | sed 's/\[[0-9;]*[mK]//g' | grep -n '^warning:' || true)"
if [ -n "$warnings" ]; then
  echo "warnings are errors; the command printed:" >&2
  printf '%s\n' "$warnings" >&2
  [ "$rc" -ne 0 ] && exit "$rc"
  exit 1
fi
exit "$rc"
