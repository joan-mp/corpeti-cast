Name:           corpeti-cast
Version:        0.5.6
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
# Lists the tracks of a file and fixes audio/subtitles for TVs before playing it
Recommends:     /usr/bin/ffmpeg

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
install -Dm644 packaging/gnome-extension/corpeti-cast@corpeti.dev/stylesheet.css \
    %{buildroot}%{_datadir}/gnome-shell/extensions/corpeti-cast@corpeti.dev/stylesheet.css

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
* Tue Dec 22 2026 Corpeti Cast Contributors <dev@corpeti.dev> - 0.5.6-1
- Fix screen casting over Wi-Fi Direct: use the address the TV assigns, search long enough to find it, and find it again when connecting
- App: open with an empty TV list and scan again

* Tue Dec 22 2026 Corpeti Cast Contributors <dev@corpeti.dev> - 0.5.5-1
- Play media on TVs that answer Play only after loading the video (LG webOS)

* Wed Dec 16 2026 Corpeti Cast Contributors <dev@corpeti.dev> - 0.5.4-1
- Android: run the hardware encoder at its reported top rate and in its vendor low-latency mode (Snapdragon 8 Gen 2: encode 22 -> 9.5 ms per frame)

* Wed Dec 16 2026 Corpeti Cast Contributors <dev@corpeti.dev> - 0.5.3-1
- Keep the cast alive when switching from Mirror to Extend loses the old capture early
- Release: Android APK built, signed and attached to the GitHub release

* Tue Dec 15 2026 Corpeti Cast Contributors <dev@corpeti.dev> - 0.5.2-1
- Boost a Chromecast stream another app is casting (3Cat, live TV...) to its best HLS quality, including custom receivers such as Bitmovin; CLI, GUI and Android, shown only when a stream can be boosted

* Tue Dec 15 2026 Corpeti Cast Contributors <dev@corpeti.dev> - 0.5.1-1
- CI: cache Gradle dependencies and mirror Maven Central via Google Cloud Storage to prevent HTTP 429 failures on GitHub Actions runners

* Tue Dec 15 2026 Corpeti Cast Contributors <dev@corpeti.dev> - 0.5.0-1
- Full Chromecast support (Default Media Receiver file playback + ultra-low-latency Cast Streaming screen & Opus audio casting on Linux and Android)
- Native 2-step symbolic mode picker (Extend / Mirror / Single App) in both GNOME Quick Settings and the GTK4 GUI
- Native GNOME live-thumbnail Single-App window picker via Mutter RecordWindow (picks window before connecting to TV)
- Android 15/16 16 KB ELF page alignment and unified 20 ms / 18 Mbps defaults
- Fix stretch mode (Keep Aspect Ratio off) by enforcing square pixel-aspect-ratio=1/1, and fix dismissing persistent GUI error banners

* Tue Dec 15 2026 Corpeti Cast Contributors <dev@corpeti.dev> - 0.4.0-1
- Play videos, music and photos on TVs and speakers (DLNA/UPnP) from the app, Files, the GNOME tile, the CLI and Android
- External subtitle files are sent along; the tracks inside a file are listed and chosen with the TV remote
- With ffmpeg: choose the audio track, convert audio the TV cannot play to AAC, or put subtitles inside the video
- Recommends ffmpeg

* Tue Dec 15 2026 Corpeti Cast Contributors <dev@corpeti.dev> - 0.3.1-1
- Android: a slow anchor frame (e.g. the first IDR) no longer delays every later video frame by up to 50 ms; PTS snapped to whole frame periods

* Mon Dec 14 2026 Corpeti Cast Contributors <dev@corpeti.dev> - 0.3.0-1
- Lower glass-to-glass latency (LG GX: Mirror 90-110 -> 75-90 ms, Extend 120-140 -> 85-100 ms)
- Bounded video PES_packet_length so receivers' demuxers release each frame immediately
- Arrival-time frame limiter replaces videorate (no one-frame hold); PTS snapped to whole frame periods
- Extend virtual monitor runs at the primary panel's refresh rate (CORPETI_VIRTUAL_HZ overrides)
- cap->send latency in the stats line; CORPETI_* A/B knobs documented in docs/LATENCY_TESTING.md

* Mon Dec 14 2026 Corpeti Cast Contributors <dev@corpeti.dev> - 0.2.1-1
- Fixed Android Broadcom bcmdhd Wi-Fi tx_bad drops (removed WIFI_MODE_FULL_LOW_LATENCY, AC_BE QoS, 8-packet A-MPDU RTP batching)
- Fixed official MS-MICE §2.2.7 TLV IDs and M5->M8 + STOP_PROJECTION teardown settle for instant LG TV reconnect
- Added OpenGL ES 2.0 / EGL14 Constant-Frame-Rate 60 Hz GPU pacer, H.264 SPS VUI timing_info injection, strict ISO 13818-1 PCR cadence, and Android Quick Settings tile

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
