# Corpeti Cast

**Apple-AirPlay-grade, ultra-low-latency universal Miracast (WFD R1/R2 + MS-MICE) & Presentation caster for Linux, built in Rust.**

> **6.09 ms** source-to-wire 1080p60 pipeline latency · **13 µs** pure-Rust WFD MPEG-TS muxer · **0.9994 SSIM** visual fidelity · **0 ms** uncompressed LPCM 48kHz audio · Native GNOME Display Settings virtual monitor · Google Slides Presenter Mode.

See [PERFORMANCE_STUDY.md](PERFORMANCE_STUDY.md) for the full bottleneck analysis and empirical benchmarks on AMD Radeon 880M (Fedora 45).

---

## Key Features

- **Hardware Zero-Copy Video Pipeline**: Dynamic in-process AMD/Intel VA-API (`vah264enc` High Profile L4.2 & WFD-R2 `vah265enc` H.265/HEVC), NVIDIA NVENC, and tuned x264 fallback — zero `-devel` C header packages required to compile!
- **Bespoke Zero-Latency Pure-Rust Muxer & Smooth RTP Pacer** (`corpeti-mux`):
  - Eliminates GStreamer `mpegtsmux`'s 50–150 ms collectpads holdback (**13 µs** median mux time).
  - Exact WFD Table 6-1 PID layout (`PAT=0x0000`, `PMT=0x0100`, `PCR=0x1000`, `Video=0x1011`, `Audio=0x1100`), guaranteed `AUD` + inline `SPS/PPS` on every IDR, `b-frames=0`, `ref-frames=1`.
  - Microsecond-paced 7-TS-packet (1316-byte) MTU-safe RTP datagrams marked with **`IP_TOS = 0x88` (DSCP AF41 / Wi-Fi 802.11e WMM `AC_VI` Video priority)**.
- **Universal Miracast + LAN MICE + Modular Discovery** (`corpeti-wfd`):
  - **Wi-Fi Direct (P2P)** via NetworkManager D-Bus with WFA WFD Information Elements (5 GHz preferred, PBC & PIN WPS).
  - **MS-MICE (Miracast over Infrastructure)** via mDNS (`_display._tcp.local`) + TCP 7250 binary TLV signaling — cast over existing 5GHz/6GHz Wi-Fi or Ethernet with zero Wi-Fi disconnection!
  - **Chromecast / Google TV Discovery** (`_googlecast._tcp.local`) plugged into the modular `DiscoveryProvider` trait.
- **Native System Display Integration**:
  - **Extend Mode**: Uses `org.gnome.Mutter.ScreenCast.RecordVirtual` + `DisplayConfig` to create a **real virtual monitor** detected directly in **GNOME Settings -> Displays** (with Left/Right/Above/Below placement, 1080p60/1440p60, and HiDPI scaling). Automatically falls back to XDG Desktop Portal on KDE/Hyprland/Sway. With the Dash to Panel extension enabled, the virtual monitor gets the same panel layout as your primary monitor for the duration of the cast; without it, nothing is changed.
  - **Mirror Mode**: Direct zero-copy physical monitor capture.
  - **Single Window Private Mode**: Streams ONLY a chosen application window (hiding desktop, notifications, and notes).
- **Live-Switchable PipeWire Audio Routing**:
  - Creates a named PipeWire virtual sink (`Corpeti Cast (<TV Name>)`) using uncompressed **48kHz 16-bit LPCM (0 ms latency)** or **AAC-LC**.
  - Switch live mid-cast with zero video interruption between **Route to TV**, **Keep Local Speakers**, and **App-Only TV Sink** (route individual apps in GNOME Sound Settings). Always restores your previous default audio sink on disconnect.
- **Chromecast-Like Presentation & Google Slides Mode**:
  - `corpeti-cast present <google-slides-url>` automatically opens a clean fullscreen presentation deck on the Virtual TV Monitor AND opens Speaker Notes on your laptop screen!
  - Also supports **YouTube Cinema** mode, **Freeze / Hold Slide** (edit privately while TV holds the slide!), and **Blank TV (Privacy Curtain)**!
- **AirPlay-Style GNOME Integration**:
  - Native Rust desktop GUI (`corpeti-cast-gui`), background daemon (`corpeti-castd`), CLI (`corpeti-cast`), systemd user service, `.desktop` launcher, and a **GNOME Shell Quick Settings Menu Toggle** right next to Wi-Fi/Bluetooth/Sound!

---

## Quick Start

### 1. Build & Install Desktop Integration (Recommended)

Stop casting before installing. Restarting the daemon ends any active cast.

```bash
./scripts/install.sh
```

The installer builds the release binaries, copies them to `~/.local/bin` and installs the GNOME launcher and Quick Settings tile. It enables the `corpeti-castd` user service and starts or restarts it with the new binary.

### 2. GUI
```bash
corpeti-cast-gui
```

