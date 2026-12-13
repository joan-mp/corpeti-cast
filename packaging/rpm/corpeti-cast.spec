Name:           corpeti-cast
Version:        0.2.0
Release:        1%{?dist}
Summary:        Ultra-low-latency Miracast (WFD R1/R2 + MS-MICE) wireless display caster for Linux

License:        MIT OR Apache-2.0
URL:            https://github.com/joan-mp/corpeti-cast
Source0:        %{name}-%{version}.tar.gz

BuildRequires:  cargo
BuildRequires:  rust >= 1.85
BuildRequires:  systemd-rpm-macros

Requires:       gstreamer1
Requires:       gstreamer1-plugins-base
Requires:       gstreamer1-plugins-good
Requires:       gstreamer1-plugins-bad-free
Requires:       pipewire-gstreamer
Requires:       pipewire-utils
Requires:       gtk4
Requires:       libadwaita
Requires:       python3-gobject
Recommends:     gnome-shell

%description
Corpeti Cast is an AirPlay-grade, ultra-low-latency Miracast (WFD R1/R2 and
MS-MICE over LAN) wireless display caster for Linux built in Rust with native
GNOME Wayland integration, zero-copy VA-API DMA-BUF encoding, live
Extend/Mirror/Window switching, and native PipeWire system volume picker audio.

%prep
%autosetup

%build
cargo build --release --locked

%install
install -Dm755 target/release/corpeti-cast %{buildroot}%{_bindir}/corpeti-cast
install -Dm755 target/release/corpeti-castd %{buildroot}%{_bindir}/corpeti-castd
install -Dm755 packaging/gui/corpeti-cast-gui.py %{buildroot}%{_bindir}/corpeti-cast-gui

install -Dm644 packaging/corpeti-cast.desktop %{buildroot}%{_datadir}/applications/corpeti-cast.desktop
install -Dm644 packaging/corpeti-cast.svg %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/corpeti-cast.svg
install -Dm644 packaging/corpeti-castd.system.service %{buildroot}%{_userunitdir}/corpeti-castd.service

install -Dm644 packaging/gnome-extension/corpeti-cast@corpeti.dev/metadata.json \
    %{buildroot}%{_datadir}/gnome-shell/extensions/corpeti-cast@corpeti.dev/metadata.json
install -Dm644 packaging/gnome-extension/corpeti-cast@corpeti.dev/extension.js \
    %{buildroot}%{_datadir}/gnome-shell/extensions/corpeti-cast@corpeti.dev/extension.js

%post
%systemd_user_post corpeti-castd.service

%preun
%systemd_user_preun corpeti-castd.service

%files
%license LICENSE-MIT LICENSE-APACHE
%doc README.md docs/PERFORMANCE_STUDY.md
%{_bindir}/corpeti-cast
%{_bindir}/corpeti-castd
%{_bindir}/corpeti-cast-gui
%{_datadir}/applications/corpeti-cast.desktop
%{_datadir}/icons/hicolor/scalable/apps/corpeti-cast.svg
%{_userunitdir}/corpeti-castd.service
%{_datadir}/gnome-shell/extensions/corpeti-cast@corpeti.dev/

%changelog
* Sun Dec 13 2026 Corpeti Cast Contributors <dev@corpeti.dev> - 0.2.0-1
- Fixed Linux PipeWire audio crackling (non-clock buffered capture + power-of-2 quantum)
- Added experimental Android 10+ APK (`android/` + `corpeti-android-ffi`)
- Completed WFD M5->M8 teardown handshake and matching MS-MICE source_id

* Sun Dec 13 2026 Corpeti Cast Contributors <dev@corpeti.dev> - 0.1.1-1
- Fix Keep Aspect Ratio pillarboxing with pixel-aspect-ratio=1/1 and pure-black GPU borders
- Add Latency Mode preset (Ultra-Low 20ms / Balanced 40ms / Smooth 80ms) in Advanced Settings
- Transparent background app logo and automatic stale icon cache cleanup in installers
- Restore zero-copy DMA-BUF for single-window mode on fractional HiDPI scaling

* Sun Dec 13 2026 Corpeti Cast Contributors <dev@corpeti.dev> - 0.1.0-1
- Initial public release with zero-copy VA-API 1080p60, live Extend/Mirror/Window
  switching, native GTK4/libadwaita GUI, GNOME Quick Settings tile, and native
  PipeWire system volume picker audio routing.
