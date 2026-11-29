#!/bin/sh
set -eu
[ "$#" -eq 3 ] || { echo "usage: sh scripts/release-push.sh <bundle> <release-update/0.x.y> <base-sha>" >&2; exit 2; }
bundle="$1"
branch="$2"
base="$3"
printf '%s' "$branch" | grep -qxE 'release-update/0\.[0-9]+\.[0-9]+' || { echo "refused branch '$branch'" >&2; exit 1; }
printf '%s' "$base" | grep -qxE '[0-9a-f]{40}' || { echo "refused base '$base'" >&2; exit 1; }
git bundle verify -q "$bundle" >/dev/null 2>&1 || { echo "bundle does not verify against this checkout" >&2; exit 1; }
git fetch -q --no-tags "$bundle" "refs/heads/$branch"
tip="$(git rev-parse FETCH_HEAD)"
[ "$(git rev-list --count "$base..$tip")" = 1 ] || { echo "the bundle must hold one commit" >&2; exit 1; }
[ "$(git rev-parse "$tip^")" = "$base" ] || { echo "the bundle commit is not on $base" >&2; exit 1; }
names="$(git diff --name-only --no-renames "$base" "$tip")"
outside="$(printf '%s\n' "$names" | grep -vE '^(Cargo\.lock|CHANGELOG\.md|(.+/)?Cargo\.toml)$' || true)"
[ -z "$outside" ] || { echo "the bundle changes files outside manifests and changelog:" >&2; echo "$outside" >&2; exit 1; }
if git ls-remote --exit-code --heads origin "$branch" >/dev/null; then
  echo "$branch already exists on origin; merge or delete it first" >&2
  exit 1
fi
git push -q origin "$tip:refs/heads/$branch"
echo "$branch"
