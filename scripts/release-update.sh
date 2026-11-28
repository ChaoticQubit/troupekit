#!/bin/sh
set -eu
[ "$#" -eq 1 ] || { echo "usage: sh scripts/release-update.sh <release/0.x>" >&2; exit 2; }
ref="$1"
printf '%s' "$ref" | grep -qxE 'release/0\.[0-9]+' || { echo "refused ref '$ref': only release/0.x" >&2; exit 2; }
[ -z "$(git status --porcelain)" ] || { echo "working tree not clean" >&2; exit 1; }

"${RELEASE_PLZ:-release-plz}" update

changed="$(git status --porcelain | cut -c4-)"
[ -n "$changed" ] || { echo "nothing to release on $ref" >&2; exit 0; }

outside="$(printf '%s\n' "$changed" | grep -vE '^(Cargo\.lock|CHANGELOG\.md|(.+/)?Cargo\.toml)$' || true)"
if [ -n "$outside" ]; then
  echo "release-plz update changed files outside manifests and changelog:" >&2
  echo "$outside" >&2
  git reset -q --hard
  git clean -qfd
  exit 1
fi
printf '%s\n' "$changed" | grep -qx 'CHANGELOG.md' || {
  echo "release-plz update wrote no CHANGELOG.md section" >&2
  git reset -q --hard
  exit 1
}

version="$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version *= *"\([^"]*\)".*/\1/p' Cargo.toml | head -n 1)"
printf '%s' "$version" | grep -qxE '0\.[0-9]+\.[0-9]+' || { echo "unreadable workspace version '$version'" >&2; git reset -q --hard; exit 1; }
grep -qF "## [$version]" CHANGELOG.md || { echo "CHANGELOG.md has no section for $version" >&2; git reset -q --hard; exit 1; }

branch="release-update/$version"
git switch -q -c "$branch"
git add -A
git commit -q -m "chore(release): set the workspace version to $version and update the changelog"
echo "$branch"
