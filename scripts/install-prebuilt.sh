#!/usr/bin/env bash
# Installs prebuilt Corpeti Cast release binaries (from a GitHub Release tarball — no Rust required!).
set -euo pipefail

BUNDLE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BIN_DIR="${HOME}/.local/bin"
APP_DIR="${HOME}/.local/share/applications"
ICON_DIR="${HOME}/.local/share/icons/hicolor/scalable/apps"
SYSTEMD_DIR="${HOME}/.config/systemd/user"
EXT_DIR="${HOME}/.local/share/gnome-shell/extensions/corpeti-cast@corpeti.dev"

mkdir -p "${BIN_DIR}" "${APP_DIR}" "${ICON_DIR}" "${SYSTEMD_DIR}" "${EXT_DIR}"

install -m 755 "${BUNDLE_DIR}/bin/corpeti-cast" "${BIN_DIR}/corpeti-cast"
install -m 755 "${BUNDLE_DIR}/bin/corpeti-castd" "${BIN_DIR}/corpeti-castd"
install -m 755 "${BUNDLE_DIR}/bin/corpeti-cast-gui" "${BIN_DIR}/corpeti-cast-gui"

install -m 644 "${BUNDLE_DIR}/packaging/corpeti-cast.desktop" "${APP_DIR}/corpeti-cast.desktop"
install -m 644 "${BUNDLE_DIR}/packaging/corpeti-cast.svg" "${ICON_DIR}/corpeti-cast.svg"
rm -f "${HOME}/.local/share/icons/hicolor/icon-theme.cache" \
      "${HOME}/.local/share/icons/hicolor"/{64x64,128x128,256x256}/apps/corpeti-cast.png
touch "${HOME}/.local/share/icons/hicolor" "${APP_DIR}/corpeti-cast.desktop"
command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database "${APP_DIR}" || true

install -m 644 "${BUNDLE_DIR}/packaging/corpeti-castd.service" "${SYSTEMD_DIR}/corpeti-castd.service"
systemctl --user daemon-reload
systemctl --user enable --now corpeti-castd.service
systemctl --user restart corpeti-castd.service

if command -v gnome-shell >/dev/null 2>&1; then
    install -m 644 "${BUNDLE_DIR}/packaging/gnome-extension/corpeti-cast@corpeti.dev/metadata.json" "${EXT_DIR}/metadata.json"
    install -m 644 "${BUNDLE_DIR}/packaging/gnome-extension/corpeti-cast@corpeti.dev/extension.js" "${EXT_DIR}/extension.js"
    install -m 644 "${BUNDLE_DIR}/packaging/gnome-extension/corpeti-cast@corpeti.dev/stylesheet.css" "${EXT_DIR}/stylesheet.css"
    if command -v gnome-extensions >/dev/null 2>&1; then
        gnome-extensions enable corpeti-cast@corpeti.dev || true
    fi
fi

echo "Corpeti Cast installed to ${BIN_DIR}!"
"${BIN_DIR}/corpeti-cast" diag || true
