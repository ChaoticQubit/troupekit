#!/bin/sh
set -eu
here="$(cd "$(dirname "$0")" && pwd)"
script="$here/release-push.sh"
workflow="$here/../.github/workflows/release-update.yml"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }
g() { git -c user.name=t -c user.email=t@example.invalid "$@"; }

git init -q --bare "$work/origin.git"
mkdir -p "$work/release-update"
g clone -q "$work/origin.git" "$work/src" 2>/dev/null
cd "$work/src"
printf '[workspace.package]\nversion = "0.3.0"\n' > Cargo.toml
echo '# Changelog' > CHANGELOG.md
git add -A
g commit -q -m "chore: seed"
seed="$(git rev-parse HEAD)"
echo '## [Unreleased]' >> CHANGELOG.md
g commit -qam "docs: unreleased"
g push -q origin HEAD:refs/heads/release/0.3
base="$(git rev-parse HEAD)"

bundle() {
  name="$1"
  shift
  git switch -q -c "$name" "$base"
  "$@"
  git bundle create -q "$work/$name.bundle" "$base..$name" 2>/dev/null
  git switch -q --detach "$base"
}
good() { sed -i.bak 's/0.3.0/0.3.1/' Cargo.toml && rm Cargo.toml.bak && echo '## [0.3.1]' >> CHANGELOG.md && g commit -qam "chore(release): bump"; }
wide() { good; echo x > build.rs && git add build.rs && g commit -q --amend --no-edit; }
two() { good; echo more >> CHANGELOG.md && g commit -qam "chore: second"; }
bundle release-update/0.3.1 good
git switch -q -c release-update/0.3.4 "$seed"
sed -i.bak 's/0.3.0/0.3.4/' Cargo.toml && rm Cargo.toml.bak && g commit -qam "chore(release): stale bump"
git bundle create -q "$work/release-update/0.3.4.bundle" "$seed..release-update/0.3.4" 2>/dev/null
git switch -q --detach "$base"
bundle release-update/0.3.2 wide
bundle release-update/0.3.3 two

g clone -q --branch release/0.3 "$work/origin.git" "$work/dst" 2>/dev/null
cd "$work/dst"
run() { sh "$script" "$@" >/dev/null 2>&1; }

run "$work/release-update/0.3.2.bundle" release-update/0.3.2 "$base" && fail "bundle with a source file pushed"
run "$work/release-update/0.3.3.bundle" release-update/0.3.3 "$base" && fail "bundle with two commits pushed"
run "$work/release-update/0.3.1.bundle" main "$base" && fail "branch main accepted"
run "$work/release-update/0.3.1.bundle" release/0.3 "$base" && fail "branch release/0.3 accepted"
run "$work/release-update/0.3.4.bundle" release-update/0.3.4 "$base" && fail "commit not on the dispatched SHA pushed"
other="$(git -C "$work/src" rev-parse release-update/0.3.1)"
run "$work/release-update/0.3.1.bundle" release-update/0.3.1 "$other" && fail "wrong base accepted"
[ -z "$(git ls-remote --heads origin 'release-update/*')" ] || fail "a refused bundle reached origin"

out="$(sh "$script" "$work/release-update/0.3.1.bundle" release-update/0.3.1 "$base")" || fail "good bundle refused"
[ "$out" = release-update/0.3.1 ] || fail "good bundle printed '$out'"
[ "$(git ls-remote --heads origin release-update/0.3.1 | cut -f1)" = "$other" ] || fail "good bundle not pushed as built"
run "$work/release-update/0.3.1.bundle" release-update/0.3.1 "$base" && fail "existing branch overwritten"

job() { awk -v j="  $1:" '$0 == j { on = 1; next } on && /^  [a-z]/ { on = 0 } on' "$workflow"; }
update="$(job update)"
push="$(job push)"
printf '%s\n' "$update" | grep -q 'contents: read' || fail "update job is not read-only"
printf '%s\n' "$update" | grep -q 'contents: write' && fail "update job has a write token"
printf '%s\n' "$update" | grep -q 'persist-credentials: false' || fail "update job keeps checkout credentials"
printf '%s\n' "$push" | grep -q 'contents: write' || fail "push job cannot push"
printf '%s\n' "$push" | grep -qE 'cargo|rustup|release-plz' && fail "push job runs the toolchain"
printf '%s\n' "$push" | grep -q 'scripts/release-push.sh' || fail "push job does not use release-push.sh"
echo "release-push-test: PASS"
