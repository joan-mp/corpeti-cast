#!/usr/bin/env python3
"""Corpeti Cast — Native GNOME / GTK4 + libadwaita wireless display caster."""

import ipaddress
import json
import os
import shutil
import socket
import subprocess
import sys
import threading
import time

import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Adw", "1")
from gi.repository import Adw, Gdk, Gio, GLib, Gtk


APP_ID = "dev.corpeti.Cast"

RESOLUTIONS = [
    ("1080p60", 1920, 1080, 60),
    ("1080p30", 1920, 1080, 30),
    ("720p60", 1280, 720, 60),
]

AUDIO_CODECS = [
    ("LPCM 48kHz (0ms latency)", "lpcm48k"),
    ("AAC-LC 48kHz", "aac_lc48k"),
]

VIDEO_CODECS = [
    ("H.264 High Profile", "h264"),
    ("H.265 / HEVC (WFD-R2)", "hevc"),
]

LATENCY_MODES = [
    ("Ultra-Low (20 ms)", 20, "low"),
    ("Balanced (40 ms)", 40, "low"),
    ("Smooth / Weak Wi-Fi (80 ms)", 80, "normal"),
]

CUSTOM_CSS = """
.status-dot-live {
    color: #33d17a;
}
.status-dot-paused {
    color: #3584e4;
}
.status-dot-error {
    color: #e01b24;
}
.mode-segment-box togglebutton {
    min-height: 36px;
    font-weight: 600;
}
.connect-cta {
    min-height: 42px;
    font-weight: 700;
}
headerbar windowcontrols.start image.icon {
    -gtk-icon-size: 24px;
    min-width: 24px;
    min-height: 24px;
}
"""


def default_socket_path() -> str:
    runtime = os.environ.get("XDG_RUNTIME_DIR")
    if runtime:
        return os.path.join(runtime, "corpeti-castd.sock")
    return "/tmp/corpeti-castd.sock"


