# List commands.
[default]
help:
    @just --list

# Install tools and this clone's git hooks.
setup:
    mise install
    hk install --mise

# Format Rust and TOML sources.
fmt:
    cargo fmt --all
    taplo fmt

# Check formatting without writing.
fmt-check:
    cargo fmt --all -- --check
    taplo fmt --check

# Clippy on all targets and features; warnings are errors.
lint:
    cargo clippy --all-targets --all-features -- -D warnings

# Spell-check sources, comments, and identifiers.
spell:
    typos

# Detect unused dependencies across the workspace.
unused-deps:
    cargo shear

# Run nextest and doctests.
test:
    cargo nextest run --all-targets --all-features
    cargo test --doc --all-features

# Coverage via cargo-llvm-cov; `min` enforces line percentage.
cov min="0":
    cargo llvm-cov nextest --all-features --workspace --fail-under-lines {{min}}

# Mutation testing (slow; not part of `just ci`).
mutants *args:
    cargo mutants {{args}}

# Build every target and feature.
build:
    cargo build --all-targets --all-features

# Run the app.
run *args:
    cargo run -p claveso-server -- {{args}}

# Build API docs (no deps); warnings are errors.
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
ci: fmt-check lint spell unused-deps test build doc audit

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