### 3. CLI Examples
```bash
# Check GPU zero-copy VA-API, Mutter virtual monitor, PipeWire, and Wi-Fi P2P readiness
corpeti-cast diag

# Scan for Miracast P2P, LAN MS-MICE, and Chromecast displays
corpeti-cast scan

# Cast as a 720p60 silky-smooth motion extended virtual monitor (ideal on WFD-R1 TVs like LG webOS)
corpeti-cast cast "Living Room TV" --mode extend --width 1280 --height 720 --fps 60 --audio tv

# Cast as a razor-sharp 1080p30 desktop text extended monitor (or 1080p60 on bit-8 TVs)
corpeti-cast cast "Living Room TV" --mode extend --width 1920 --height 1080 --fps 30 --audio tv

# Cast in Mirror mode, keeping audio on local headphones
corpeti-cast cast "Living Room TV" --mode mirror --audio local

# Cast ONLY a single private window
corpeti-cast cast "Living Room TV" --mode window

# Switch audio routing live mid-cast (no video interruption!)
corpeti-cast audio local
corpeti-cast audio tv
corpeti-cast audio virtual

# Chromecast-style Google Slides presentation (fullscreen deck on TV + Speaker Notes on laptop!)
corpeti-cast present "https://docs.google.com/presentation/d/YOUR_SLIDE_ID/edit" --notes

# Hold current slide on TV while you edit privately on your laptop, or blank TV screen
corpeti-cast freeze on
corpeti-cast freeze off
corpeti-cast blank on
corpeti-cast blank off

# Live telemetry & clean disconnect
corpeti-cast status --watch
corpeti-cast stop
```

### Tuning TV-side latency

The sender path is a few milliseconds; most glass-to-glass delay is spent waiting at the TV. Two controls change that:

- `--playout-ms <30–500>` (default 80): how far each frame's presentation time leads the stream clock. A TV that honours timestamps adds exactly this delay. Step it down (80 → 60 → 45 → 30) and keep the lowest value with no stutter, dropped frames or audio clicks. Every timestamp still leads the clock by at least 10 ms, enough to send the largest keyframe.
- `--sink-latency low|normal|high|off` (default `low`): asks MS-MICE sinks that implement `microsoft_latency_management_capability` (MS-WFDPE §2.4.1.1) to keep their own buffering under 50 ms. The log says whether the TV accepted it.

For casts started from the GUI, set the same values on the daemon and restart it between casts. When set, these variables override the CLI flags for every cast the daemon runs. Run `systemctl --user unset-environment CORPETI_PLAYOUT_MS CORPETI_SINK_LATENCY` and restart the daemon to go back to the defaults.

```bash
systemctl --user set-environment CORPETI_PLAYOUT_MS=40 CORPETI_SINK_LATENCY=low
systemctl --user restart corpeti-castd
```

Use 720p60 rather than 1080p30 on TVs without a 1080p60 mode, and use the TV's Game picture mode if it is available for screen sharing.

### 4. Local Miracast Sink Simulator & End-to-End Benchmark
Test everything autonomously without needing a TV powered on:
```bash
# Run the full 1080p60 latency, throughput, PSNR/SSIM, ffprobe & M13 IDR benchmark suite
corpeti-cast bench --duration 5

# Or run the built-in Miracast Sink simulator in one terminal...
corpeti-cast sink --bind 127.0.0.1 --mice-port 7250 --rtp-port 19000

# ...and cast to it from another terminal (or from corpeti-cast-gui Direct IP 127.0.0.1:7250)!
corpeti-cast cast 127.0.0.1:7250 --standalone --synthetic
```

---

## Workspace Structure

```text
corpeti-cast/
├── crates/
│   ├── corpeti-core/     # Shared config, device/protocol traits, telemetry & IPC types
│   ├── corpeti-mux/      # Pure-Rust WFD MPEG-TS muxer/demuxer, H.264 normalizer, RTP microsecond pacer
│   ├── corpeti-wfd/      # WFD RTSP 1.0 (M1–M16), MS-MICE signaling, Wi-Fi P2P NM D-Bus, Chromecast mDNS
│   ├── corpeti-media/    # Dynamic libloading VA-API/HEVC encoder, Mutter/Portal virtual monitor, PipeWire audio, Slides presenter
│   ├── corpeti-sink/     # Built-in Miracast Sink simulator & autonomous latency/PSNR/SSIM benchmark suite
│   ├── corpeti-daemon/   # `corpeti-castd` background daemon & Unix socket JSON-RPC server
│   ├── corpeti-cli/      # `corpeti-cast` CLI
│   └── corpeti-gui/      # `corpeti-cast-gui` native Wayland/X11 Rust GUI (eframe/egui)
├── packaging/
│   ├── corpeti-castd.service
│   ├── corpeti-cast.desktop
│   ├── corpeti-cast.svg
│   └── gnome-extension/corpeti-cast@corpeti.dev/
├── scripts/
│   └── install.sh
└── PERFORMANCE_STUDY.md
```
