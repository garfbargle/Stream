#!/usr/bin/env bash
# Run cargo inside the Linux build container (scripts/linux/Dockerfile).
#
# The Linux host backend needs PipeWire, VA-API, D-Bus and xkbcommon headers,
# and the Tauri apps need GTK/WebKit. Rather than require those on every
# machine that touches this repo, build in the image that already has them.
#
#   scripts/linux/cargo.sh test --workspace
#
# Container builds use their own target directory: the image's glibc and the
# host's differ, and sharing one directory makes every switch a full rebuild.
set -euo pipefail
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
docker build -q -t stream-build -f "$repo/scripts/linux/Dockerfile" "$repo/scripts/linux" >/dev/null
exec docker run --rm \
  -v "$repo:/src" \
  -v stream-cargo-registry:/usr/local/cargo/registry \
  -v stream-cargo-git:/usr/local/cargo/git \
  -e CARGO_TARGET_DIR=/src/target-docker \
  -e CARGO_TERM_COLOR="${CARGO_TERM_COLOR:-never}" \
  -w /src \
  stream-build cargo "$@"
