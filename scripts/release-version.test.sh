#!/usr/bin/env bash
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/release-version.sh"
repo=$(mktemp -d)
trap 'rm -rf "$repo"' EXIT
cd "$repo"
git init -q
git config user.email test@example.com
git config user.name test
git commit -q --allow-empty -m init

failures=0
fail() {
    echo "FAIL: $*" >&2
    failures=$((failures + 1))
}

set_version() {
    printf '[workspace]\nmembers = []\n\n[workspace.package]\nversion = "%s"\nedition = "2024"\n\n[workspace.dependencies]\nfoo = { version = "9.9.9" }\n' "$1" >Cargo.toml
    printf '[[package]]\nname = "claveso-protocol"\nversion = "9.9.9"\n\n[[package]]\nname = "claveso-server"\nversion = "%s"\n' "${2:-$1}" >Cargo.lock
}

tags() {
    git tag | xargs -r git tag -d >/dev/null
    local t
    for t in "$@"; do git tag "$t"; done
}

expect_ok() {
    local want=$1 out
    shift
    if ! out=$("$script" "$@" 2>&1); then
        fail "$* exited non-zero: $out"
        return
    fi
    local line
    while read -r line; do
        [[ -z $line ]] && continue
        grep -qx -- "$line" <<<"$out" || fail "$*: missing '$line' in: $(tr '\n' ' ' <<<"$out")"
    done <<<"$want"
}

expect_err() {
    local want=$1 out
    shift
    if out=$("$script" "$@" 2>&1); then
        fail "$* should fail, got: $out"
    elif ! grep -q -- "$want" <<<"$out"; then
        fail "$*: expected error '$want', got: $out"
    fi
}

set_version 0.1.0
tags

expect_err "not a release tag" new 0.1.0
expect_err "not a release tag" new v0.1
expect_err "not a release tag" new v01.0.0
expect_ok "" new v0.1.0

tags v0.1.0
expect_err "already exists" new v0.1.0
expect_err "not greater" new v0.0.9
expect_err "not greater" new v0.1.0-rc.1
expect_ok "" new v0.1.1-rc.1

tags v0.2.0-rc.2
expect_err "not greater" new v0.2.0-rc.1
expect_err "not greater" new v0.2.0-beta
expect_ok "" new v0.2.0-rc.10
expect_ok "" new v0.2.0

set_version 0.2.0
expect_ok "" check v0.2.0
expect_err "Cargo.toml" check v0.2.1
set_version 0.2.0 0.1.0
expect_err "Cargo.lock" check v0.2.0

tags v0.1.0 v0.2.0 v1.0.0 v1.1.0 v1.1.1 v2.0.0-rc.1
expect_ok "prerelease=true
latest=false
latest_major=false
latest_minor=false" fields v2.0.0-rc.1
expect_ok "version=1.1.1
prerelease=false
latest=true
latest_major=true
latest_minor=true" fields v1.1.1
expect_ok "latest=false
latest_major=true
latest_minor=true" fields v0.2.0
expect_ok "latest=false
latest_major=false
latest_minor=true" fields v1.0.0

tags v1.0.0 v1.1.0
expect_ok "latest=false
latest_major=false
latest_minor=true" fields v1.0.1
expect_ok "latest=true" fields v1.2.0

tags v0.1.0
set_version 0.0.0
expect_ok "release=false" gate
set_version 0.1.0
expect_ok "release=false" gate
set_version 0.2.0-rc.1
expect_ok "release=true
tag=v0.2.0-rc.1
prerelease=true" gate
set_version 0.2.0 0.1.0
expect_err "Cargo.lock" gate
set_version 0.0.5
expect_err "not greater" gate

if ((failures > 0)); then
    echo "$failures release-version check(s) failed" >&2
    exit 1
fi
echo "release-version: ok"
