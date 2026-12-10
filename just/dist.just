set working-directory := '..'

platform := (if os() == 'macos' { 'darwin' } else { os() }) + '-' + (if arch() == 'x86_64' { 'amd64' } else if arch() == 'aarch64' { 'arm64' } else { arch() })

# List distribution and packaging targets.
[default]
[private]
help:
    @{{ just_executable() }} --list dist

# Build a release binary for the host and package it like CI does into dist/.
binary:
    cargo build --release --locked -p claveso-server
    scripts/package.sh target/release/claveso-server "{{ platform }}" dist

# Build the container image from the working tree.
image:
    podman build --format docker -t claveso .

# Smoke-test a built image: health, non-root user, ffmpeg and license.
[env("RUNTIME", "podman")]
smoke image="claveso":
    scripts/image-smoke.sh "{{ image }}"
