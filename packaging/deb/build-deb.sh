#!/usr/bin/env bash
# Builds a Debian/Ubuntu .deb package from prebuilt release artifacts (using dpkg-deb).
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
VERSION="${1:-$(awk -F'"' '/^version =/{print $2; exit}' "${ROOT_DIR}/Cargo.toml")}"
OUT_DIR="${2:-${ROOT_DIR}/dist}"
ARCH="$(dpkg --print-architecture 2>/dev/null || echo amd64)"

if ! command -v dpkg-deb >/dev/null 2>&1; then
    echo "ERROR: dpkg-deb not installed." >&2
    exit 1
fi
if [ ! -x "${ROOT_DIR}/target/release/corpeti-cast" ] || [ ! -x "${ROOT_DIR}/target/release/corpeti-castd" ]; then
    echo "ERROR: Release binaries not found. Run 'cargo build --release' first." >&2
    exit 1
fi

STAGE="$(mktemp -d)"
trap 'rm -rf "${STAGE}"' EXIT
mkdir -p "${OUT_DIR}"

install -Dm755 "${ROOT_DIR}/target/release/corpeti-cast" "${STAGE}/usr/bin/corpeti-cast"
install -Dm755 "${ROOT_DIR}/target/release/corpeti-castd" "${STAGE}/usr/bin/corpeti-castd"
install -Dm755 "${ROOT_DIR}/packaging/gui/corpeti-cast-gui.py" "${STAGE}/usr/bin/corpeti-cast-gui"

install -Dm644 "${ROOT_DIR}/packaging/corpeti-cast.desktop" "${STAGE}/usr/share/applications/corpeti-cast.desktop"
install -Dm644 "${ROOT_DIR}/packaging/corpeti-cast.svg" "${STAGE}/usr/share/icons/hicolor/scalable/apps/corpeti-cast.svg"
install -Dm644 "${ROOT_DIR}/packaging/corpeti-castd.system.service" "${STAGE}/usr/lib/systemd/user/corpeti-castd.service"

install -Dm644 "${ROOT_DIR}/packaging/gnome-extension/corpeti-cast@corpeti.dev/metadata.json" \
    "${STAGE}/usr/share/gnome-shell/extensions/corpeti-cast@corpeti.dev/metadata.json"
install -Dm644 "${ROOT_DIR}/packaging/gnome-extension/corpeti-cast@corpeti.dev/extension.js" \
    "${STAGE}/usr/share/gnome-shell/extensions/corpeti-cast@corpeti.dev/extension.js"
install -Dm644 "${ROOT_DIR}/packaging/gnome-extension/corpeti-cast@corpeti.dev/stylesheet.css" \
    "${STAGE}/usr/share/gnome-shell/extensions/corpeti-cast@corpeti.dev/stylesheet.css"

install -Dm644 "${ROOT_DIR}/LICENSE-MIT" "${STAGE}/usr/share/doc/corpeti-cast/LICENSE-MIT"
install -Dm644 "${ROOT_DIR}/LICENSE-APACHE" "${STAGE}/usr/share/doc/corpeti-cast/LICENSE-APACHE"

mkdir -p "${STAGE}/DEBIAN"
cat > "${STAGE}/DEBIAN/control" <<EOF
Package: corpeti-cast
Version: ${VERSION}
Section: video
Priority: optional
Architecture: ${ARCH}
Maintainer: Corpeti Cast Contributors <dev@corpeti.dev>
Depends: gstreamer1.0-plugins-base, gstreamer1.0-plugins-good, gstreamer1.0-plugins-bad, gstreamer1.0-pipewire, pulseaudio-utils, libgtk-4-1, libadwaita-1-0, python3-gi, gir1.2-gtk-4.0, gir1.2-adw-1
Recommends: gnome-shell, ffmpeg
Homepage: https://github.com/joan-mp/corpeti-cast
Description: Ultra-low-latency Miracast wireless display caster for Linux
 AirPlay-grade Miracast (WFD R1/R2 + MS-MICE) caster built in Rust with
 zero-copy VA-API DMA-BUF encoding, native GNOME Wayland virtual monitor,
 live Extend/Mirror/Window switching, and PipeWire system volume picker audio.
EOF

cat > "${STAGE}/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database /usr/share/applications || true
fi
echo "Enable the user daemon with: systemctl --user enable --now corpeti-castd.service"
echo "On GNOME, enable Quick Settings with: gnome-extensions enable corpeti-cast@corpeti.dev"
EOF
chmod 755 "${STAGE}/DEBIAN/postinst"

DEB_PATH="${OUT_DIR}/corpeti-cast_${VERSION}_${ARCH}.deb"
dpkg-deb --build --root-owner-group "${STAGE}" "${DEB_PATH}"
echo "Created DEB: ${DEB_PATH}"
