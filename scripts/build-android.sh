#!/usr/bin/env bash
# Build the Rust core for Android, generate Kotlin bindings, and place both
# where the Gradle project expects them. Then build the APK with Gradle.
#
# Requires: Android SDK + NDK (ANDROID_HOME), rust targets
#   rustup target add aarch64-linux-android x86_64-linux-android
# and cargo-ndk: cargo install cargo-ndk
#
# Usage: scripts/build-android.sh [gradle-task]   (default: assembleDebug)
#   ANDROID_TARGETS="arm64-v8a x86_64"  ABIs to build the Rust core for
#   scripts/build-android.sh assembleRelease      unsigned release APK
set -euo pipefail
cd "$(dirname "$0")/.."

APP=apps/android-client
JNILIBS="$APP/app/src/main/jniLibs"
GEN="$APP/app/src/main/java"

TARGETS=${ANDROID_TARGETS:-"arm64-v8a x86_64"}
GRADLE_TASK=${1:-assembleDebug}

command -v cargo-ndk >/dev/null || { echo "cargo install cargo-ndk first"; exit 1; }

echo "==> building stream-mobile-ffi for: $TARGETS"
# shellcheck disable=SC2086
cargo ndk $(for t in $TARGETS; do printf -- "-t %s " "$t"; done) -o "$JNILIBS" build -p stream-mobile-ffi --release

echo "==> generating Kotlin bindings"
HOST_LIB=$(ls "$JNILIBS"/arm64-v8a/libstream_mobile.so 2>/dev/null || ls "$JNILIBS"/*/libstream_mobile.so | head -1)
cargo run -p stream-mobile-ffi --bin uniffi-bindgen --release -- \
  generate --library "$HOST_LIB" --language kotlin --out-dir "$GEN" --no-format

echo "==> gradle $GRADLE_TASK"
(cd "$APP" && ./gradlew "$GRADLE_TASK")

# Release builds are deliberately unsigned: Library signs the APK it publishes,
# so no production key lives in this repository (see .library.json).
case "$GRADLE_TASK" in
  *Release*) OUT="$APP/app/build/outputs/apk/release" ;;
  *)         OUT="$APP/app/build/outputs/apk/debug" ;;
esac
echo "APK: $(ls "$OUT"/*.apk 2>/dev/null | tr '\n' ' ')"
