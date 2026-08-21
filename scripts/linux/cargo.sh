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
# Forward the variables that change what a run does, so callers can drive the
# container the same way they would a local cargo.
env_args=""
for v in RUST_LOG RUST_BACKTRACE STREAM_WRITE_FIXTURES; do
  eval "val=\${$v-}"
  [ -n "$val" ] && env_args="$env_args -e $v=$val"
done

# shellcheck disable=SC2086
exec docker run --rm $env_args \
  -v "$repo:/src" \
  -v stream-cargo-registry:/usr/local/cargo/registry \
  -v stream-cargo-git:/usr/local/cargo/git \
  -e CARGO_TARGET_DIR=/src/target-docker \
  -e CARGO_TERM_COLOR="${CARGO_TERM_COLOR:-never}" \
  -w /src \
  stream-build cargo "$@"
