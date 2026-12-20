#!/usr/bin/env bash
# Usage: release-prepare.sh <tag>; commits the version bump, changelog and README release references on the current HEAD.
set -euo pipefail

tag=${1:?usage: release-prepare.sh <tag>}
here=$(cd "$(dirname "$0")" && pwd)
"$here/release-version.sh" new "$tag"
version=${tag#v}

perl -0pi -e 's/(\[workspace\.package\]\nversion = ")[^"]*"/${1}'"$version"'"/' Cargo.toml
VERSION="$version" perl -pi -e 's#(ghcr\.io/viniciusdof/claveso-server:)\S+#${1}$ENV{VERSION}#' README.md
VERSION="$version" perl -pi -e 's#(claveso-sdk = \{ git = "https://github\.com/viniciusdof/claveso-server\.git", tag = "v)[^"]+"#${1}$ENV{VERSION}"#' README.md
grep -q "ghcr.io/viniciusdof/claveso-server:$version" README.md
grep -q "tag = \"v$version\"" README.md
cargo update --workspace --quiet
"$here/release-version.sh" check "$tag" >/dev/null
git cliff --tag "$tag" --output CHANGELOG.md

git add Cargo.toml Cargo.lock CHANGELOG.md README.md
git commit --quiet -m "chore(release): $tag"
git log -1 --oneline
