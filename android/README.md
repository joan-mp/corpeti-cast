# Corpeti Cast for Android (Experimental)

> **Warning — Experimental / Currently Rough**: Unlike the Linux caster (which is solid and daily-usable), the Android APK is currently an **early proof-of-concept with major known issues**:
> - Video playback on LG webOS TVs suffers from repeated M13 IDR resets and heavy visual artifacts (observed on Google Pixel 10 Pro / `c2.google.avc.encoder`, even though captures to `corpeti-cast sink` look clean).
> - Disconnecting from Android can leave LG webOS's MS-MICE port `7250` refusing connections until the TV is cold-rebooted.
>
> Contributions and packet captures from other Android devices/TVs are very welcome!

Miracast over Infrastructure (MS-MICE + WFD R1/R2) screen mirroring app for Android 10+, sharing the Rust streaming core (`corpeti-core`, `corpeti-wfd`, `corpeti-mux`) with Corpeti Cast for Linux.

## Architecture
- **Rust core (`crates/corpeti-android-ffi`)**: MS-MICE LAN signaling (TCP 7250), WFD RTSP M1–M16 + MS-WFDPE low-latency request, H.264 SPS `DPB=1` / `max_num_reorder_frames=0` patching, pure-Rust MPEG-TS muxer, 0 ms WFD LPCM 48 kHz audio, and microsecond RTP/UDP pacer with DSCP AF41 QoS.
- **Android capture (`android/`)**: `MediaProjection` + `VirtualDisplay` rendering directly into hardware `MediaCodec.createInputSurface()` (zero-copy GPU-to-encoder), `DirectByteBuffer` JNI handoff, `AudioPlaybackCapture` (Android 10+), and dual `NsdManager` + Rust mDNS TV discovery.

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