class DaemonClient:
    """Thread-safe newline-delimited JSON-RPC client for corpeti-castd."""

    def __init__(self, path: str | None = None):
        self.path = path or default_socket_path()

    def request(self, payload: dict, timeout: float = 15.0) -> dict | None:
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(timeout)
        try:
            sock.connect(self.path)
            raw = (json.dumps(payload) + "\n").encode("utf-8")
            sock.sendall(raw)
            buf = bytearray()
            while True:
                chunk = sock.recv(65536)
                if not chunk:
                    break
                buf.extend(chunk)
                if b"\n" in chunk:
                    break
            line = bytes(buf).split(b"\n", 1)[0].decode("utf-8", errors="replace").strip()
            return json.loads(line) if line else None
        except OSError:
            return None
        except json.JSONDecodeError:
            return None
        finally:
            try:
                sock.close()
            except OSError:
                pass

    def ensure_running(self) -> bool:
        if self.request({"cmd": "ping"}, timeout=1.5) is not None:
            return True
        try:
            subprocess.run(
                ["systemctl", "--user", "start", "corpeti-castd.service"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=3,
                check=False,
            )
            time.sleep(0.35)
        except Exception:
            pass
        return self.request({"cmd": "ping"}, timeout=2.0) is not None


class CorpetiCastWindow(Adw.ApplicationWindow):
    def __init__(self, app: Adw.Application):
        super().__init__(application=app, title="Corpeti Cast")
        self.set_default_size(440, 560)
        self.set_size_request(380, 460)

        self.daemon = DaemonClient()
        self.devices: list[dict] = []
        self.monitors: list[dict] = []
        self.selected_device_id: str | None = None
        self.state: dict = {"state": "idle"}
        self.telemetry: dict | None = None
        self.active_config: dict | None = None
        self.last_synced_daemon_mode: str | None = None
        self.daemon_error: str | None = None
        self.scanning = False
        self._poll_busy = False
        self._syncing_widgets = False
        self._last_device_signature: str = ""

        # User settings (defaults match 1080p60 ultra-low-latency)
        self.display_mode = "extend"  # extend | mirror | present_window
        self.resolution_idx = 0  # 1080p60
        self.mirror_connector: str | None = None
        self.preserve_aspect_ratio = True
        self.audio_codec_idx = 0  # lpcm48k
        self.video_codec_idx = 0  # h264
        self.latency_mode_idx = 0  # Ultra-Low (20 ms)
        self.bitrate_kbps = 18000
        self.wps_pin = ""

        self._build_ui()
        self._bootstrap_async()
        self._poll_source_id = GLib.timeout_add(500, self._schedule_poll)
        self.connect("close-request", self._on_close_request)

    def _on_close_request(self, _win) -> bool:
        if self._poll_source_id:
            GLib.source_remove(self._poll_source_id)
            self._poll_source_id = 0
        return False

    def _build_ui(self) -> None:
        self.nav_view = Adw.NavigationView()
        self.set_content(self.nav_view)

        self.main_page = self._build_main_page()
        self.adv_page = self._build_advanced_page()
        self.nav_view.add(self.main_page)

    def _build_main_page(self) -> Adw.NavigationPage:
        toolbar = Adw.ToolbarView()
        header = Adw.HeaderBar()
        header.set_title_widget(Adw.WindowTitle(title="Corpeti Cast"))

        # Left: Refresh / Scan button
        self.refresh_btn = Gtk.Button(icon_name="view-refresh-symbolic")
        self.refresh_btn.set_tooltip_text("Scan for displays")
        self.refresh_btn.connect("clicked", lambda _b: self._trigger_scan())
        header.pack_start(self.refresh_btn)

        # Right (before native GNOME minimize/maximize/close controls): Advanced Settings
        adv_btn = Gtk.Button(icon_name="emblem-system-symbolic")
        adv_btn.set_tooltip_text("Advanced Settings")
        adv_btn.connect("clicked", lambda _b: self.nav_view.push(self.adv_page))
        header.pack_end(adv_btn)

        toolbar.add_top_bar(header)

        scroll = Gtk.ScrolledWindow()
        scroll.set_policy(Gtk.PolicyType.NEVER, Gtk.PolicyType.AUTOMATIC)
        scroll.set_vexpand(True)

        clamp = Adw.Clamp(maximum_size=460, tightening_threshold=360)
        box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=16)
        box.set_margin_top(16)
        box.set_margin_bottom(18)
        box.set_margin_start(16)
        box.set_margin_end(16)
        clamp.set_child(box)
        scroll.set_child(clamp)

        # 1. Notice / Error Banner (hidden unless needed)
        self.error_box = Gtk.ListBox()
        self.error_box.add_css_class("boxed-list")
        self.error_box.set_selection_mode(Gtk.SelectionMode.NONE)
        self.error_row = Adw.ActionRow(title="Connection Failed")
        err_icon = Gtk.Image.new_from_icon_name("dialog-error-symbolic")
        err_icon.add_css_class("status-dot-error")
        self.error_row.add_prefix(err_icon)
        dismiss_btn = Gtk.Button(icon_name="window-close-symbolic")
        dismiss_btn.add_css_class("flat")
        dismiss_btn.set_valign(Gtk.Align.CENTER)
        dismiss_btn.connect("clicked", lambda _b: self._clear_error())
        self.error_row.add_suffix(dismiss_btn)
        self.error_box.append(self.error_row)
        self.error_box.set_visible(False)
        box.append(self.error_box)

        # 2. Active Session Card (hidden when Idle)
        self.session_box = Gtk.ListBox()
        self.session_box.add_css_class("boxed-list")
        self.session_box.set_selection_mode(Gtk.SelectionMode.NONE)
        self.session_row = Adw.ActionRow()
        self.session_spinner = Adw.Spinner()
        self.session_spinner.set_visible(False)
        self.session_row.add_prefix(self.session_spinner)
        self.session_icon = Gtk.Image.new_from_icon_name("video-display-symbolic")
        self.session_icon.add_css_class("status-dot-live")
        self.session_row.add_prefix(self.session_icon)
        self.disconnect_btn = Gtk.Button(label="Disconnect")
        self.disconnect_btn.add_css_class("destructive-action")
        self.disconnect_btn.set_valign(Gtk.Align.CENTER)
        self.disconnect_btn.connect("clicked", lambda _b: self._disconnect())
        self.session_row.add_suffix(self.disconnect_btn)
        self.session_box.append(self.session_row)
        self.session_box.set_visible(False)
        box.append(self.session_box)

        # 3. Available Displays list
        self.devices_group = Adw.PreferencesGroup(title="Available Displays")
        self.devices_list = Gtk.ListBox()
        self.devices_list.add_css_class("boxed-list")
        self.devices_list.set_selection_mode(Gtk.SelectionMode.NONE)
        self.devices_group.add(self.devices_list)
        box.append(self.devices_group)
        self._render_devices()

        # 4. Display Mode selector (Extend | Mirror | Window) — switches live mid-cast!
        self.mode_group = Adw.PreferencesGroup(title="Display Mode")
        seg_box = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=0)
        seg_box.add_css_class("linked")
        seg_box.add_css_class("mode-segment-box")
        seg_box.set_homogeneous(True)

        self.mode_buttons: dict[str, Gtk.ToggleButton] = {}
        first_btn: Gtk.ToggleButton | None = None
        for key, label in [
            ("extend", "Extend"),
            ("mirror", "Mirror"),
            ("present_window", "Window"),
        ]:
            btn = Gtk.ToggleButton(label=label)
            if first_btn is None:
                first_btn = btn
            else:
                btn.set_group(first_btn)
            if key == self.display_mode:
                btn.set_active(True)
            btn.connect("toggled", self._on_mode_toggled, key)
            seg_box.append(btn)
            self.mode_buttons[key] = btn

        self.mode_group.add(seg_box)
        box.append(self.mode_group)

        # 5. Primary Connect CTA
        self.connect_btn = Gtk.Button(label="Connect")
        self.connect_btn.add_css_class("suggested-action")
        self.connect_btn.add_css_class("pill")
        self.connect_btn.add_css_class("connect-cta")
        self.connect_btn.set_hexpand(True)
        self.connect_btn.set_sensitive(False)
        self.connect_btn.connect("clicked", lambda _b: self._connect_selected())
        box.append(self.connect_btn)

        toolbar.set_content(scroll)
        return Adw.NavigationPage(child=toolbar, title="Corpeti Cast", tag="main")

    def _build_advanced_page(self) -> Adw.NavigationPage:
        toolbar = Adw.ToolbarView()
        header = Adw.HeaderBar()
        header.set_title_widget(Adw.WindowTitle(title="Advanced Settings"))
        toolbar.add_top_bar(header)

        scroll = Gtk.ScrolledWindow()
        scroll.set_policy(Gtk.PolicyType.NEVER, Gtk.PolicyType.AUTOMATIC)
        scroll.set_vexpand(True)

        clamp = Adw.Clamp(maximum_size=460, tightening_threshold=360)
        box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=18)
        box.set_margin_top(16)
        box.set_margin_bottom(24)
        box.set_margin_start(16)
        box.set_margin_end(16)
        clamp.set_child(box)
        scroll.set_child(clamp)

        # 1. DISPLAY GROUP
        disp_group = Adw.PreferencesGroup(title="Display")

        self.res_row = Adw.ComboRow(title="Resolution")
        self.res_row.set_model(Gtk.StringList.new([r[0] for r in RESOLUTIONS]))
        self.res_row.set_selected(self.resolution_idx)
        self.res_row.connect("notify::selected", self._on_resolution_changed)
        disp_group.add(self.res_row)

        self.mirror_src_row = Adw.ComboRow(title="Mirror Source")
        self.mirror_src_connectors: list[str | None] = [None]
        self.mirror_src_row.set_model(Gtk.StringList.new(["Primary"]))
        self.mirror_src_row.set_selected(0)
        self.mirror_src_row.connect("notify::selected", self._on_mirror_source_changed)
        disp_group.add(self.mirror_src_row)

        self.aspect_row = Adw.SwitchRow(
            title="Keep Aspect Ratio",
            subtitle="Use black bars instead of stretching non-16:9 screens or windows",
        )
        self.aspect_row.set_active(self.preserve_aspect_ratio)
        self.aspect_row.connect(
            "notify::active",
            lambda r, _p: setattr(self, "preserve_aspect_ratio", r.get_active()),
        )
        disp_group.add(self.aspect_row)

        self.freeze_row = Adw.SwitchRow(
            title="Freeze Screen",
            subtitle="Hold the current image on the TV while working on your laptop",
        )
        self.freeze_row.connect("notify::active", self._on_freeze_toggled)
        self.freeze_row.set_visible(False)
        disp_group.add(self.freeze_row)

        self.blank_row = Adw.SwitchRow(
            title="Blank TV",
            subtitle="Hide your screen on the TV without disconnecting",
        )
        self.blank_row.connect("notify::active", self._on_blank_toggled)
        self.blank_row.set_visible(False)
        disp_group.add(self.blank_row)

        if shutil.which("gnome-control-center"):
            disp_settings_row = Adw.ActionRow(
                title="GNOME Display Settings",
                subtitle="Arrange virtual monitor position and scaling",
                activatable=True,
            )
            disp_settings_row.add_suffix(Gtk.Image.new_from_icon_name("go-next-symbolic"))
            disp_settings_row.connect(
                "activated",
                lambda _r: subprocess.Popen(
                    ["gnome-control-center", "display"],
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                ),
            )
            disp_group.add(disp_settings_row)
        elif shutil.which("systemsettings"):
            disp_settings_row = Adw.ActionRow(
                title="KDE Display Settings",
                subtitle="Arrange monitor position and scaling",
                activatable=True,
            )
            disp_settings_row.add_suffix(Gtk.Image.new_from_icon_name("go-next-symbolic"))
            disp_settings_row.connect(
                "activated",
                lambda _r: subprocess.Popen(
                    ["systemsettings", "kcm_kscreen"],
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                ),
            )
            disp_group.add(disp_settings_row)
        box.append(disp_group)

        # 2. AUDIO GROUP
        audio_group = Adw.PreferencesGroup(title="Audio")

        audio_info = Adw.ActionRow(
            title="System Volume Menu",
            subtitle="Switch between native speakers and your casted display from the top-right volume picker.",
        )
        audio_info.add_prefix(Gtk.Image.new_from_icon_name("audio-speakers-symbolic"))
        audio_group.add(audio_info)

        self.audio_codec_row = Adw.ComboRow(title="Audio Codec")
        self.audio_codec_row.set_model(Gtk.StringList.new([c[0] for c in AUDIO_CODECS]))
        self.audio_codec_row.set_selected(self.audio_codec_idx)
        self.audio_codec_row.connect("notify::selected", self._on_audio_codec_changed)
        audio_group.add(self.audio_codec_row)
        box.append(audio_group)

        # 3. VIDEO & CONNECTION GROUP
        video_group = Adw.PreferencesGroup(title="Video &amp; Connection")

        self.video_codec_row = Adw.ComboRow(
            title="Video Codec",
            subtitle="Falls back to H.264 High Profile on WFD-R1 TVs",
        )
        self.video_codec_row.set_model(Gtk.StringList.new([c[0] for c in VIDEO_CODECS]))
        self.video_codec_row.set_selected(self.video_codec_idx)
        self.video_codec_row.connect("notify::selected", self._on_video_codec_changed)
        video_group.add(self.video_codec_row)

        self.latency_row = Adw.ComboRow(
            title="Latency Mode",
            subtitle="Increase if your TV stutters on congested 2.4 GHz Wi-Fi",
        )
        self.latency_row.set_model(Gtk.StringList.new([m[0] for m in LATENCY_MODES]))
        self.latency_row.set_selected(self.latency_mode_idx)
        self.latency_row.connect("notify::selected", self._on_latency_mode_changed)
        video_group.add(self.latency_row)

        self.bitrate_row = Adw.ActionRow(
            title="Max Bitrate",
            subtitle=f"{self.bitrate_kbps // 1000} Mbps",
        )
        self.bitrate_scale = Gtk.Scale.new_with_range(
            Gtk.Orientation.HORIZONTAL, 4.0, 30.0, 1.0
        )
        self.bitrate_scale.set_value(self.bitrate_kbps / 1000.0)
        self.bitrate_scale.set_draw_value(False)
        self.bitrate_scale.set_size_request(150, -1)
        self.bitrate_scale.set_valign(Gtk.Align.CENTER)
        self.bitrate_scale.connect("value-changed", self._on_bitrate_changed)
        self.bitrate_row.add_suffix(self.bitrate_scale)
        video_group.add(self.bitrate_row)

        self.ip_entry_row = Adw.EntryRow(title="Direct IP (e.g. 192.168.1.50:7250)")
        ip_connect_btn = Gtk.Button(label="Connect")
        ip_connect_btn.add_css_class("suggested-action")
        ip_connect_btn.set_valign(Gtk.Align.CENTER)
        ip_connect_btn.connect("clicked", lambda _b: self._connect_direct_ip())
        self.ip_entry_row.add_suffix(ip_connect_btn)
        self.ip_entry_row.connect("entry-activated", lambda _r: self._connect_direct_ip())
        video_group.add(self.ip_entry_row)

        self.pin_entry_row = Adw.EntryRow(title="WPS PIN (Optional)")
        self.pin_entry_row.connect(
            "changed", lambda r: setattr(self, "wps_pin", r.get_text().strip())
        )
        video_group.add(self.pin_entry_row)

        self.hw_row = Adw.ActionRow(title="Hardware Encoder", subtitle="Detecting...")
        video_group.add(self.hw_row)

        box.append(video_group)

        toolbar.set_content(scroll)
        return Adw.NavigationPage(child=toolbar, title="Advanced Settings", tag="advanced")

    # ── Background Daemon Sync ──────────────────────────────────────────────

    def _bootstrap_async(self) -> None:
        def worker():
            self.daemon.ensure_running()
            diag = self.daemon.request({"cmd": "diagnostics"}, timeout=4.0)
            mons = self.daemon.request({"cmd": "list_monitors"}, timeout=4.0)
            devs = self.daemon.request({"cmd": "list_devices"}, timeout=3.0)
            GLib.idle_add(self._apply_bootstrap, diag, mons, devs)
            # Kick off a fresh scan right after startup so TVs appear immediately
            GLib.idle_add(self._set_scanning, True)
            scanned = self.daemon.request({"cmd": "start_scan", "duration_secs": 4}, timeout=10.0)
            GLib.idle_add(self._apply_scan_result, scanned)

        threading.Thread(target=worker, daemon=True).start()

    def _apply_bootstrap(self, diag, mons, devs) -> bool:
        if isinstance(diag, dict) and diag.get("status") == "diagnostics":
            d = diag.get("diag") or {}
            enc = d.get("preferred_encoder", "Unknown")
            zc = "Zero-Copy DMA-BUF" if d.get("zero_copy_dmabuf_supported") else "CPU/SHM"
            self.hw_row.set_subtitle(GLib.markup_escape_text(f"{enc} · {zc}"))

        if isinstance(mons, dict) and mons.get("status") == "monitors":
            self.monitors = mons.get("monitors") or []
            self._refresh_mirror_sources()

        if isinstance(devs, dict) and devs.get("status") == "devices":
            found = devs.get("devices") or []
            if found:
                self._update_devices(found)
        return False

    def _refresh_mirror_sources(self) -> None:
        labels = ["Primary"]
        connectors: list[str | None] = [None]
        for m in self.monitors:
            if not m.get("is_virtual"):
                conn = m.get("connector", "")
                if conn:
                    labels.append(conn)
                    connectors.append(conn)
        self._syncing_widgets = True
        self.mirror_src_connectors = connectors
        self.mirror_src_row.set_model(Gtk.StringList.new(labels))
        idx = 0
        if self.mirror_connector in connectors:
            idx = connectors.index(self.mirror_connector)
        self.mirror_src_row.set_selected(idx)
        self._syncing_widgets = False

    def _schedule_poll(self) -> bool:
        if self._poll_busy:
            return True
        self._poll_busy = True

        def worker():
            resp = self.daemon.request({"cmd": "get_status"}, timeout=2.0)
            GLib.idle_add(self._apply_status_poll, resp)

        threading.Thread(target=worker, daemon=True).start()
        return True

    def _apply_status_poll(self, resp: dict | None) -> bool:
        self._poll_busy = False
        if not isinstance(resp, dict) or resp.get("status") != "status":
            return False

        self.state = resp.get("state") or {"state": "idle"}
        self.telemetry = resp.get("telemetry")
        self.active_config = resp.get("config")

        # Sync display mode ONLY while a session is active (so idle clicks aren't reset by last session's config)
        if (self._is_streaming() or self._is_connecting()) and isinstance(self.active_config, dict):
            dm = self.active_config.get("display_mode") or {}
            dm_type = dm.get("type")
            if dm_type in ("extend", "mirror", "present_window"):
                if self.last_synced_daemon_mode != dm_type:
                    self.last_synced_daemon_mode = dm_type
                    self._set_mode_ui(dm_type)
        else:
            self.last_synced_daemon_mode = None

        self._refresh_state_ui()
        return False

    def _trigger_scan(self) -> None:
        if self.scanning:
            return
        self._set_scanning(True)

        def worker():
            self.daemon.ensure_running()
            resp = self.daemon.request({"cmd": "start_scan", "duration_secs": 4}, timeout=10.0)
            GLib.idle_add(self._apply_scan_result, resp)

        threading.Thread(target=worker, daemon=True).start()

    def _set_scanning(self, active: bool) -> bool:
        self.scanning = active
        self.refresh_btn.set_sensitive(not active)
        if active:
            self.refresh_btn.set_child(Adw.Spinner())
        else:
            self.refresh_btn.set_icon_name("view-refresh-symbolic")
        if not self.devices:
            self._render_devices()
        return False

    def _apply_scan_result(self, resp: dict | None) -> bool:
        self._set_scanning(False)
        if isinstance(resp, dict):
            if resp.get("status") == "devices":
                self._update_devices(resp.get("devices") or [])
            elif resp.get("status") == "error":
                self._show_error(resp.get("message", "Scan failed"))
        return False

    # ── UI Rendering & State Updates ────────────────────────────────────────

    def _update_devices(self, devices: list[dict]) -> None:
        # Show only connectable Miracast displays by default (hide discovery-only protocols)
        connectable = [d for d in devices if self._is_connectable(d)]
        self.devices = connectable
        ids = [d.get("id") for d in connectable]
        if self.selected_device_id not in ids:
            self.selected_device_id = ids[0] if ids else None
        self._render_devices()
        self._refresh_connect_button()

    def _render_devices(self) -> None:
        sig = json.dumps(
            [(d.get("id"), d.get("name"), d.get("protocol"), d.get("signal_strength")) for d in self.devices]
            + [self.selected_device_id, self.scanning]
        )
        if sig == self._last_device_signature:
            return
        self._last_device_signature = sig

        child = self.devices_list.get_first_child()
        while child is not None:
            nxt = child.get_next_sibling()
            self.devices_list.remove(child)
            child = nxt

        if not self.devices:
            row = Adw.ActionRow()
            row.set_activatable(False)
            if self.scanning or self.state.get("state") == "discovering":
                row.set_title("Searching for displays...")
                row.set_subtitle("Scanning local network (MS-MICE) and Wi-Fi Direct")
                row.add_prefix(Adw.Spinner())
            else:
                row.set_title("No Displays Found")
                row.set_subtitle("Make sure Screen Share or Miracast is enabled on your TV.")
                row.add_prefix(Gtk.Image.new_from_icon_name("video-display-symbolic"))
            self.devices_list.append(row)
            return

        for dev in self.devices:
            dev_id = dev.get("id", "")
            selected = dev_id == self.selected_device_id
            proto = dev.get("protocol", "")
            if proto == "miracast_mice":
                sub = "Miracast · Local Network"
            elif proto == "miracast_p2p":
                sig_pct = dev.get("signal_strength")
                sub = f"Miracast · Wi-Fi Direct · {sig_pct}%" if sig_pct is not None else "Miracast · Wi-Fi Direct"
            elif proto == "chromecast":
                sub = "Chromecast (Discovery Only)"
            else:
                sub = proto.replace("_", " ").title()

            row = Adw.ActionRow(
                title=GLib.markup_escape_text(dev.get("name") or dev_id),
                subtitle=GLib.markup_escape_text(sub),
                activatable=True,
            )
            icon = Gtk.Image.new_from_icon_name("video-display-symbolic")
            if selected:
                icon.add_css_class("accent")
            row.add_prefix(icon)

            if selected:
                check = Gtk.Image.new_from_icon_name("object-select-symbolic")
                check.add_css_class("accent")
                row.add_suffix(check)

            row.connect("activated", self._on_device_row_activated, dev_id)
            self.devices_list.append(row)

    def _on_device_row_activated(self, _row, dev_id: str) -> None:
        self.selected_device_id = dev_id
        self._last_device_signature = ""
        self._render_devices()
        self._refresh_connect_button()

    def _is_streaming(self) -> bool:
        return self.state.get("state") in ("streaming", "paused")

    def _is_connecting(self) -> bool:
        return self.state.get("state") in ("connecting_transport", "negotiating_rtsp")

    @staticmethod
    def _is_connectable(dev: dict | None) -> bool:
        if not dev:
            return False
        return dev.get("protocol") in ("miracast_mice", "miracast_p2p", "direct_wfd")

    def _refresh_state_ui(self) -> None:
        st = self.state.get("state", "idle")
        streaming = self._is_streaming()
        connecting = self._is_connecting()

        # Mode group title
        self.mode_group.set_title(
            "Display Mode · switches live" if streaming else "Display Mode"
        )
        self.res_row.set_subtitle("Applies on next connection" if streaming else "")
        self.freeze_row.set_visible(streaming)
        self.blank_row.set_visible(streaming)

        if isinstance(self.telemetry, dict):
            self._syncing_widgets = True
            self.freeze_row.set_active(bool(self.telemetry.get("freeze_frame", False)))
            self.blank_row.set_active(bool(self.telemetry.get("blank_screen", False)))
            self._syncing_widgets = False

        if st == "streaming":
            dev_name = self.state.get("device_name", "Display")
            neg_res = self.state.get("negotiated_resolution", "")
            sub = neg_res
            if isinstance(self.telemetry, dict):
                fps = self.telemetry.get("video_fps", 0.0)
                fresh = self.telemetry.get("fresh_fps", 0.0)
                mbps = self.telemetry.get("video_bitrate_kbps", 0.0) / 1000.0
                mem = self.telemetry.get("memory_path") or "DMABuf"
                sub = f"{neg_res} · {fps:.0f} fps (fresh {fresh:.0f}) · {mbps:.1f} Mbps [{mem}]"
            self.session_row.set_title(GLib.markup_escape_text(f"Connected to {dev_name}"))
            self.session_row.set_subtitle(GLib.markup_escape_text(sub))
            self.session_spinner.set_visible(False)
            self.session_icon.set_visible(True)
            self.session_icon.remove_css_class("status-dot-paused")
            self.session_icon.add_css_class("status-dot-live")
            self.disconnect_btn.set_label("Disconnect")
            self.session_box.set_visible(True)
        elif st == "paused":
            dev_name = self.state.get("device_name", "Display")
            self.session_row.set_title(GLib.markup_escape_text(f"Paused on {dev_name}"))
            self.session_row.set_subtitle("Stream paused by display")
            self.session_spinner.set_visible(False)
            self.session_icon.set_visible(True)
            self.session_icon.remove_css_class("status-dot-live")
            self.session_icon.add_css_class("status-dot-paused")
            self.disconnect_btn.set_label("Disconnect")
            self.session_box.set_visible(True)
        elif st == "connecting_transport":
            dev_name = self.state.get("device_name", "Display")
            detail = self.state.get("detail", "Establishing connection...")
            self.session_row.set_title(GLib.markup_escape_text(f"Connecting to {dev_name}..."))
            self.session_row.set_subtitle(GLib.markup_escape_text(detail))
            self.session_icon.set_visible(False)
            self.session_spinner.set_visible(True)
            self.disconnect_btn.set_label("Cancel")
            self.session_box.set_visible(True)
        elif st == "negotiating_rtsp":
            dev_name = self.state.get("device_name", "Display")
            self.session_row.set_title(GLib.markup_escape_text(f"Starting stream on {dev_name}..."))
            self.session_row.set_subtitle("Negotiating display resolution and low-latency stream")
            self.session_icon.set_visible(False)
            self.session_spinner.set_visible(True)
            self.disconnect_btn.set_label("Cancel")
            self.session_box.set_visible(True)
        elif st == "error":
            self.session_box.set_visible(False)
            self._show_error(self.state.get("message", "Unknown error"))
        else:
            self.session_box.set_visible(False)

        self._refresh_connect_button()

    def _refresh_connect_button(self) -> None:
        sel = next((d for d in self.devices if d.get("id") == self.selected_device_id), None)
        connectable = self._is_connectable(sel)
        can_connect = connectable and not self._is_connecting() and not self._is_streaming()
        if sel is not None and not connectable:
            self.connect_btn.set_label("Discovery Only (Not Yet Supported)")
        else:
            self.connect_btn.set_label("Connect")
        self.connect_btn.set_sensitive(can_connect)

    def _show_error(self, message: str) -> None:
        self.daemon_error = message
        self.error_row.set_subtitle(GLib.markup_escape_text(message))
        self.error_box.set_visible(True)

    def _clear_error(self) -> None:
        self.daemon_error = None
        self.error_box.set_visible(False)

    # ── User Actions ────────────────────────────────────────────────────────

    def _set_mode_ui(self, mode: str) -> None:
        self._syncing_widgets = True
        self.display_mode = mode
        btn = self.mode_buttons.get(mode)
        if btn and not btn.get_active():
            btn.set_active(True)
        self._syncing_widgets = False

    def _on_mode_toggled(self, btn: Gtk.ToggleButton, mode: str) -> None:
        if self._syncing_widgets or not btn.get_active():
            return
        if self.display_mode == mode:
            return
        self.display_mode = mode
        if self._is_streaming():
            self._apply_live_display_mode()

    def _on_resolution_changed(self, row: Adw.ComboRow, _pspec) -> None:
        if self._syncing_widgets:
            return
        self.resolution_idx = row.get_selected()

    def _on_mirror_source_changed(self, row: Adw.ComboRow, _pspec) -> None:
        if self._syncing_widgets:
            return
        idx = row.get_selected()
        if 0 <= idx < len(self.mirror_src_connectors):
            self.mirror_connector = self.mirror_src_connectors[idx]
            if self._is_streaming() and self.display_mode == "mirror":
                self._apply_live_display_mode()

    def _on_audio_codec_changed(self, row: Adw.ComboRow, _pspec) -> None:
        if not self._syncing_widgets:
            self.audio_codec_idx = row.get_selected()

    def _on_video_codec_changed(self, row: Adw.ComboRow, _pspec) -> None:
        if not self._syncing_widgets:
            self.video_codec_idx = row.get_selected()

    def _on_latency_mode_changed(self, row: Adw.ComboRow, _pspec) -> None:
        if not self._syncing_widgets:
            self.latency_mode_idx = row.get_selected()

    def _on_bitrate_changed(self, scale: Gtk.Scale) -> None:
        mbps = int(round(scale.get_value()))
        self.bitrate_kbps = mbps * 1000
        self.bitrate_row.set_subtitle(f"{mbps} Mbps")
        if self._is_streaming():
            kbps = self.bitrate_kbps
            threading.Thread(
                target=lambda: self.daemon.request(
                    {"cmd": "set_bitrate", "bitrate_kbps": kbps}, timeout=3.0
                ),
                daemon=True,
            ).start()

    def _on_freeze_toggled(self, row: Adw.SwitchRow, _pspec) -> None:
        if self._syncing_widgets or not self._is_streaming():
            return
        enabled = row.get_active()
        threading.Thread(
            target=lambda: self.daemon.request(
                {"cmd": "set_freeze_frame", "enabled": enabled}, timeout=3.0
            ),
            daemon=True,
        ).start()

    def _on_blank_toggled(self, row: Adw.SwitchRow, _pspec) -> None:
        if self._syncing_widgets or not self._is_streaming():
            return
        enabled = row.get_active()
        threading.Thread(
            target=lambda: self.daemon.request(
                {"cmd": "set_blank_screen", "enabled": enabled}, timeout=3.0
            ),
            daemon=True,
        ).start()

    def _build_display_mode_payload(self) -> dict:
        _, w, h, fps = RESOLUTIONS[self.resolution_idx]
        if self.display_mode == "extend":
            return {
                "type": "extend",
                "position": "right",
                "width": w,
                "height": h,
                "refresh_hz": fps,
                "scale": 1.0,
            }
        if self.display_mode == "mirror":
            return {
                "type": "mirror",
                "connector": self.mirror_connector,
            }
        return {"type": "present_window"}

    def _build_session_config(self) -> dict:
        _, w, h, fps = RESOLUTIONS[self.resolution_idx]
        bitrate = self.bitrate_kbps
        cpb = max(600, min(1200, bitrate // 12))
        return {
            "display_mode": self._build_display_mode_payload(),
            "audio_mode": "route_to_tv",
            "audio_codec": AUDIO_CODECS[self.audio_codec_idx][1],
            "video": {
                "codec": VIDEO_CODECS[self.video_codec_idx][1],
                "width": w,
                "height": h,
                "fps": fps,
                "bitrate_kbps": bitrate,
                "max_bitrate_kbps": int(bitrate * 1.35),
                "min_bitrate_kbps": max(3000, bitrate // 4),
                "cpb_size_kbits": cpb,
                "gop_frames": fps * 2,
                "adaptive_bitrate": True,
                "iframe_pacing_us": 3500,
                "pframe_pacing_us": 800,
                "enable_qos_dscp": True,
                "encoder_override": None,
                "preserve_aspect_ratio": self.preserve_aspect_ratio,
            },
            "prefer_5ghz_p2p": True,
            "wps_pin": self.wps_pin if self.wps_pin else None,
            "synthetic_source": False,
            "playout_delay_ms": LATENCY_MODES[self.latency_mode_idx][1],
            "sink_latency_mode": LATENCY_MODES[self.latency_mode_idx][2],
        }

    def _connect_selected(self) -> None:
        sel = next((d for d in self.devices if d.get("id") == self.selected_device_id), None)
        if sel is None:
            return
        self._start_connect(sel)

    def _connect_direct_ip(self) -> None:
        raw = self.ip_entry_row.get_text().strip()
        if not raw:
            return
        host, port = raw, 7250
        if ":" in raw and raw.count(":") == 1:
            host, p_str = raw.rsplit(":", 1)
            try:
                port = int(p_str)
            except ValueError:
                self._show_error(f"Invalid port: {p_str}")
                return
        try:
            ip = str(ipaddress.ip_address(host))
        except ValueError:
            self._show_error(f"Invalid IP address: {host}")
            return
        dev = {
            "id": f"direct:{ip}:{port}",
            "name": f"TV ({ip})",
            "protocol": "direct_wfd",
            "ip": ip,
            "port": port,
            "mac_address": None,
            "dbus_path": None,
            "signal_strength": None,
            "capabilities": {
                "supports_1080p60": True,
                "supports_1440p60": False,
                "supports_lpcm": True,
                "supports_aac": True,
                "supports_uibc": False,
                "supports_wfd_r2": True,
                "max_throughput_mbps": 300,
                "session_available": True,
            },
            "last_seen_unix_ms": int(time.time() * 1000),
        }
        self.nav_view.pop()
        self._start_connect(dev)

    def _start_connect(self, device: dict) -> None:
        self._clear_error()
        cfg = self._build_session_config()

        def worker():
            self.daemon.ensure_running()
            resp = self.daemon.request(
                {"cmd": "connect", "device": device, "config": cfg}, timeout=15.0
            )
            if isinstance(resp, dict) and resp.get("status") == "error":
                GLib.idle_add(self._show_error, resp.get("message", "Connection failed"))
            elif resp is None:
                GLib.idle_add(self._show_error, "Could not reach corpeti-castd daemon.")

        threading.Thread(target=worker, daemon=True).start()

    def _disconnect(self) -> None:
        self._clear_error()

        def worker():
            resp = self.daemon.request({"cmd": "disconnect"}, timeout=10.0)
            if isinstance(resp, dict) and resp.get("status") == "error":
                GLib.idle_add(self._show_error, resp.get("message", "Disconnect failed"))

        threading.Thread(target=worker, daemon=True).start()

    def _apply_live_display_mode(self) -> None:
        self._clear_error()
        mode_payload = self._build_display_mode_payload()

        def worker():
            resp = self.daemon.request(
                {"cmd": "set_display_mode", "mode": mode_payload}, timeout=10.0
            )
            if isinstance(resp, dict) and resp.get("status") == "error":
                GLib.idle_add(self._show_error, resp.get("message", "Mode switch failed"))

        threading.Thread(target=worker, daemon=True).start()


class CorpetiCastApp(Adw.Application):
    def __init__(self):
        super().__init__(
            application_id=APP_ID,
            flags=Gio.ApplicationFlags.DEFAULT_FLAGS,
        )
        self.window: CorpetiCastWindow | None = None

    def do_startup(self) -> None:
        Adw.Application.do_startup(self)
        GLib.set_application_name("Corpeti Cast")
        Gtk.Window.set_default_icon_name("corpeti-cast")

        provider = Gtk.CssProvider()
        provider.load_from_string(CUSTOM_CSS)
        display = Gdk.Display.get_default()
        if display is not None:
            Gtk.StyleContext.add_provider_for_display(
                display, provider, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION
            )

    def do_activate(self) -> None:
        if self.window is None:
            self.window = CorpetiCastWindow(self)
        self.window.present()


def main() -> int:
    app = CorpetiCastApp()
    return app.run(sys.argv)


if __name__ == "__main__":
    raise SystemExit(main())
