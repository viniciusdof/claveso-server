#!/usr/bin/env bash
# Usage: release-version.sh fields|check|new <tag>  |  release-version.sh gate
# Prints key=value lines for $GITHUB_OUTPUT; errors go to stderr.
set -euo pipefail

die() {
    echo "$*" >&2
    exit 1
}

semver_re='^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-([0-9A-Za-z.-]+))?$'

parse() {
    [[ $1 =~ $semver_re ]] || die "not a release tag: $1 (expected vX.Y.Z or vX.Y.Z-pre)"
}

# Exit 0 when $1 > $2 under semver precedence.
greater() {
    parse "$1"
    local a=("${BASH_REMATCH[1]}" "${BASH_REMATCH[2]}" "${BASH_REMATCH[3]}") a_pre=${BASH_REMATCH[5]}
    parse "$2"
    local b=("${BASH_REMATCH[1]}" "${BASH_REMATCH[2]}" "${BASH_REMATCH[3]}") b_pre=${BASH_REMATCH[5]}
    local i
    for i in 0 1 2; do
        ((a[i] > b[i])) && return 0
        ((a[i] < b[i])) && return 1
    done
    [[ -z $a_pre && -n $b_pre ]] && return 0
    [[ -z $a_pre || -z $b_pre ]] && return 1
    local IFS=.
    local -a ap bp
    read -ra ap <<<"$a_pre"
    read -ra bp <<<"$b_pre"
    for ((i = 0; i < ${#ap[@]} && i < ${#bp[@]}; i++)); do
        local x=${ap[i]} y=${bp[i]}
        [[ $x == "$y" ]] && continue
        if [[ $x =~ ^[0-9]+$ && $y =~ ^[0-9]+$ ]]; then
            ((x > y)) && return 0 || return 1
        fi
        [[ $x =~ ^[0-9]+$ ]] && return 1
        [[ $y =~ ^[0-9]+$ ]] && return 0
        [[ $x > $y ]] && return 0 || return 1
    done
    ((${#ap[@]} > ${#bp[@]}))
}

release_tags() {
    git tag -l 'v*' | while read -r t; do
        [[ $t =~ $semver_re ]] && echo "$t"
    done
}

cargo_version() {
    awk '/^\[workspace\.package\]$/ { s = 1; next } /^\[/ { s = 0 } s && /^version = / { gsub(/"/, "", $3); print $3; exit }' Cargo.toml
}

lock_version() {
    awk '$0 == "name = \"claveso-server\"" { getline; gsub(/"/, "", $3); print $3; exit }' Cargo.lock
}

highest() {
    local tag=$1 prefix=$2 t
    while read -r t; do
        [[ -z $t || $t == *-* || $t != "$prefix"* ]] && continue
        greater "$t" "$tag" && { echo false; return; }
    done <<<"$(release_tags)"
    echo true
}

fields() {
    local tag=$1
    parse "$tag"
    local major=${BASH_REMATCH[1]} minor=${BASH_REMATCH[2]} pre=${BASH_REMATCH[5]}
    echo "tag=$tag"
    echo "version=${tag#v}"
    if [[ -n $pre ]]; then
        echo "prerelease=true"
        echo "latest=false"
        echo "latest_major=false"
        echo "latest_minor=false"
    else
        echo "prerelease=false"
        echo "latest=$(highest "$tag" v)"
        echo "latest_major=$(highest "$tag" "v$major.")"
        echo "latest_minor=$(highest "$tag" "v$major.$minor.")"
    fi
}

check() {
    local tag=$1 cargo lock
    parse "$tag"
    cargo=$(cargo_version)
    lock=$(lock_version)
    [[ $cargo == "${tag#v}" ]] || die "$tag does not match Cargo.toml version $cargo"
    [[ $lock == "${tag#v}" ]] || die "$tag does not match Cargo.lock version $lock (run cargo update --workspace)"
}

new() {
    local tag=$1 t
    parse "$tag"
    [[ -z $(git tag -l "$tag") ]] || die "$tag already exists"
    while read -r t; do
        [[ -z $t ]] && continue
        greater "$tag" "$t" || die "$tag is not greater than the existing $t"
    done <<<"$(release_tags)"
}

cmd=${1:-}
case $cmd in
    fields) fields "${2:?tag required}" ;;
    check)
        check "${2:?tag required}"
        fields "$2"
        ;;
    new) new "${2:?tag required}" ;;
    gate)
        version=$(cargo_version)
        tag="v$version"
        # 0.0.0 marks a tree that was never meant to be released.
        if [[ $version == 0.0.0 || -n $(git tag -l "$tag") ]]; then
            echo "release=false"
            exit 0
        fi
        new "$tag"
        check "$tag"
        echo "release=true"
        fields "$tag"
        ;;
    *) die "usage: release-version.sh fields|check|new <tag> | gate" ;;
esac
