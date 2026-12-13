# Corpeti Cast for Android

Ultra-low-latency Miracast over Infrastructure (MS-MICE + WFD R1/R2) screen & audio mirroring for Android 10+, sharing the pure-Rust streaming core (`corpeti-core`, `corpeti-wfd`, `corpeti-mux`) with Corpeti Cast for Linux.

## Architecture
- **Rust core (`crates/corpeti-android-ffi`, `corpeti-wfd`, `corpeti-mux`)**:
  - Official `[MS-MICE]` §2.2.7 LAN signaling (TCP 7250) + full WFD RTSP M1–M16 handshake & sub-50 ms `M5 -> M8` teardown.
  - Bit-level H.264 SPS rewriter (`DPB=1`, `max_num_reorder_frames=0`, VUI `timing_info` injection) and ISO 13818-1 MPEG-TS muxer (`<= 25 ms` PCR, profile-matched PMT with version tracking).
  - 0 ms WFD LPCM 48 kHz stereo (or hardware AAC-LC) audio interleaved cleanly with video.
  - 8-packet A-MPDU batched `AC_BE` RTP/UDP pacer tuned for mobile 802.11ax/be Block-Ack reliability (`0.00` hardware `tx_bad` drops verified on Google Pixel 10 Pro -> LG OLED65GX6LA at 1080p60 24 Mbps / 40 ms).
- **Android capture & UX (`android/`)**:
  - Zero-copy OpenGL ES 2.0 / EGL14 Constant-Frame-Rate GPU pacer (`EglSurfacePacer`) bridging 1–120 Hz LTPO `VirtualDisplay` to hardware `MediaCodec.createInputSurface()` at locked 60.00 / 30.00 Hz CFR.
  - `DirectByteBuffer` JNI handoff, `AudioPlaybackCapture` (Android 10+), instant cold-start saved TV recall + live `NsdManager`/Rust mDNS discovery, and an Android Quick Settings tile (`CorpetiCastTileService`).

## Build from source
```bash
# 1. Cross-compile Rust JNI libraries into android/app/src/main/jniLibs/
./scripts/build-android-rust.sh arm64-v8a x86_64

# 2. Build Debug & Release APKs
cd android
./gradlew assembleDebug assembleRelease
```

The built APKs are written to:
- `android/app/build/outputs/apk/release/app-release.apk`
- `android/app/build/outputs/apk/debug/app-debug.apk`
