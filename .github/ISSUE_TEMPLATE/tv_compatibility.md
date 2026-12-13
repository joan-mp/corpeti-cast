---
name: TV / GPU Compatibility Report
about: Share test results for a TV, dongle, NVIDIA/Intel GPU, Wi-Fi Direct P2P, or H.265 sink
title: "[Compat] <TV Model> / <GPU>"
labels: compatibility
---

### Hardware Tested
- **TV / Receiver model & firmware**:
- **Connection transport**: MS-MICE (LAN) / Wi-Fi Direct P2P
- **GPU & encoder used**: (AMD VA-API / Intel VA-API / NVIDIA NVENC / x264)
- **Desktop environment**: (GNOME Wayland / KDE / Hyprland / Sway)

### Test Results
- [ ] Discovery (`corpeti-cast scan`)
- [ ] RTSP M1–M7 handshake & video playback
- [ ] Extend mode (virtual monitor)
- [ ] Mirror mode
- [ ] Single Window mode
- [ ] Live Extend ↔ Mirror switching
- [ ] Audio routing (System volume picker)
- [ ] H.265 / WFD-R2 (if supported by TV)

### `corpeti-cast diag` Output
```text
(paste output here)
```

### M3/M4 RTSP Negotiation Logs
Run `journalctl --user -u corpeti-castd.service -n 60 --no-pager | grep -E "wfd_|M3|M4|Milestone|Negotiated"` and paste below (this helps add exact capability support for your TV):
```text
(paste logs here)
```
