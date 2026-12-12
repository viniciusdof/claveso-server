#!/usr/bin/env bash
# Usage: release-prepare.sh <tag>; commits the version bump and changelog on the current HEAD.
set -euo pipefail

tag=${1:?usage: release-prepare.sh <tag>}
here=$(cd "$(dirname "$0")" && pwd)
"$here/release-version.sh" new "$tag"
version=${tag#v}

perl -0pi -e 's/(\[workspace\.package\]\nversion = ")[^"]*"/${1}'"$version"'"/' Cargo.toml
cargo update --workspace --quiet
"$here/release-version.sh" check "$tag" >/dev/null
git cliff --tag "$tag" --output CHANGELOG.md

git add Cargo.toml Cargo.lock CHANGELOG.md
git commit --quiet -m "chore(release): $tag"
git log -1 --oneline
