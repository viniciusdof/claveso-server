set dotenv-load

# Run the server and the local Grafana stack (`just dev`).
mod dev 'just/dev.just'

# Package release binaries and the container image (`just dist`).
mod dist 'just/dist.just'

# Cut releases, preview changelogs, and update workflows (`just release`).
mod release 'just/release.just'

# List commands.
[default]
[private]
help:
    @{{ just_executable() }} --list

# Install tools, this clone's git hooks, Chromium for browser tests, and the local `.env`.
[group('setup')]
setup:
    mise install
    hk install --mise
    deno eval -A 'import { launch } from "@astral/astral"; (await launch()).close()'
    cp -n .env.example .env || true

# Format Rust, TOML, web JS, and Justfile sources.
[group('check')]
fmt:
    cargo fmt --all
    taplo fmt
    deno fmt
    for f in Justfile just/*.just; do "{{ just_executable() }}" --fmt --justfile "$f"; done

# Fail if rustfmt, taplo, deno fmt, or just --fmt would change a file. Does not write.
[group('check')]
fmt-check:
    cargo fmt --all -- --check
    taplo fmt --check
    deno fmt --check
    for f in Justfile just/*.just; do "{{ just_executable() }}" --fmt --check --justfile "$f"; done

# Clippy, Deno, workflow, Justfile, and shell lint. A warning is an error.
[group('check')]
lint:
    cargo clippy --all-targets --all-features -- -D warnings
    deno lint
    jactionlint
    zizmor --offline .github
    shellcheck scripts/*.sh
    for f in Justfile just/*.just; do just-lsp analyze "$f"; done

# Spell-check sources, comments, and identifiers.
[group('check')]
spell:
    typos

# Detect unused dependencies across the workspace.
[group('check')]
unused-deps:
    cargo shear

# Unit, integration (via nextest), doc, web JS unit, and release script tests.
[group('check')]
test:
    cargo nextest run --all-targets --all-features
    cargo test --doc --all-features
    deno test
    bash scripts/release-version.test.sh

# Astral browser tests for the web UI against the compiled server.
[group('check')]
test-browser:
    cargo build --all-targets --all-features
    deno test -A crates/claveso-server/tests/web/browser.e2e.js

# Coverage report via cargo-llvm-cov. Pass a minimum line percentage to enforce it.
[group('check')]
cov min="0":
    cargo llvm-cov nextest --all-features --workspace --fail-under-lines "{{ min }}"

# Mutation testing (slow; not part of `just ci`).
[group('check')]
[positional-arguments]
mutants *args:
    cargo mutants "$@"

# Build every target and feature.
[group('check')]
build:
    cargo build --all-targets --all-features

# API docs, without dependencies. A warning is an error.
[env("RUSTDOCFLAGS", "-D warnings")]
[group('check')]
doc:
    cargo doc --no-deps --all-features

# RustSec advisories and dependency policy (license, ban, source).
[group('check')]
audit:
    cargo audit
    cargo deny check

# Compile the web stylesheet with the Tailwind standalone CLI; pass `--watch` to keep it running.
[group('check')]
[positional-arguments]
css *args:
    tailwindcss -i crates/claveso-server/styles/web.css -o crates/claveso-server/static/web.css --minify "$@"

# Fail if the compiled web stylesheet is out of date with its sources.
[group('check')]
[script("bash", "-euo", "pipefail")]
css-check:
    mkdir -p target
    tailwindcss -i crates/claveso-server/styles/web.css -o target/web.css --minify 2>/dev/null
    cmp -s target/web.css crates/claveso-server/static/web.css || {
        echo "static/web.css is stale: run just css" >&2
        exit 1
    }

# Regenerate the CLI reference from the binary's usage spec.
[group('check')]
cli-docs:
    cargo build -q -p claveso-server --bin claveso-server
    ./target/debug/claveso-server __usage_spec__ > target/claveso.usage.kdl
    usage generate markdown --file target/claveso.usage.kdl --out-file docs/cli.md

# Fail if the CLI reference is out of date with the binary's usage spec.
[group('check')]
[script("bash", "-euo", "pipefail")]
cli-docs-check:
    cargo build -q -p claveso-server --bin claveso-server
    ./target/debug/claveso-server __usage_spec__ > target/claveso.usage.kdl
    usage generate markdown --file target/claveso.usage.kdl --out-file target/cli.md
    cmp -s target/cli.md docs/cli.md || {
        echo "docs/cli.md is stale: run just cli-docs" >&2
        exit 1
    }

# Regenerate the bundled third-party license listing.
[group('check')]
licenses:
    cargo about generate about.hbs -o THIRD_PARTY_LICENSES.html
    perl -pi -e 's/\r//g' THIRD_PARTY_LICENSES.html

# Fail if the bundled third-party license listing is stale.
[group('check')]
[script("bash", "-euo", "pipefail")]
licenses-check:
    cargo about generate about.hbs -o target/THIRD_PARTY_LICENSES.html
    perl -pi -e 's/\r//g' target/THIRD_PARTY_LICENSES.html
    cmp -s target/THIRD_PARTY_LICENSES.html THIRD_PARTY_LICENSES.html || {
        echo "THIRD_PARTY_LICENSES.html is stale: run just licenses" >&2
        exit 1
    }

# Rebuild the dev database from migrations and refresh `.sqlx` offline query data.
[group('check')]
db-prepare: (_sqlx-prepare "")

# Fail if `.sqlx` is out of date with the queries or migrations.
[group('check')]
db-check: (_sqlx-prepare "--check")

[script("bash", "-euo", "pipefail")]
_sqlx-prepare flags:
    db="{{ justfile_directory() }}/target/sqlx/dev.db"
    mkdir -p "$(dirname "$db")"
    rm -f "$db" "$db-wal" "$db-shm"
    export DATABASE_URL="sqlite:$db"
    sqlx database create
    sqlx migrate run --source crates/claveso-server/migrations
    cargo sqlx prepare --workspace {{ flags }} -- --all-targets --all-features

# Fail if the image's rust version drifts from mise.toml.
[group('check')]
[script("bash", "-euo", "pipefail")]
toolchain-check:
    pinned="$(mise current rust 2>/dev/null || true)"
    if [ -z "$pinned" ]; then
        echo "could not resolve the rust version from mise" >&2
        exit 1
    fi
    grep -q "rust:${pinned}-bookworm" Dockerfile || {
        echo "Dockerfile must build with rust $pinned" >&2
        exit 1
    }

# Fast pre-commit checks, the same as the hook. Does not run tests or the audit.
[group('ci')]
pre-commit: fmt-check css-check lint spell

# Required gate. pre-push and GitHub Actions run this recipe and nothing else.
[group('ci')]
ci: fmt-check lint spell css-check toolchain-check unused-deps db-check cli-docs-check test build licenses-check test-browser doc audit
