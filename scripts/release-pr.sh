#!/usr/bin/env bash
set -euo pipefail

version=${1:-}
git fetch --quiet --tags --force origin main
if [ "$(git branch --show-current)" != "main" ]; then
    echo "release from main" >&2
    exit 1
fi
if [ -n "$(git status --porcelain)" ]; then
    echo "the working tree is not clean" >&2
    exit 1
fi
if [ "$(git rev-parse HEAD)" != "$(git rev-parse origin/main)" ]; then
    echo "main is not at origin/main" >&2
    exit 1
fi
if [ -z "$version" ]; then
    version=$(git cliff --bumped-version 2>/dev/null)
fi
tag="v${version#v}"
scripts/release-version.sh new "$tag"
git cliff --unreleased --tag "$tag" --strip header
read -r -p "Open the release PR for $tag? [y/N] " answer
[ "$answer" = "y" ] || exit 1
git push --force origin "origin/main:refs/heads/release/$tag"
