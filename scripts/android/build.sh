#!/usr/bin/env bash
# Build the Android client inside the container from scripts/android/Dockerfile,
# which carries the same JDK / SDK / NDK the release workflow uses.
#
#   scripts/android/build.sh                 # assembleDebug
#   scripts/android/build.sh assembleRelease # what CI publishes (unsigned)
#
# Everything else is scripts/build-android.sh, run inside the image.
set -euo pipefail
repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
docker build -q -t stream-android -f "$repo/scripts/android/Dockerfile" "$repo/scripts/android" >/dev/null
exec docker run --rm \
  -v "$repo:/src" \
  -v stream-cargo-registry:/usr/local/cargo/registry \
  -v stream-cargo-git:/usr/local/cargo/git \
  -v stream-gradle:/root/.gradle \
  -e CARGO_TARGET_DIR=/src/target-android \
  -e CARGO_TERM_COLOR=never \
  -e ANDROID_TARGETS="${ANDROID_TARGETS:-arm64-v8a}" \
  -w /src \
  stream-android scripts/build-android.sh "$@"
