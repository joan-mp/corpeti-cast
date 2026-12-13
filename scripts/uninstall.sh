#!/usr/bin/env bash
set -euo pipefail

BIN_DIR="${HOME}/.local/bin"
APP_DIR="${HOME}/.local/share/applications"
ICON_DIR="${HOME}/.local/share/icons/hicolor/scalable/apps"
SYSTEMD_DIR="${HOME}/.config/systemd/user"
EXT_DIR="${HOME}/.local/share/gnome-shell/extensions/corpeti-cast@corpeti.dev"

echo "==> Stopping and disabling corpeti-castd user service..."
if command -v systemctl >/dev/null 2>&1; then
    systemctl --user stop corpeti-castd.service 2>/dev/null || true
    systemctl --user disable corpeti-castd.service 2>/dev/null || true
fi
rm -f "${SYSTEMD_DIR}/corpeti-castd.service"
command -v systemctl >/dev/null 2>&1 && systemctl --user daemon-reload 2>/dev/null || true

echo "==> Disabling and removing GNOME Shell Quick Settings extension..."
if command -v gnome-extensions >/dev/null 2>&1; then
    gnome-extensions disable corpeti-cast@corpeti.dev 2>/dev/null || true
fi
rm -rf "${EXT_DIR}"

echo "==> Removing binaries, desktop entry, and icon..."
rm -f "${BIN_DIR}/corpeti-cast" "${BIN_DIR}/corpeti-castd" "${BIN_DIR}/corpeti-cast-gui"
rm -f "${APP_DIR}/corpeti-cast.desktop"
rm -f "${ICON_DIR}/corpeti-cast.svg"
rm -f "${HOME}/.local/share/icons/hicolor/icon-theme.cache"
command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "${APP_DIR}" || true

echo "Corpeti Cast uninstalled cleanly."
