#!/usr/bin/env bash
# Usage: package.sh <binary> <platform> [out-dir]
set -euo pipefail

binary=${1:?usage: package.sh <binary> <platform> [out-dir]}
platform=${2:?usage: package.sh <binary> <platform> [out-dir]}
out=${3:-dist}
root=$(cd "$(dirname "$0")/.." && pwd)
name="claveso-server-$platform"

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/$name/licenses" "$out"

install -m 0755 "$binary" "$stage/$name/claveso-server"
cp "$root/LICENSE" "$root/THIRD_PARTY_LICENSES.html" "$root/claveso.toml.example" "$stage/$name/"
cp "$root/crates/claveso-protocol/LICENSE" "$stage/$name/licenses/MIT-claveso-protocol.txt"
cp "$root/crates/claveso-connector/LICENSE" "$stage/$name/licenses/MIT-claveso-connector.txt"
cp "$root"/crates/claveso-server/static/vendor/*.txt "$stage/$name/licenses/"

tar -czf "$out/$name.tar.gz" -C "$stage" "$name"
(cd "$out" && shasum -a 256 "$name.tar.gz" >"$name.tar.gz.sha256")
echo "$out/$name.tar.gz"
