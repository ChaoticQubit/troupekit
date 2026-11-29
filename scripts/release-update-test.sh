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
  printf '#!/bin/sh\nset -eu\n[ "$1" = update ] || exit 9\n[ "$2" = --config ] || exit 8\ncp "$3" "%s/seen-config"\n%s\n' "$root" "$2" > "$path"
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
  printf '[workspace]\ngit_tag_enable = false\n\n[changelog]\nheader = "h"\n' > release-plz.toml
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
seen="$root/seen-config"
section="$(awk '/^\[/ { s = $0 } /^git_only = true$/ || /^git_tag_name = "v\{\{ version \}\}"$/ { print s }' "$seen" | sort -u)"
[ "$section" = "[workspace]" ] || fail "update config does not set git_only and git_tag_name under [workspace]: '$section'"
[ "$(grep -cE '^(git_only|git_tag_name) = ' "$seen")" = 2 ] || fail "update config does not set both keys once"
grep -qx 'header = "h"' "$seen" || fail "update config dropped the changelog section"
grep -qE '^(git_only|git_tag_name)' release-plz.toml && fail "release-plz.toml itself was changed"

for key in 'git_only = false' 'git_tag_name = "x-{{ version }}"'; do
  cd "$(repo "preset-$(printf '%s' "$key" | cut -d' ' -f1)")"
  printf '[workspace]\n%s\n' "$key" > release-plz.toml
  git commit -qam "chore: preset"
  rm -f "$root/called"
  if RELEASE_PLZ="$(fake preset "touch $root/called")" sh "$script" release/0.3 >/dev/null 2>&1; then fail "preset '$key' accepted"; fi
  [ ! -e "$root/called" ] || fail "release-plz ran with preset '$key'"
done

cd "$(repo noconfig)"
git rm -q release-plz.toml
git commit -qm "chore: drop config"
rm -f "$root/called"
if RELEASE_PLZ="$(fake noconfig "touch $root/called")" sh "$script" release/0.3 >/dev/null 2>&1; then fail "missing release-plz.toml accepted"; fi
[ ! -e "$root/called" ] || fail "release-plz ran without release-plz.toml"

chatty="$(fake chatty "$bump; $log; printf '* \`troupekit-trace\`: 0.3.0 -> 0.3.1\\n* \`troupekit-core\`: 0.3.0 -> 0.3.1\\n'")"
cd "$(repo chatty)"
out="$(RELEASE_PLZ="$chatty" sh "$script" release/0.3 2>/dev/null)" || fail "chatty run exited non-zero"
[ "$out" = "release-update/0.3.1" ] || fail "chatty run stdout is not only the branch line: '$out'"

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

same="$(fake same 'printf "\\n## [0.3.0] - 2026-11-28\\n\\n### Fixed\\n\\n- A fix\\n" >> CHANGELOG.md')"
cd "$(repo same)"
if RELEASE_PLZ="$same" sh "$script" release/0.3 >/dev/null 2>&1; then fail "changelog without a version bump accepted"; fi
[ "$(git rev-list --count HEAD)" = 1 ] || fail "changelog without a version bump was committed"
[ -z "$(git status --porcelain)" ] || fail "changelog without a version bump left a dirty tree"

down="$(fake down 'sed -i.bak "s/0.3.0/0.2.9/" Cargo.toml && rm Cargo.toml.bak; printf "\\n## [0.2.9] - 2026-11-28\\n" >> CHANGELOG.md')"
cd "$(repo down)"
if RELEASE_PLZ="$down" sh "$script" release/0.3 >/dev/null 2>&1; then fail "version downgrade accepted"; fi
[ "$(git rev-list --count HEAD)" = 1 ] || fail "version downgrade was committed"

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
