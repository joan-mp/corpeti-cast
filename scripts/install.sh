#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN_DIR="${HOME}/.local/bin"
APP_DIR="${HOME}/.local/share/applications"
ICON_DIR="${HOME}/.local/share/icons/hicolor/scalable/apps"
SYSTEMD_DIR="${HOME}/.config/systemd/user"
EXT_DIR="${HOME}/.local/share/gnome-shell/extensions/corpeti-cast@corpeti.dev"

echo "==> Checking runtime prerequisites..."
MISSING_WARNINGS=()
if ! command -v cargo >/dev/null 2>&1; then
    echo "ERROR: Rust toolchain (cargo) not found. Install via https://rustup.rs" >&2
    exit 1
fi
if ! command -v pactl >/dev/null 2>&1; then
    MISSING_WARNINGS+=("pactl (pulseaudio-utils / pipewire-pulseaudio) — required for virtual TV audio output")
fi
if ! python3 -c 'import gi; gi.require_version("Gtk","4.0"); gi.require_version("Adw","1")' >/dev/null 2>&1; then
    MISSING_WARNINGS+=("GTK4 + libadwaita PyGObject bindings (python3-gobject, gtk4, libadwaita) — required for corpeti-cast-gui")
fi
if ! command -v gst-inspect-1.0 >/dev/null 2>&1 || ! gst-inspect-1.0 pipewiresrc >/dev/null 2>&1; then
    MISSING_WARNINGS+=("GStreamer PipeWire plugin (pipewire-gstreamer / gstreamer1.0-pipewire) — required for screen & audio capture")
fi
if [ "${#MISSING_WARNINGS[@]}" -gt 0 ]; then
    echo "WARNING: Some optional/runtime dependencies appear missing:"
    for w in "${MISSING_WARNINGS[@]}"; do
        echo "  - ${w}"
    done
    echo "See README.md for distro package commands (Fedora / Ubuntu / Arch). Continuing install..."
fi

echo "==> Building optimized release binaries (corpeti-cast, corpeti-castd)..."
cargo build --release --manifest-path "${ROOT_DIR}/Cargo.toml"

echo "==> Installing binaries and native GTK4/libadwaita GUI to ${BIN_DIR}..."
mkdir -p "${BIN_DIR}" "${APP_DIR}" "${ICON_DIR}" "${SYSTEMD_DIR}" "${EXT_DIR}"
install -m 755 "${ROOT_DIR}/target/release/corpeti-cast" "${BIN_DIR}/corpeti-cast"
install -m 755 "${ROOT_DIR}/target/release/corpeti-castd" "${BIN_DIR}/corpeti-castd"
install -m 755 "${ROOT_DIR}/packaging/gui/corpeti-cast-gui.py" "${BIN_DIR}/corpeti-cast-gui"

echo "==> Installing desktop launcher & icon..."
install -m 644 "${ROOT_DIR}/packaging/corpeti-cast.desktop" "${APP_DIR}/corpeti-cast.desktop"
install -m 644 "${ROOT_DIR}/packaging/corpeti-cast.svg" "${ICON_DIR}/corpeti-cast.svg"
rm -f "${HOME}/.local/share/icons/hicolor/icon-theme.cache" \
      "${HOME}/.local/share/icons/hicolor"/{64x64,128x128,256x256}/apps/corpeti-cast.png
touch "${HOME}/.local/share/icons/hicolor" "${APP_DIR}/corpeti-cast.desktop"
command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "${APP_DIR}" || true

echo "==> Installing systemd user service (corpeti-castd)..."
install -m 644 "${ROOT_DIR}/packaging/corpeti-castd.service" "${SYSTEMD_DIR}/corpeti-castd.service"
systemctl --user daemon-reload
systemctl --user enable corpeti-castd.service
echo "==> Restarting corpeti-castd with the installed binary..."
systemctl --user restart corpeti-castd.service

if command -v gnome-shell >/dev/null 2>&1; then
    echo "==> Installing GNOME Shell Quick Settings extension..."
    install -m 644 "${ROOT_DIR}/packaging/gnome-extension/corpeti-cast@corpeti.dev/metadata.json" "${EXT_DIR}/metadata.json"
    install -m 644 "${ROOT_DIR}/packaging/gnome-extension/corpeti-cast@corpeti.dev/extension.js" "${EXT_DIR}/extension.js"
    install -m 644 "${ROOT_DIR}/packaging/gnome-extension/corpeti-cast@corpeti.dev/stylesheet.css" "${EXT_DIR}/stylesheet.css"
    if command -v gnome-extensions >/dev/null 2>&1; then
        gnome-extensions enable corpeti-cast@corpeti.dev || true
    fi
fi

echo ""
echo "Installation complete!"
echo "  - Diagnostics:      ${BIN_DIR}/corpeti-cast diag"
echo "  - Run GUI:          corpeti-cast-gui (or search 'Corpeti Cast' in Applications)"
echo "  - Run CLI:          corpeti-cast scan / cast / mode / status / stop"
if command -v gnome-shell >/dev/null 2>&1; then
    echo "  - Quick Settings:   Top-right GNOME System Menu -> 'Screen Cast' (log out & back in once on Wayland)"
fi
echo ""
echo "Running quick system check:"
"${BIN_DIR}/corpeti-cast" diag || true
