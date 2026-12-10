set working-directory := '..'

# List release targets.
[default]
[private]
help:
    @{{ just_executable() }} --list release

# Preview the notes of the unreleased commits. Writes nothing.
changelog:
    git cliff --unreleased --strip header

# Push `release/vX.Y.Z` from origin/main (version from git-cliff unless given); CI opens the release PR.
pr version="":
    scripts/release-pr.sh "{{ version }}"

# Check that a tag matches the Cargo.toml and Cargo.lock versions.
check tag:
    scripts/release-version.sh check "{{ tag }}"

# Move pinned GitHub Actions to their latest release allowed by .github/jactionlint.yaml.
actions-update:
    GITHUB_TOKEN="${GITHUB_TOKEN:-$(gh auth token)}" jactionlint update --apply
