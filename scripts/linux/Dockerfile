# Build/check environment for the Linux host backend. Used from macOS to
# compile-check and unit-test `stream-capture`'s Linux code without a Linux
# desktop; the real portal/PipeWire/VA-API paths need a running session and a
# GPU, so runtime verification happens on a real machine (see
# docs/platform-notes.md).
FROM rust:1.88-bookworm

RUN apt-get update && apt-get install -y --no-install-recommends \
      pkg-config clang libclang-dev \
      libpipewire-0.3-dev libspa-0.2-dev \
      libva-dev libdrm-dev \
      libdbus-1-dev libxkbcommon-dev \
      libssl-dev \
      libgtk-3-dev libwebkit2gtk-4.1-dev libsoup-3.0-dev \
      libayatana-appindicator3-dev librsvg2-dev patchelf \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
