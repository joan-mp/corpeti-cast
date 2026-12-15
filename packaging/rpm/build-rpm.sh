#!/usr/bin/env bash
# Builds a binary .rpm from prebuilt release artifacts (for local testing & GitHub Releases).
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
VERSION="${1:-$(awk -F'"' '/^version =/{print $2; exit}' "${ROOT_DIR}/Cargo.toml")}"
OUT_DIR="${2:-${ROOT_DIR}/dist}"
ARCH="$(uname -m)"

if ! command -v rpmbuild >/dev/null 2>&1; then
    echo "ERROR: rpmbuild not installed (install rpm-build)." >&2
    exit 1
fi
if [ ! -x "${ROOT_DIR}/target/release/corpeti-cast" ] || [ ! -x "${ROOT_DIR}/target/release/corpeti-castd" ]; then
    echo "ERROR: Release binaries not found. Run 'cargo build --release' first." >&2
    exit 1
fi

TMP_TOP="$(mktemp -d)"
trap 'rm -rf "${TMP_TOP}"' EXIT
mkdir -p "${TMP_TOP}"/{BUILD,RPMS,SOURCES,SPECS,SRPMS} "${OUT_DIR}"

cat > "${TMP_TOP}/SPECS/corpeti-cast-bin.spec" <<EOF
Name:           corpeti-cast
Version:        ${VERSION}
Release:        1
Summary:        Ultra-low-latency Miracast (WFD R1/R2 + MS-MICE) wireless display caster for Linux
License:        MIT OR Apache-2.0
URL:            https://github.com/joan-mp/corpeti-cast

Requires:       gstreamer1
Requires:       gstreamer1-plugins-base
Requires:       gstreamer1-plugins-good
Requires:       gstreamer1-plugins-bad-free
Requires:       pipewire-gstreamer
Requires:       pipewire-utils
Requires:       gtk4
Requires:       libadwaita
Requires:       python3-gobject

%global debug_package %{nil}

%description
Corpeti Cast is an AirPlay-grade, ultra-low-latency Miracast wireless display
caster for Linux built in Rust with native GNOME Wayland integration.

%install
install -Dm755 "${ROOT_DIR}/target/release/corpeti-cast" %{buildroot}%{_bindir}/corpeti-cast
install -Dm755 "${ROOT_DIR}/target/release/corpeti-castd" %{buildroot}%{_bindir}/corpeti-castd
install -Dm755 "${ROOT_DIR}/packaging/gui/corpeti-cast-gui.py" %{buildroot}%{_bindir}/corpeti-cast-gui
install -Dm644 "${ROOT_DIR}/packaging/corpeti-cast.desktop" %{buildroot}%{_datadir}/applications/corpeti-cast.desktop
install -Dm644 "${ROOT_DIR}/packaging/corpeti-cast.svg" %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/corpeti-cast.svg
install -Dm644 "${ROOT_DIR}/packaging/corpeti-castd.system.service" %{buildroot}%{_prefix}/lib/systemd/user/corpeti-castd.service
install -Dm644 "${ROOT_DIR}/packaging/gnome-extension/corpeti-cast@corpeti.dev/metadata.json" %{buildroot}%{_datadir}/gnome-shell/extensions/corpeti-cast@corpeti.dev/metadata.json
install -Dm644 "${ROOT_DIR}/packaging/gnome-extension/corpeti-cast@corpeti.dev/extension.js" %{buildroot}%{_datadir}/gnome-shell/extensions/corpeti-cast@corpeti.dev/extension.js
install -Dm644 "${ROOT_DIR}/packaging/gnome-extension/corpeti-cast@corpeti.dev/stylesheet.css" %{buildroot}%{_datadir}/gnome-shell/extensions/corpeti-cast@corpeti.dev/stylesheet.css
install -Dm644 "${ROOT_DIR}/LICENSE-MIT" %{buildroot}%{_datadir}/licenses/corpeti-cast/LICENSE-MIT
install -Dm644 "${ROOT_DIR}/LICENSE-APACHE" %{buildroot}%{_datadir}/licenses/corpeti-cast/LICENSE-APACHE

%files
%{_bindir}/corpeti-cast
%{_bindir}/corpeti-castd
%{_bindir}/corpeti-cast-gui
%{_datadir}/applications/corpeti-cast.desktop
%{_datadir}/icons/hicolor/scalable/apps/corpeti-cast.svg
%{_prefix}/lib/systemd/user/corpeti-castd.service
%{_datadir}/gnome-shell/extensions/corpeti-cast@corpeti.dev/
%{_datadir}/licenses/corpeti-cast/
EOF

rpmbuild --define "_topdir ${TMP_TOP}" -bb "${TMP_TOP}/SPECS/corpeti-cast-bin.spec"
cp "${TMP_TOP}/RPMS/${ARCH}"/*.rpm "${OUT_DIR}/"
echo "Created RPM in ${OUT_DIR}:"
ls -lh "${OUT_DIR}"/*.rpm
