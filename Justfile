set dotenv-load

# List commands.
[default]
help:
    @just --list

# Install tools, this clone's git hooks, Chromium for browser tests, and the local `.env`.
setup:
    mise install
    hk install --mise
    deno eval -A 'import { launch } from "@astral/astral"; (await launch()).close()'
    cp -n .env.example .env || true

# Format Rust, TOML and web JS sources.
fmt:
    cargo fmt --all
    taplo fmt
    deno fmt

# Check formatting without writing.
fmt-check:
    cargo fmt --all -- --check
    taplo fmt --check
    deno fmt --check

# Clippy and Deno lint; warnings are errors.
lint:
    cargo clippy --all-targets --all-features -- -D warnings
    deno lint

# Compile the web stylesheet with the Tailwind standalone CLI.
css *args:
    tailwindcss -i crates/claveso-server/styles/web.css -o crates/claveso-server/static/web.css --minify {{args}}

# Fail if the compiled web stylesheet is out of date with its sources.
css-check:
    #!/usr/bin/env bash
    set -euo pipefail
    out="{{justfile_directory()}}/target/web.css"
    mkdir -p "$(dirname "$out")"
    tailwindcss -i crates/claveso-server/styles/web.css -o "$out" --minify 2>/dev/null
    cmp -s "$out" crates/claveso-server/static/web.css || { echo "static/web.css is stale: run just css" >&2; exit 1; }

# Fail if the image's rust version drifts from mise.toml.
toolchain-check:
    #!/usr/bin/env bash
    set -euo pipefail
    pinned="$(mise current rust 2>/dev/null || true)"
    if [ -z "$pinned" ]; then
        echo "could not resolve the rust version from mise" >&2
        exit 1
    fi
    grep -q "rust:${pinned}-bookworm" Dockerfile || {
        echo "Dockerfile must build with rust $pinned" >&2
        exit 1
    }

# Regenerate the bundled third-party license listing.
licenses:
    cargo about generate about.hbs -o THIRD_PARTY_LICENSES.html
    perl -pi -e 's/\r//g' THIRD_PARTY_LICENSES.html

# Fail if the bundled third-party license listing is stale.
licenses-check:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo about generate about.hbs -o target/THIRD_PARTY_LICENSES.html
    perl -pi -e 's/\r//g' target/THIRD_PARTY_LICENSES.html
    cmp -s target/THIRD_PARTY_LICENSES.html THIRD_PARTY_LICENSES.html || {
        echo "THIRD_PARTY_LICENSES.html is stale: run just licenses" >&2
        exit 1
    }

# Spell-check sources, comments, and identifiers.
spell:
    typos

# Detect unused dependencies across the workspace.
unused-deps:
    cargo shear

# Rebuild the dev database from migrations and refresh `.sqlx` offline query data.
db-prepare: (_sqlx-prepare "")

# Fail if `.sqlx` is out of date with the queries or migrations.
db-check: (_sqlx-prepare "--check")

_sqlx-prepare flags:
    #!/usr/bin/env bash
    set -euo pipefail
    db="{{justfile_directory()}}/target/sqlx/dev.db"
    mkdir -p "$(dirname "$db")"
    rm -f "$db" "$db-wal" "$db-shm"
    export DATABASE_URL="sqlite:$db"
    sqlx database create
    sqlx migrate run --source crates/claveso-server/migrations
    cargo sqlx prepare --workspace {{flags}} -- --all-targets --all-features

# Run nextest, doctests, and web JS unit tests.
test:
    cargo nextest run --all-targets --all-features
    cargo test --doc --all-features
    deno test crates/claveso-server/tests/web/split_test.js crates/claveso-server/tests/web/components_test.js

# Run Astral browser tests for the web UI against the compiled server.
test-browser:
    cargo build -p claveso-server
    deno test -A crates/claveso-server/tests/web/browser_test.js

# Coverage via cargo-llvm-cov; `min` enforces line percentage.
cov min="0":
    cargo llvm-cov nextest --all-features --workspace --fail-under-lines {{min}}

# Mutation testing.
mutants *args:
    cargo mutants {{args}}

# Build every target and feature.
build:
    cargo build --all-targets --all-features

# Run the app.
run *args:
    cargo run -p claveso-server -- {{args}}

# Build the container image from the working tree.
image:
    podman build -t claveso .

# Smoke-test a built image: health, non-root user, ffmpeg and license.
image-smoke image="claveso":
    RUNTIME=podman scripts/image-smoke.sh {{image}}

# Start a local Grafana + Tempo + Prometheus stack.
otel-up:
    pitchfork start otel

# Stop the local observability stack.
otel-down:
    pitchfork stop otel

# Start the server and the observability stack in the background, waiting until both are ready.
dev:
    pitchfork start server

# Stop every background service of this project.
dev-stop:
    pitchfork stop --local

# Follow the logs of a background service.
logs name="server":
    pitchfork logs {{name}} --tail

# Build API docs
[env("RUSTDOCFLAGS", "-D warnings")]
doc:
    cargo doc --no-deps --all-features

# RustSec advisories and cargo-deny policy.
audit:
    cargo audit
    cargo deny check

# Fast checks (no tests or audit).
pre-commit: fmt-check lint spell

# Required gate, run by pre-push.
ci: fmt-check lint spell css-check toolchain-check unused-deps db-check test build licenses-check test-browser doc audit

# Preview unreleased changelog notes.
changelog:
    git cliff --unreleased --strip header

# Bump version, update CHANGELOG.md, commit, and tag (no push).
release version="":
    #!/usr/bin/env bash
    set -euo pipefail
    if [ "$(git branch --show-current)" != "main" ]; then
        echo "release from main" >&2
        exit 1
    fi
    if [ -n "$(git status --porcelain)" ]; then
        echo "the working tree is not clean" >&2
        exit 1
    fi
    just ci
    version="{{version}}"
    if [ -z "$version" ]; then
        version="$(git cliff --bumped-version 2>/dev/null)"
    fi
    version="${version#v}"
    tag="v$version"
    if ! [[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$ ]]; then
        echo "not a version: $version" >&2
        exit 1
    fi
    if git rev-parse -q --verify "refs/tags/$tag" >/dev/null; then
        echo "$tag already exists" >&2
        exit 1
    fi
    perl -0pi -e 's/(\[workspace\.package\]\nversion = ")[^"]*"/${1}'"$version"'"/' Cargo.toml
    if ! grep -q "^version = \"$version\"$" Cargo.toml; then
        echo "could not write the version to Cargo.toml" >&2
        exit 1
    fi
    cargo update --workspace
    git cliff --tag "$tag" -o CHANGELOG.md
    git add Cargo.toml Cargo.lock CHANGELOG.md
    git commit -m "chore(release): $tag"
    git tag -a "$tag" -m "$tag"
    echo "Tagged $tag. Push it with: git push origin main $tag"
