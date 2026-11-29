#!/bin/sh
set -eu
here="$(cd "$(dirname "$0")" && pwd)"
check="$here/check-dev-deps.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }

ws() {
  dir="$work/$1"
  mkdir -p "$dir/a/src" "$dir/b/src"
  printf '[workspace]\nmembers = ["a", "b"]\nresolver = "2"\n' > "$dir/Cargo.toml"
  printf '[package]\nname = "a"\nversion = "0.1.0"\nedition = "2021"\n' > "$dir/a/Cargo.toml"
  printf '[package]\nname = "b"\nversion = "0.1.0"\nedition = "2021"\n%s\n\n[dev-dependencies]\n%s\n' "$2" "$3" > "$dir/b/Cargo.toml"
  : > "$dir/a/src/lib.rs"
  : > "$dir/b/src/lib.rs"
  echo "$dir"
}

sh "$check" "$(ws versioned '' 'a = { path = "../a", version = "0.1.0" }')" >/dev/null || fail "versioned path dev-dependency rejected"
sh "$check" "$(ws private 'publish = false' 'a = { path = "../a" }')" >/dev/null || fail "unpublished crate rejected"
if out="$(sh "$check" "$(ws bare '' 'a = { path = "../a" }')" 2>&1)"; then
  fail "path-only dev-dependency passed"
fi
case "$out" in
  *"b -> a (dev)"*) ;;
  *) fail "path-only dev-dependency not named: $out" ;;
esac
sh "$check" "$here/.." >/dev/null || fail "this workspace has a path-only dependency in a published crate"
echo "check-dev-deps-test: PASS"
