# Corpeti Cast

[![CI](https://github.com/joan-mp/corpeti-cast/actions/workflows/ci.yml/badge.svg)](https://github.com/joan-mp/corpeti-cast/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/joan-mp/corpeti-cast)](https://github.com/joan-mp/corpeti-cast/releases)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)

**AirPlay-grade, ultra-low-latency Miracast (WFD R1/R2 + MS-MICE) wireless display caster for Linux and Android, built on a shared pure-Rust WFD/MPEG-TS/RTP core with native GNOME integration.**

Designed to turn a Miracast TV into a genuinely usable wireless secondary monitor — with hardware zero-copy DMA-BUF encoding, a bespoke pure-Rust MPEG-TS/RTP pipeline, native GNOME Display Settings integration, and native PipeWire system volume picker audio.

See [docs/PERFORMANCE_STUDY.md](docs/PERFORMANCE_STUDY.md) for the bottleneck study and empirical benchmarks.

---

## Key Features

- **Ultra-Low-Latency Hardware Video Pipeline**:
  - Dynamic in-process AMD/Intel VA-API (`vah264enc` High Profile L4.2 & WFD-R2 `vah265enc` H.265/HEVC), NVIDIA NVENC, and x264 fallback — no C `-devel` headers required to build.
  - Pure-Rust WFD MPEG-TS muxer (`corpeti-mux`, ~13 µs median mux time) eliminating GStreamer `mpegtsmux`'s 50–150 ms collectpads holdback.
  - Pure-Rust H.264 SPS VUI patch (`max_dec_frame_buffering = 1`) and 20 ms default video playout delay (`6–500 ms` configurable) plus MS-WFDPE low-latency sink signaling.
  - Microsecond-paced 7-TS-packet (1316-byte) RTP/UDP bursts marked with `IP_TOS = 0x88` (DSCP AF41 / Wi-Fi WMM Video priority).
- **Native Display Modes & Zero-Disconnect Live Switching**:
  - **Extend**: Creates a real virtual monitor via `org.gnome.Mutter.ScreenCast.RecordVirtual` + `DisplayConfig` that appears directly in **GNOME Settings → Displays** (preserving your laptop's fractional HiDPI scale and Dash to Panel layout).
  - **Mirror**: Zero-copy physical monitor capture, preserving aspect ratio with black bars by default (optional Stretch toggle in Advanced Settings).
  - **Window**: Private single-window capture via XDG Desktop Portal with accurate HiDPI cursor rendering and aspect-ratio preservation.
  - **Live Mode Switching**: Switch between **Extend ↔ Mirror ↔ Window** mid-cast from the GUI, GNOME Quick Settings, or CLI (`corpeti-cast mode ...`) without disconnecting the TV.
- **Native System Volume Picker Audio**:
  - Registers your casted TV directly in PipeWire as a selectable output device (with TV name, display icon, and system volume slider control).
  - Switch between laptop speakers/headphones and the TV directly from the **GNOME top-right volume picker** — zero competing in-app audio toggles.
  - Streams uncompressed **48 kHz 16-bit LPCM (0 ms codec latency)** or **AAC-LC**, and automatically restores your speakers on disconnect.
- **Play Files on the TV (DLNA/UPnP & Chromecast)**:
  - Send a video, song or photo to any DLNA/UPnP media player or Chromecast / Google TV / Nest speaker. The TV plays the file itself at full quality instead of mirroring the screen, and its remote works.
  - Subtitle files next to the video (`Movie.srt`, `Movie.en.srt`, `.vtt`, `.ass`) are sent along (`.srt` files are automatically converted to WebVTT in-memory for Chromecast). Audio and subtitle tracks inside the file are chosen with the TV remote.
  - With `ffmpeg` installed you can also, per file: choose which audio track the TV plays, convert audio the TV can't decode (e.g. DTS, TrueHD) to AAC, or put the subtitles inside the video for TVs that ignore subtitle files. The video is copied, never re-encoded.
  - From the app ("Play a File"), the Files "Open With" menu, the GNOME Quick Settings tile, the CLI, and the Android app (share a video to it).
- **Chromecast / Google TV Support (CastV2 + Cast Streaming)**:
  - Native pure-Rust CastV2 discovery (`_googlecast._tcp`), TLS/Protobuf control channel, Default Media Receiver (`CC1AD845`) file casting with CORS & SRT→WebVTT subtitles, and ultra-low-latency **Cast Streaming (`0F5096E8`)** live screen & Opus audio casting (Extend / Mirror / Window with live mode switching).
- **Native GNOME Desktop Integration**:
  - Clean **GTK4 + libadwaita** desktop app (`corpeti-cast-gui`) with standard GNOME window controls, rounded corners, and main-screen mode switcher.
  - Minimal **GNOME Shell Quick Settings** menu tile (device list, Extend/Mirror/Window live toggle, Settings, Disconnect).
  - Background `corpeti-castd` systemd user daemon shared cleanly across the GUI, Quick Settings widget, and CLI.

---

## Platform & Hardware Compatibility

| Component | Status | Notes |
| --- | --- | --- |
| **GNOME Wayland (45–52) + PipeWire** | **Tier 1 (Verified)** | Full native Mutter virtual monitor, Quick Settings widget, GTK4/libadwaita GUI |
| **KDE Plasma / Hyprland / Sway** | **Tier 2 (Portal)** | Mirror & Window via XDG Desktop Portal; Extend requires Portal virtual output (`types=4`) |
| **AMD GPU (VA-API `vah264enc`)** | **Verified** | Zero-copy DMA-BUF 1080p60 tested on Radeon 880M (VCN 4.0) |
| **Intel GPU (VA-API `vah264enc`)** | **Expected to work** | Uses the same GStreamer VA-API DMA-BUF path — community reports welcome! |
| **Android 10+ (APK)** | **Tier 1 (Verified)** | Native Jetpack Compose + shared Rust JNI core (`android/`); GPU EGL CFR 60 Hz pacer, 8-packet A-MPDU `AC_BE` transport, Quick Settings tile, instant TV recall & clean reconnect. Verified 1080p60 (40 ms / 24 Mbps, 0 `tx_bad`, 0 M13) on Pixel 10 Pro → LG OLED65GX6LA |
| **NVIDIA GPU (`nvh264enc`)** | **Experimental** | Pipeline implemented, untested on real NVIDIA hardware — testers welcome! |
| **LG webOS over LAN (MS-MICE)** | **Verified** | Tested on LG OLED65GX6LA (`1080p60` & `720p60` LPCM) |
| **Chromecast / Google TV / Nest** | **Experimental** | CastV2 media casting (`CC1AD845`) + Cast Streaming (`0F5096E8` H.264/Opus UDP/RTP) implemented — real-device reports welcome! |
| **Wi-Fi Direct P2P (Samsung / Roku / Fire TV / Dongles)** | **Experimental** | NetworkManager P2P + WFD IE implemented, needs real-device testing |
| **H.265 / HEVC (WFD-R2)** | **Experimental** | Implemented with automatic fallback to H.264 High Profile on WFD-R1 TVs |

Tested on a different TV or GPU? Please share your `corpeti-cast diag` and M3/M4 negotiation logs using the **TV / GPU Compatibility Report** issue template!

---

## Prerequisites

You need a Rust toolchain (`cargo` via [rustup.rs](https://rustup.rs)) plus standard PipeWire, GStreamer, and GTK4/libadwaita runtime packages:

### Fedora (41–45+)
```bash
sudo dnf install gstreamer1 gstreamer1-plugins-base gstreamer1-plugins-good \
  gstreamer1-plugins-bad-free pipewire-gstreamer pipewire-utils \
  gtk4 libadwaita python3-gobject
```

### Ubuntu / Debian (24.04+)
```bash
sudo apt install gstreamer1.0-tools gstreamer1.0-plugins-base \
  gstreamer1.0-plugins-good gstreamer1.0-plugins-bad gstreamer1.0-pipewire \
  pulseaudio-utils libgtk-4-1 libadwaita-1-0 python3-gi gir1.2-gtk-4.0 gir1.2-adw-1
```

### Arch Linux
```bash
sudo pacman -S gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad \
  gst-plugin-pipewire libpulse gtk4 libadwaita python-gobject
```

Optional: **ffmpeg** (Fedora `ffmpeg-free`, Ubuntu/Debian/Arch `ffmpeg`) lists the tracks inside a file and fixes its audio or subtitles for TVs before playing it.

---

## Firewall Configuration

Miracast receivers connect **inbound** to your PC on **TCP port 7236** (WFD RTSP), and LAN discovery uses **UDP 5353** (mDNS).

- **Fedora Workstation** allows `1025-65535/tcp` by default, so no firewall change is usually needed.
- On stricter `firewalld` zones (`public`, `home`, etc.):
  ```bash
  sudo firewall-cmd --add-port=7236/tcp --permanent
  sudo firewall-cmd --add-service=mdns --permanent
  sudo firewall-cmd --reload
  ```
- On Ubuntu/Debian with `ufw`:
  ```bash
  sudo ufw allow 7236/tcp
  sudo ufw allow 5353/udp
  ```

Playing files on the TV also needs **inbound TCP 7280** (the TV downloads the file from your PC):

```bash
sudo firewall-cmd --add-port=7280/tcp --permanent && sudo firewall-cmd --reload   # firewalld
sudo ufw allow 7280/tcp                                                           # ufw
```

Run `corpeti-cast diag` after installing to verify GPU encoding, PipeWire, Mutter/Portal, and firewall readiness automatically.

---

## Install & Uninstall

### Option A: Prebuilt Packages (GitHub Releases — No Rust Required)
Download the latest release from **GitHub Releases**:
- **Fedora / RHEL (`.rpm`)**: `sudo dnf install ./corpeti-cast-*.rpm && systemctl --user enable --now corpeti-castd.service`
- **Ubuntu / Debian (`.deb`)**: `sudo apt install ./corpeti-cast_*.deb && systemctl --user enable --now corpeti-castd.service`
- **Universal Linux tarball (`.tar.gz`)**: extract and run `./install.sh`
- **Arch Linux (AUR)**: build directly with [packaging/arch/PKGBUILD](packaging/arch/PKGBUILD) (`makepkg -si`)
- **Fedora COPR / RPM source build**: spec file ready at [packaging/rpm/corpeti-cast.spec](packaging/rpm/corpeti-cast.spec)
- **GNOME Shell Extension bundle**: install `corpeti-cast@corpeti.dev.shell-extension.zip` (or build locally via `./scripts/package-gnome-extension.sh`) and enable with `gnome-extensions enable corpeti-cast@corpeti.dev`

### Option B: Build & Install From Source
Stop any active cast before reinstalling.

```bash
./scripts/install.sh
```

This builds `corpeti-cast` and `corpeti-castd`, installs them along with the native GTK4/libadwaita `corpeti-cast-gui` to `~/.local/bin`, sets up the desktop entry, icon, `corpeti-castd` systemd user service, and (on GNOME) the Quick Settings extension.

> On GNOME Wayland, log out and back in once after first install so GNOME Shell loads the Quick Settings extension.

To uninstall cleanly (source/tarball install):
```bash
./scripts/uninstall.sh
```

---

## Usage

### GUI & Quick Settings
- Open **Corpeti Cast** from your application launcher (or `corpeti-cast-gui`), or use the top-right **Screen Cast** tile in GNOME Quick Settings.
- Pick a display, choose **Extend / Mirror / Window** (can be switched live mid-cast with zero disconnect), and click **Connect**.
- Switch audio output between native speakers and your TV directly in the **system volume picker**.

### CLI Examples
```bash
# Check GPU zero-copy VA-API, Mutter/Portal, PipeWire, Wi-Fi P2P, and firewall readiness
corpeti-cast diag

# Scan for Miracast displays (LAN MS-MICE + Wi-Fi Direct P2P)
corpeti-cast scan

# Cast as a 1080p60 extended virtual monitor
corpeti-cast cast "Living Room TV" --mode extend --width 1920 --height 1080 --fps 60

# Cast in Mirror mode (keeps aspect ratio with black bars by default; pass --stretch to fill)
corpeti-cast cast "Living Room TV" --mode mirror

# Cast a single private window
corpeti-cast cast "Living Room TV" --mode window

# Switch Extend <-> Mirror <-> Window LIVE without disconnecting!
corpeti-cast mode mirror
corpeti-cast mode extend
corpeti-cast mode window

# Freeze current frame or blank TV screen without disconnecting
corpeti-cast freeze on && corpeti-cast freeze off
corpeti-cast blank on  && corpeti-cast blank off

# Live telemetry & clean disconnect
corpeti-cast status --watch
corpeti-cast stop
```

### Playing Files on the TV

```bash
# TVs and speakers that can play files (DLNA/UPnP media players)
corpeti-cast renderers

# Play a file (with only one capable player it is picked automatically)
corpeti-cast play Movie.mkv --to "LG"

# What is inside: audio tracks, subtitles, and subtitle files next to it
corpeti-cast media info Movie.mkv

# Choose a subtitle file, or send none
corpeti-cast play Movie.mkv --subtitle Movie.es.srt
corpeti-cast play Movie.mkv --no-subtitles

# Needs ffmpeg: play audio track 2, converted to AAC, with the subtitles inside the video
corpeti-cast play Movie.mkv --audio 2 --convert-audio --embed-subtitles

# Control it
corpeti-cast media pause | resume | stop | status
corpeti-cast media seek 1:02:30
corpeti-cast media volume 25
```

With `--audio`, `--convert-audio` or `--embed-subtitles`, ffmpeg first writes a fixed copy to
`~/.cache/corpeti-cast/prepared/` (`media status` shows the progress). Only the audio is re-encoded, so
this takes seconds to a few minutes depending on the file size and disk speed. The copy is deleted as
soon as it is opened and its space is freed when playback stops.

### Tuning Latency
The local encode/mux/pace path is a few milliseconds; most remaining delay is TV-side buffering:
- `--playout-ms <6–500>` (default `20`): how far video PTS leads PCR. Lower = less TV buffering; increase (e.g. `40`–`60`) on congested 2.4 GHz Wi-Fi if you see stutter.
- `--sink-latency low|normal|high|off` (default `low`): requests MS-WFDPE low-latency receiver buffering on compatible MS-MICE sinks.
- Enable **Game Mode** on your TV's Screen Share input if available for the lowest glass-to-glass latency.

For GUI/Quick Settings casts, you can override defaults on the daemon:
```bash
systemctl --user set-environment CORPETI_PLAYOUT_MS=40 CORPETI_SINK_LATENCY=low
systemctl --user restart corpeti-castd
```

Each one-second log line reports `cap->send=avg/max`: the time from PipeWire handing over a captured frame to its last RTP packet leaving the laptop. Add the compositor's own render-to-capture time (up to one frame) and the rest of a glass-to-glass measurement is network and TV. See [docs/LATENCY_TESTING.md](docs/LATENCY_TESTING.md) for the TV A/B experiments (`CORPETI_AUDIO=off`, `CORPETI_AUDIO_LEAD_MS`, `CORPETI_VIRTUAL_HZ`, …).

### Local Sink Simulator & Benchmark
Test end-to-end without a physical TV:
```bash
# Full 1080p60 throughput, latency, PSNR/SSIM & M13 IDR benchmark suite
corpeti-cast bench --duration 5

# Or run the built-in Miracast sink simulator and cast to localhost:7250
corpeti-cast sink --bind 127.0.0.1 --mice-port 7250 --rtp-port 19000
corpeti-cast cast 127.0.0.1:7250 --standalone --synthetic
```

---

## Workspace Structure

```text
corpeti-cast/
├── crates/
│   ├── corpeti-core/     # Shared config, device/protocol traits, telemetry & IPC types
│   ├── corpeti-mux/      # Pure-Rust WFD MPEG-TS muxer/demuxer, H.264 SPS/AUD normalizer, RTP pacer
│   ├── corpeti-wfd/      # WFD RTSP 1.0 (M1–M16), MS-MICE signaling, Wi-Fi P2P NM D-Bus
│   ├── corpeti-chromecast/ # Pure-Rust CastV2 TLS/Protobuf, Default Media Receiver (CC1AD845) & Cast Streaming (0F5096E8)
│   ├── corpeti-media/    # Dynamic VA-API/HEVC encoder, Mutter/Portal capture, PipeWire audio, Dash to Panel sync
│   ├── corpeti-sink/     # Built-in Miracast Sink simulator & autonomous benchmark suite
│   ├── corpeti-dlna/     # Unified media file casting (DLNA/UPnP + Chromecast) and range/CORS file server
│   ├── corpeti-daemon/      # `corpeti-castd` background daemon & Unix socket JSON-RPC server
│   ├── corpeti-cli/         # `corpeti-cast` CLI
│   └── corpeti-android-ffi/ # Android JNI bridge (`libcorpeti_android.so`)
├── android/                 # Android 10+ Jetpack Compose APK (see android/README.md)
├── packaging/
│   ├── gui/corpeti-cast-gui.py                  # Native GTK4 + libadwaita desktop GUI
│   ├── gnome-extension/corpeti-cast@corpeti.dev/ # GNOME Shell Quick Settings tile (EGO-ready)
│   ├── rpm/                                     # Fedora COPR spec & binary .rpm builder
│   ├── deb/                                     # Debian/Ubuntu .deb builder
│   ├── arch/PKGBUILD                            # Arch AUR corpeti-cast-git PKGBUILD
│   ├── corpeti-castd.service
│   ├── corpeti-castd.system.service
│   ├── corpeti-cast.desktop
│   └── corpeti-cast.svg
├── scripts/
│   ├── install.sh
│   ├── install-prebuilt.sh
│   ├── uninstall.sh
│   └── package-gnome-extension.sh
├── .github/
│   ├── workflows/                               # CI (test/package) & tag-triggered Release workflows
│   └── ISSUE_TEMPLATE/                          # Bug report & TV/GPU compatibility templates
├── docs/
│   ├── PERFORMANCE_STUDY.md
│   └── Corpeti-Cast-LG-Fix-Plan.md
├── LICENSE-MIT
└── LICENSE-APACHE
```

## License

Dual-licensed under either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
