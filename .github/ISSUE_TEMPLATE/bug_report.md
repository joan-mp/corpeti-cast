---
name: Bug Report
about: Report a bug, crash, latency issue, or display/audio glitch
title: "[Bug] "
labels: bug
---

### Summary
Describe what happened and what you expected to happen.

### System Diagnostics
Paste the output of `corpeti-cast diag`:
```text
(paste output here)
```

### Environment
- **Distro & version**: (e.g., Fedora 45, Ubuntu 25.04, Arch)
- **Desktop / Compositor**: (e.g., GNOME 51 Wayland, KDE Plasma 6, Hyprland)
- **GPU**: (e.g., AMD Radeon 880M, Intel Arc/Iris Xe, NVIDIA RTX ...)
- **TV / Receiver model**: (e.g., LG OLED65GX6LA, Samsung QN90, Roku, Fire TV)
- **Connection type**: MS-MICE (LAN/Wi-Fi) / Wi-Fi Direct P2P / Direct IP
- **Display mode**: Extend / Mirror / Window

### Daemon Logs
Attach relevant logs from `journalctl --user -u corpeti-castd.service -n 80 --no-pager`:
```text
(paste logs here)
```
