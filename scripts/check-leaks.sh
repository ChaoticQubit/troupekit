#!/bin/sh
set -eu
dir="${1:-.}"
pattern='(^|/)(claude|agents)\.md$|(^|/)\.claude/|^docs/|^graphify-out/'
list="$(mktemp)"
trap 'rm -f "$list"' EXIT
git -C "$dir" ls-files -z > "$list"
leaks="$(tr '\0' '\n' < "$list" | LC_ALL=C grep -aiE "$pattern" || true)"
if [ -n "$leaks" ]; then
  echo "internal agent files are tracked; untrack them and keep them in .gitignore:" >&2
  echo "$leaks" >&2
  exit 1
fi
echo "leaks ok"
