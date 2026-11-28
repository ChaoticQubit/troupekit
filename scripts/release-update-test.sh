#!/bin/sh
set -eu
script="$(cd "$(dirname "$0")" && pwd)/release-update.sh"
root="$(mktemp -d)"
trap 'rm -rf "$root"' EXIT
fails=0

fail() {
  echo "FAIL: $1" >&2
  fails=$((fails + 1))
}

fake() {
  path="$root/fake-$1"
  printf '#!/bin/sh\nset -eu\n[ "$1" = update ] || exit 9\n%s\n' "$2" > "$path"
  chmod +x "$path"
  echo "$path"
}

repo() {
  dir="$root/repo-$1"
  mkdir -p "$dir/src"
  cd "$dir"
  git init -q -b main
  git config user.name test
  git config user.email test@example.invalid
  printf '[workspace.package]\nversion = "0.3.0"\n' > Cargo.toml
  printf '# Changelog\n\n## [Unreleased]\n' > CHANGELOG.md
  echo 'fn main() {}' > src/lib.rs
  git add -A
  git commit -q -m "chore: seed"
  echo "$dir"
}

bump='sed -i.bak "s/0.3.0/0.3.1/" Cargo.toml && rm Cargo.toml.bak'
log='printf "\\n## [0.3.1] - 2026-11-28\\n\\n### Fixed\\n\\n- A fix\\n" >> CHANGELOG.md'

ok="$(fake ok "$bump; $log")"
cd "$(repo ok)"
out="$(RELEASE_PLZ="$ok" sh "$script" release/0.3)" || fail "ok run exited non-zero"
[ "$out" = "release-update/0.3.1" ] || fail "ok run printed '$out'"
[ "$(git rev-parse --abbrev-ref HEAD)" = "release-update/0.3.1" ] || fail "ok run not on the new branch"
subject="$(git log -1 --format=%s)"
[ "$subject" = "chore(release): set the workspace version to 0.3.1 and update the changelog" ] || fail "ok subject '$subject'"
[ "$(git diff --name-only HEAD~1 HEAD | LC_ALL=C sort | tr '\n' ' ')" = "CHANGELOG.md Cargo.toml " ] || fail "ok commit touched other files"
[ -z "$(git status --porcelain)" ] || fail "ok run left a dirty tree"

called="$root/called"
spy="$(fake spy "touch $called")"
cd "$(repo ref)"
for ref in main release/1.0 release/0.3/x feat/release/0.3 "release/0.3 "; do
  if RELEASE_PLZ="$spy" sh "$script" "$ref" >/dev/null 2>&1; then fail "ref '$ref' accepted"; fi
done
[ ! -e "$called" ] || fail "release-plz ran for a refused ref"

wide="$(fake wide "$bump; $log; echo x >> src/lib.rs")"
cd "$(repo wide)"
if RELEASE_PLZ="$wide" sh "$script" release/0.3 >/dev/null 2>&1; then fail "source edit accepted"; fi
[ "$(git rev-list --count HEAD)" = 1 ] || fail "source edit was committed"

nolog="$(fake nolog "$bump")"
cd "$(repo nolog)"
if RELEASE_PLZ="$nolog" sh "$script" release/0.3 >/dev/null 2>&1; then fail "bump without changelog accepted"; fi
[ "$(git rev-list --count HEAD)" = 1 ] || fail "bump without changelog was committed"

noop="$(fake noop ":")"
cd "$(repo noop)"
out="$(RELEASE_PLZ="$noop" sh "$script" release/0.3)" || fail "no-op run exited non-zero"
[ -z "$out" ] || fail "no-op run printed '$out'"
[ "$(git rev-list --count HEAD)" = 1 ] || fail "no-op run committed"

cd "$(repo dirty)"
echo y >> src/lib.rs
rm -f "$called"
if RELEASE_PLZ="$spy" sh "$script" release/0.3 >/dev/null 2>&1; then fail "dirty tree accepted"; fi
[ ! -e "$called" ] || fail "release-plz ran on a dirty tree"

[ "$fails" -eq 0 ] || { echo "$fails failed" >&2; exit 1; }
echo "release-update ok"
