#!/usr/bin/env bash
# Usage: http-smoke.sh <base-url>; set OPENAPI_OUT to save the served OpenAPI document.
set -euo pipefail

base=${1:?usage: http-smoke.sh <base-url>}
root=$(cd "$(dirname "$0")/.." && pwd)
expected=$(cd "$root" && awk '/^\[workspace\.package\]$/ { s = 1; next } /^\[/ { s = 0 } s && /^version = / { gsub(/"/, "", $3); print $3; exit }' Cargo.toml)

for _ in $(seq 1 30); do
    curl -fsS --max-time 2 "$base/readyz" >/dev/null 2>&1 && break
    sleep 1
done
curl -fsS --max-time 2 "$base/healthz" >/dev/null
curl -fsS --max-time 2 "$base/readyz" >/dev/null

info=$(curl -fsS --max-time 2 "$base/api/v1/info")
grep -q "\"version\":\"$expected\"" <<<"$info" || {
    echo "the server reports $info, expected version $expected" >&2
    exit 1
}

if [[ -n ${OPENAPI_OUT:-} ]]; then
    curl -fsS --max-time 5 "$base/api/openapi.json" -o "$OPENAPI_OUT"
    grep -q '"openapi"' "$OPENAPI_OUT"
fi
echo "smoke ok: $base ($expected)"
