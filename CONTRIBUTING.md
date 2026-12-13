# Contributing to Corpeti Cast

Thanks for your interest in contributing to **Corpeti Cast**!

## Ways to Help
- **Test on your TV / GPU**: Reports from Intel VA-API, NVIDIA NVENC, Wi-Fi Direct P2P (Samsung, Roku, Fire TV, wireless display dongles), and WFD-R2 H.265 sinks are especially valuable. Use the **TV / GPU Compatibility Report** issue template and include `corpeti-cast diag` + M3/M4 negotiation logs.
- **Bug reports**: Open an issue with `corpeti-cast diag` and recent daemon logs (`journalctl --user -u corpeti-castd.service -n 80 --no-pager`).
- **Pull requests**: Improvements to protocol compatibility, encoders, compositor support (KDE/Hyprland/Sway), latency, and packaging are all welcome.

## Development Workflow
```bash
# Run the full unit & loopback Miracast test suite (no TV required)
cargo test --workspace

# Build release binaries
cargo build --release --workspace

# Validate GUI, GNOME extension, and scripts
python3 -m py_compile packaging/gui/corpeti-cast-gui.py
bash -n scripts/*.sh packaging/deb/build-deb.sh packaging/rpm/build-rpm.sh
```

## License
By contributing, you agree that your contributions will be dual-licensed under **MIT OR Apache-2.0**, matching the rest of the repository.
