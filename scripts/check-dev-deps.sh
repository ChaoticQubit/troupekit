#!/bin/sh
set -eu
dir="${1:-.}"
meta="$(cd "$dir" && cargo metadata --no-deps --offline --format-version 1)"
bad="$(printf '%s' "$meta" | jq -r '.packages[] | select(.publish == null) | .name as $crate | .dependencies[] | select(.path != null and .req == "*") | "\($crate) -> \(.name) (\(.kind // "normal"))"')"
if [ -n "$bad" ]; then
  echo "a published crate has a path dependency without a version; cargo drops it from the published manifest:" >&2
  echo "$bad" >&2
  exit 1
fi
echo "dev-deps ok"
