#!/usr/bin/env bash
set -euo pipefail

image=${1:?usage: image-smoke.sh <image>}
runtime=${RUNTIME:-docker}
name="claveso-smoke-$$"
port=3000

cleanup() { "$runtime" rm -f "$name" >/dev/null 2>&1 || true; }
trap cleanup EXIT

"$runtime" run --rm --entrypoint sh "$image" -c 'test -r /usr/local/share/claveso/LICENSE && test -r /usr/local/share/claveso/THIRD_PARTY_LICENSES.html && test -r /usr/local/share/claveso/licenses/alpine-3.17.6-MIT.txt'
"$runtime" run --rm --entrypoint ffmpeg "$image" -version >/dev/null
uid=$("$runtime" run --rm --entrypoint id "$image")
grep -q 'uid=10001' <<<"$uid"

"$runtime" run -d --name "$name" -p 127.0.0.1::"$port" "$image" >/dev/null
mapped=$("$runtime" port "$name" "$port"/tcp | cut -d: -f2)
for _ in $(seq 1 30); do
    curl -fsS --max-time 2 "http://127.0.0.1:$mapped/healthz" >/dev/null && break
    sleep 1
done
curl -fsS --max-time 2 "http://127.0.0.1:$mapped/healthz"
curl -fsS --max-time 2 "http://127.0.0.1:$mapped/readyz"
