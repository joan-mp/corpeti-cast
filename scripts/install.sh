#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN_DIR="${HOME}/.local/bin"
APP_DIR="${HOME}/.local/share/applications"
ICON_DIR="${HOME}/.local/share/icons/hicolor/scalable/apps"
SYSTEMD_DIR="${HOME}/.config/systemd/user"
EXT_DIR="${HOME}/.local/share/gnome-shell/extensions/corpeti-cast@corpeti.dev"

echo "==> Building optimized release binaries..."
cargo build --release --manifest-path "${ROOT_DIR}/Cargo.toml"

echo "==> Installing binaries to ${BIN_DIR}..."
mkdir -p "${BIN_DIR}" "${APP_DIR}" "${ICON_DIR}" "${SYSTEMD_DIR}" "${EXT_DIR}"
install -m 755 "${ROOT_DIR}/target/release/corpeti-cast" "${BIN_DIR}/corpeti-cast"
install -m 755 "${ROOT_DIR}/target/release/corpeti-castd" "${BIN_DIR}/corpeti-castd"
install -m 755 "${ROOT_DIR}/target/release/corpeti-cast-gui" "${BIN_DIR}/corpeti-cast-gui"

echo "==> Installing desktop launcher & icon..."
install -m 644 "${ROOT_DIR}/packaging/corpeti-cast.desktop" "${APP_DIR}/corpeti-cast.desktop"
install -m 644 "${ROOT_DIR}/packaging/corpeti-cast.svg" "${ICON_DIR}/corpeti-cast.svg"
rm -f "${HOME}/.local/share/icons/hicolor/icon-theme.cache"
command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "${APP_DIR}" || true

echo "==> Installing systemd user service (corpeti-castd)..."
install -m 644 "${ROOT_DIR}/packaging/corpeti-castd.service" "${SYSTEMD_DIR}/corpeti-castd.service"
systemctl --user daemon-reload
systemctl --user enable corpeti-castd.service
echo "==> Restarting corpeti-castd with the installed binary..."
systemctl --user restart corpeti-castd.service

echo "==> Installing GNOME Shell Quick Settings extension..."
install -m 644 "${ROOT_DIR}/packaging/gnome-extension/corpeti-cast@corpeti.dev/metadata.json" "${EXT_DIR}/metadata.json"
install -m 644 "${ROOT_DIR}/packaging/gnome-extension/corpeti-cast@corpeti.dev/extension.js" "${EXT_DIR}/extension.js"
if command -v gnome-extensions >/dev/null 2>&1; then
    gnome-extensions enable corpeti-cast@corpeti.dev || true
fi

echo ""
echo "Installation complete!"
echo "  - Run GUI:          corpeti-cast-gui (or search 'Corpeti Cast' in GNOME)"
echo "  - Run CLI:          corpeti-cast scan / cast / present / bench / diag"
echo "  - Quick Settings:   Top-right GNOME System Menu -> 'Screen Cast'"
