#!/bin/sh
set -eu
[ "$#" -eq 1 ] || { echo "usage: sh scripts/release-update.sh <release/0.x>" >&2; exit 2; }
ref="$1"
printf '%s' "$ref" | grep -qxE 'release/0\.[0-9]+' || { echo "refused ref '$ref': only release/0.x" >&2; exit 2; }
[ -z "$(git status --porcelain)" ] || { echo "working tree not clean" >&2; exit 1; }

[ -f release-plz.toml ] || { echo "release-plz.toml not found" >&2; exit 1; }
grep -qx '\[workspace\]' release-plz.toml || { echo "release-plz.toml has no [workspace] table" >&2; exit 1; }
if grep -qE '^[[:space:]]*(git_only|git_tag_name)[[:space:]]*=' release-plz.toml; then
  echo "release-plz.toml must not set git_only or git_tag_name; the update config adds them" >&2
  exit 1
fi
workspace_version() { sed -n '/^\[workspace\.package\]/,/^\[/s/^version *= *"\([^"]*\)".*/\1/p' | head -n 1; }
before="$(git show HEAD:Cargo.toml | workspace_version)"
printf '%s' "$before" | grep -qxE '0\.[0-9]+\.[0-9]+' || { echo "unreadable workspace version '$before' at HEAD" >&2; exit 1; }
config="$(mktemp)"
trap 'rm -f "$config"' EXIT
awk '{ print } $0 == "[workspace]" { print "git_only = true"; print "git_tag_name = \"v{{ version }}\"" }' release-plz.toml > "$config"

"${RELEASE_PLZ:-release-plz}" update --config "$config" >&2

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

version="$(workspace_version < Cargo.toml)"
printf '%s' "$version" | grep -qxE '0\.[0-9]+\.[0-9]+' || { echo "unreadable workspace version '$version'" >&2; git reset -q --hard; exit 1; }
highest="$(printf '%s\n%s\n' "$before" "$version" | sort -t. -k1,1n -k2,2n -k3,3n | tail -n 1)"
if [ "$version" = "$before" ] || [ "$highest" != "$version" ]; then
  echo "workspace version $before -> $version does not increase" >&2
  git reset -q --hard
  git clean -qfd
  exit 1
fi
grep -qF "## [$version]" CHANGELOG.md || { echo "CHANGELOG.md has no section for $version" >&2; git reset -q --hard; exit 1; }

branch="release-update/$version"
git switch -q -c "$branch"
git add -A
git commit -q -m "chore(release): set the workspace version to $version and update the changelog"
echo "$branch"
