#!/usr/bin/env bash
# Build the Rust core for Android, generate Kotlin bindings, and place both
# where the Gradle project expects them. Then build the APK with Gradle.
#
# Requires: Android SDK + NDK (ANDROID_HOME), rust targets
#   rustup target add aarch64-linux-android x86_64-linux-android
# and cargo-ndk: cargo install cargo-ndk
set -euo pipefail
cd "$(dirname "$0")/.."

APP=apps/android-client
JNILIBS="$APP/app/src/main/jniLibs"
GEN="$APP/app/src/main/java"

TARGETS=${ANDROID_TARGETS:-"arm64-v8a x86_64"}

command -v cargo-ndk >/dev/null || { echo "cargo install cargo-ndk first"; exit 1; }

echo "==> building stream-mobile-ffi for: $TARGETS"
# shellcheck disable=SC2086
cargo ndk $(for t in $TARGETS; do printf -- "-t %s " "$t"; done) -o "$JNILIBS" build -p stream-mobile-ffi --release

echo "==> generating Kotlin bindings"
HOST_LIB=$(ls "$JNILIBS"/arm64-v8a/libstream_mobile.so 2>/dev/null || ls "$JNILIBS"/*/libstream_mobile.so | head -1)
cargo run -p stream-mobile-ffi --bin uniffi-bindgen --release -- \
  generate --library "$HOST_LIB" --language kotlin --out-dir "$GEN" --no-format

echo "==> gradle build"
cd "$APP" && ./gradlew assembleDebug
echo "APK: $APP/app/build/outputs/apk/debug/app-debug.apk"
