#!/bin/sh
# Stream host installer.
#
#   curl -fsSL https://stream.c0di.com/i | sh -s -- <setup-code>
#
# Downloads `stream-hostd`, hands it the setup code the phone issued, and
# registers it with the OS service manager so the computer stays reachable.
#
# Deliberate choices, since this runs unattended on someone's machine:
#
#   * Nothing needs root. Everything lands under $HOME and runs as a user
#     service — a screen-capture daemon has no business being system-wide, and
#     on Linux it could not capture the session from there anyway.
#   * The download is checksum-verified against the release's own SHA256 file.
#   * The setup code is written to a 0600 file rather than baked into the
#     service unit, so it stays out of `ps` and out of world-readable config.
#   * Re-running upgrades in place. The host identity and paired devices live
#     in the data directory and are never touched.
set -eu

BASE="${STREAM_INSTALL_BASE:-https://stream.c0di.com}"
API="${STREAM_API:-$BASE}"

say()  { printf '%s\n' "$*"; }
step() { printf '  %s\n' "$*"; }
die()  { printf '\nstream: %s\n' "$*" >&2; exit 1; }

CODE="${1-}"
[ -n "$CODE" ] || die "no setup code.

Open Stream on your phone, tap Add computer, and copy the command it shows."

# --------------------------------------------------------------- environment

OS="$(uname -s)"
ARCH="$(uname -m)"
case "$OS" in
  Linux)  os=linux ;;
  Darwin) os=macos ;;
  *) die "Stream hosts run on Linux and macOS. This is $OS." ;;
esac
case "$ARCH" in
  x86_64|amd64) arch=x86_64 ;;
  aarch64|arm64) arch=aarch64 ;;
  *) die "no Stream host build for $ARCH." ;;
esac
target="$os-$arch"

if [ "$os" = linux ] && [ -z "${WAYLAND_DISPLAY-}${DISPLAY-}" ]; then
  say "note: no graphical session detected. The host installs fine, but it can"
  say "      only capture a screen once you are logged in to a desktop."
fi

command -v curl >/dev/null 2>&1 || die "curl is required."

case "$os" in
  linux) data="${XDG_DATA_HOME:-$HOME/.local/share}/stream-host" ;;
  macos) data="$HOME/Library/Application Support/Stream Host" ;;
esac
bindir="$HOME/.local/bin"
bin="$bindir/stream-hostd"

say ""
say "Stream host → $target"

# ------------------------------------------------------------------ download

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT INT TERM

step "downloading"
curl -fsSL --retry 3 -o "$tmp/stream-hostd" "$BASE/dl/$target" \
  || die "could not download the host for $target from $BASE."

# The release publishes a checksum next to every binary. A missing one means
# something is wrong with the release, not that verification is optional.
step "verifying"
curl -fsSL --retry 3 -o "$tmp/sum" "$BASE/dl/$target.sha256" \
  || die "no checksum published for $target; refusing to install unverified."
expected="$(cut -d' ' -f1 < "$tmp/sum" | tr -d '\r\n')"
if command -v sha256sum >/dev/null 2>&1; then
  actual="$(sha256sum "$tmp/stream-hostd" | cut -d' ' -f1)"
elif command -v shasum >/dev/null 2>&1; then
  actual="$(shasum -a 256 "$tmp/stream-hostd" | cut -d' ' -f1)"
else
  die "no sha256sum or shasum available to verify the download."
fi
[ "$expected" = "$actual" ] || die "checksum mismatch — the download is not what the release published.
  expected $expected
  got      $actual"

chmod +x "$tmp/stream-hostd"
"$tmp/stream-hostd" --version >/dev/null 2>&1 || die "the downloaded host does not run on this machine."

# ------------------------------------------------------------------- install

mkdir -p "$bindir" "$data"
chmod 700 "$data"
# Replace by rename so a running service keeps its open file until restart.
mv "$tmp/stream-hostd" "$bin.new" && mv "$bin.new" "$bin"

# The code the phone issued. 0600, and the daemon deletes it once it is spent.
umask 077
printf '%s\n' "$CODE" > "$data/enroll-code"

step "installed to $bin"

# ------------------------------------------------------------------- service

if [ "$os" = linux ]; then
  units="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
  mkdir -p "$units"
  cat > "$units/stream-host.service" <<UNIT
[Unit]
Description=Stream host
After=graphical-session.target
PartOf=graphical-session.target

[Service]
Type=simple
ExecStart=$bin
Environment=STREAM_API=$API
Environment=STREAM_HOST_DATA=$data
Restart=on-failure
RestartSec=5

[Install]
WantedBy=default.target
UNIT
  if command -v systemctl >/dev/null 2>&1 && systemctl --user show-environment >/dev/null 2>&1; then
    systemctl --user daemon-reload
    systemctl --user enable --now stream-host.service
    step "running as a systemd user service"
    started=yes
  else
    say ""
    say "systemd user services are not available here. Start the host with:"
    say "  STREAM_API=$API STREAM_HOST_DATA='$data' $bin"
    started=no
  fi
else
  agents="$HOME/Library/LaunchAgents"
  plist="$agents/com.stream.host.plist"
  mkdir -p "$agents"
  cat > "$plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>com.stream.host</string>
  <key>ProgramArguments</key><array><string>$bin</string></array>
  <key>EnvironmentVariables</key><dict>
    <key>STREAM_API</key><string>$API</string>
    <key>STREAM_HOST_DATA</key><string>$data</string>
  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardErrorPath</key><string>$data/stream-host.log</string>
  <key>StandardOutPath</key><string>$data/stream-host.log</string>
</dict>
</plist>
PLIST
  launchctl bootout "gui/$(id -u)/com.stream.host" 2>/dev/null || true
  launchctl bootstrap "gui/$(id -u)" "$plist"
  step "running as a launch agent"
  started=yes
  say ""
  say "macOS will ask for Screen Recording and Accessibility permission the"
  say "first time your phone connects. Grant both, in System Settings →"
  say "Privacy & Security."
fi

say ""
if [ "$started" = yes ]; then
  say "Done. Your phone should show this computer in a moment."
else
  say "Done. Your phone will show this computer once the host is running."
fi
