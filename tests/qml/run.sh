#!/bin/sh
# Run with Quickshell and Python 3. No desktop session or installed Vitals service is needed.
set -eu
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
export HOME="$tmp" XDG_RUNTIME_DIR="$tmp/run" XDG_CONFIG_HOME="$tmp/config" XDG_CACHE_HOME="$tmp/cache"
export QT_QPA_PLATFORM=offscreen VITALS_QML_TEST=1
unset WAYLAND_DISPLAY DISPLAY
mkdir -m 700 "$XDG_RUNTIME_DIR"
install -Dm755 mock-cli.py "$HOME/.local/bin/vitals-monitor"
# Quickshell imports only modules within the config directory.
cp -r shell.qml ../../dms/Vitals/HudSession.qml ../../dms/Vitals/i18n "$tmp/"
timeout 15s qs --no-color -p "$tmp/shell.qml"
