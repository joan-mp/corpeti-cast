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
.media-time {
    min-width: 52px;
}
headerbar windowcontrols.start image.icon {
    -gtk-icon-size: 24px;
    min-width: 24px;
    min-height: 24px;
}
.mode-picker-card {
    border-radius: 16px;
    padding: 16px 14px 18px 14px;
    background-color: alpha(currentColor, 0.05);
    border: 2px solid alpha(currentColor, 0.11);
    transition: background-color 140ms ease, border-color 140ms ease;
}
.mode-picker-card:hover {
    background-color: alpha(@accent_bg_color, 0.14);
    border-color: alpha(@accent_bg_color, 0.70);
}
.mode-picker-card:focus {
    background-color: alpha(@accent_bg_color, 0.18);
    border-color: @accent_bg_color;
}
.mode-picker-card:active {
    background-color: alpha(@accent_bg_color, 0.28);
    border-color: @accent_bg_color;
}
.mode-picker-title {
    font-size: 1.05em;
    font-weight: 700;
}
.mode-picker-subtitle {
    font-size: 0.88em;
    opacity: 0.72;
}
"""


def build_mode_svg_texture(mode: str) -> Gdk.Texture:
    """Renders crisp 2x HiDPI symbolic mode artwork matching the GNOME Shell picker."""
    dark = Adw.StyleManager.get_default().get_dark()
    fg = "#ffffff" if dark else "#1e1e1e"
    if mode == "extend":
        body = f"""
        <rect x="14" y="22" width="58" height="42" rx="7" fill="{fg}" fill-opacity="0.06"
              stroke="{fg}" stroke-opacity="0.56" stroke-width="3.2"/>
        <line x1="33" y1="72" x2="53" y2="72" stroke="{fg}" stroke-opacity="0.56"
              stroke-width="3.2" stroke-linecap="round"/>
        <text x="43" y="49.5" text-anchor="middle" font-family="Sans" font-weight="700"
              font-size="18" fill="{fg}" fill-opacity="0.65">1</text>
        <rect x="84" y="18" width="62" height="46" rx="7" fill="{fg}" fill-opacity="0.12"
              stroke="{fg}" stroke-opacity="0.94" stroke-width="3.2"/>
        <line x1="104" y1="72" x2="126" y2="72" stroke="{fg}" stroke-opacity="0.94"
              stroke-width="3.2" stroke-linecap="round"/>
        <text x="115" y="47.5" text-anchor="middle" font-family="Sans" font-weight="700"
              font-size="19" fill="{fg}" fill-opacity="0.96">2</text>
        """
    elif mode == "mirror":
        body = f"""
        <defs>
          <mask id="cut">
            <rect x="0" y="0" width="160" height="96" fill="white"/>
            <rect x="54.4" y="26.4" width="71.2" height="51.2" rx="9" fill="black"/>
          </mask>
        </defs>
        <rect x="34" y="14" width="68" height="48" rx="8" fill="{fg}" fill-opacity="0.06"
              stroke="{fg}" stroke-opacity="0.48" stroke-width="3.2" mask="url(#cut)"/>
        <rect x="56" y="28" width="68" height="48" rx="8" fill="{fg}" fill-opacity="0.12"
              stroke="{fg}" stroke-opacity="0.94" stroke-width="3.2"/>
        <line x1="81" y1="47.5" x2="99" y2="47.5" stroke="{fg}" stroke-opacity="0.92"
              stroke-width="3.4" stroke-linecap="round"/>
        <line x1="81" y1="56.5" x2="99" y2="56.5" stroke="{fg}" stroke-opacity="0.92"
              stroke-width="3.4" stroke-linecap="round"/>
        """
    else:
        body = f"""
        <rect x="38" y="16" width="84" height="62" rx="9" fill="{fg}" fill-opacity="0.10"
              stroke="{fg}" stroke-opacity="0.94" stroke-width="3.2"/>
        <line x1="39.5" y1="32" x2="120.5" y2="32" stroke="{fg}" stroke-opacity="0.85"
              stroke-width="2.6" stroke-linecap="round"/>
        <circle cx="112" cy="24" r="2.4" fill="{fg}" fill-opacity="0.90"/>
        <rect x="52" y="43" width="56" height="23" rx="4" fill="{fg}" fill-opacity="0.22"/>
        """
    svg = (
        '<svg xmlns="http://www.w3.org/2000/svg" width="320" height="192" '
        f'viewBox="0 0 160 96">{body}</svg>'
    ).encode("utf-8")
    return Gdk.Texture.new_from_bytes(GLib.Bytes.new(svg))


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
        self._dismissed_daemon_error: str | None = None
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

        # DLNA media playback ("Play a File")
        self.renderers: list[dict] = []
        self.selected_renderer_id: str | None = None
        self.media: dict = {"active": False}
        self.pending_file: str | None = None
        self.renderers_loaded = False
        self._media_poll_busy = False
        self._media_poll_tick = 0
        self._seek_block_until = 0.0
        self._seek_timer = 0
        self._syncing_renderers = False
        self.current_media_path: str | None = None
        self.media_probe: dict | None = None
        self._syncing_subs = False
        # ffmpeg preparation of the current file and its chosen subtitle file ("" = off)
        self.media_prepare: dict = {}
        self.media_subtitle_choice: str | None = None
        self._last_media_error: str | None = None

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
        dismiss_btn.connect("clicked", lambda _b: self._dismiss_error())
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

        # 2b. Now Playing card for files playing on the TV (hidden unless active)
        box.append(self._build_media_card())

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
        self.mode_group.set_visible(False)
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

        # 6. Play a File: the TV fetches and plays it itself (DLNA), at full quality
        box.append(self._build_play_group())

        # 7. Boost a Stream: lock another app's Chromecast cast to its best quality
        box.append(self._build_boost_group())

        toolbar.set_content(scroll)
        return Adw.NavigationPage(child=toolbar, title="Corpeti Cast", tag="main")

    def _build_media_card(self) -> Gtk.Widget:
        self.media_box = Gtk.ListBox()
        self.media_box.add_css_class("boxed-list")
        self.media_box.set_selection_mode(Gtk.SelectionMode.NONE)

        self.media_row = Adw.ActionRow()
        self.media_icon = Gtk.Image.new_from_icon_name("video-x-generic-symbolic")
        self.media_icon.add_css_class("status-dot-live")
        self.media_row.add_prefix(self.media_icon)
        self.media_playpause_btn = Gtk.Button(icon_name="media-playback-pause-symbolic")
        self.media_playpause_btn.add_css_class("flat")
        self.media_playpause_btn.add_css_class("circular")
        self.media_playpause_btn.set_valign(Gtk.Align.CENTER)
        self.media_playpause_btn.connect("clicked", lambda _b: self._on_media_playpause())
        self.media_row.add_suffix(self.media_playpause_btn)
        stop_btn = Gtk.Button(icon_name="media-playback-stop-symbolic")
        stop_btn.set_tooltip_text("Stop playing on the TV")
        stop_btn.add_css_class("flat")
        stop_btn.add_css_class("circular")
        stop_btn.set_valign(Gtk.Align.CENTER)
        stop_btn.connect("clicked", lambda _b: self._media_action({"action": "stop"}))
        self.media_row.add_suffix(stop_btn)
        self.media_box.append(self.media_row)

        # Subtitle files next to the video (changing it restarts near the same spot: TVs resume at a keyframe)
        self.media_subs_row = Adw.ComboRow(title="Subtitles")
        self.media_subs_row.set_model(Gtk.StringList.new(["Off"]))
        self.media_subs_row.connect("notify::selected", self._on_media_subtitle_selected)
        self.media_subs_row.set_visible(False)
        self.media_box.append(self.media_subs_row)

        # ffmpeg fixes (a moment of preparation, then the TV plays a fixed copy)
        self.media_audio_row = Adw.ComboRow(title="Audio")
        self.media_audio_row.set_model(Gtk.StringList.new([]))
        self.media_audio_row.connect("notify::selected", self._on_media_audio_selected)
        self.media_audio_row.set_visible(False)
        self.media_box.append(self.media_audio_row)

        self.media_convert_row = Adw.SwitchRow(title="Convert Audio for the TV")
        self.media_convert_row.connect("notify::active", self._on_media_convert_toggled)
        self.media_convert_row.set_visible(False)
        self.media_box.append(self.media_convert_row)

        self.media_embed_row = Adw.SwitchRow(
            title="Put Subtitles Inside the Video", subtitle="For TVs that don't show subtitle files"
        )
        self.media_embed_row.connect("notify::active", self._on_media_embed_toggled)
        self.media_embed_row.set_visible(False)
        self.media_box.append(self.media_embed_row)

        # Subtitle tracks inside the file: the TV's own player switches them
        self.media_tracks_row = Adw.ActionRow(subtitle="Switch them with the TV remote")
        self.media_tracks_row.add_prefix(Gtk.Image.new_from_icon_name("dialog-information-symbolic"))
        self.media_tracks_row.set_visible(False)
        self.media_box.append(self.media_tracks_row)

        seek_row = Gtk.ListBoxRow(activatable=False, selectable=False)
        seek_box = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=6)
        seek_box.set_margin_start(12)
        seek_box.set_margin_end(12)
        seek_box.set_margin_top(4)
        seek_box.set_margin_bottom(4)
        self.media_pos_label = Gtk.Label(label="0:00")
        self.media_pos_label.add_css_class("numeric")
        self.media_pos_label.add_css_class("media-time")
        self.media_pos_label.add_css_class("caption")
        self.media_seek = Gtk.Scale.new_with_range(Gtk.Orientation.HORIZONTAL, 0, 1, 1)
        self.media_seek.set_draw_value(False)
        self.media_seek.set_hexpand(True)
        self.media_seek.connect("change-value", self._on_media_seek_changed)
        self.media_dur_label = Gtk.Label(label="--:--")
        self.media_dur_label.add_css_class("numeric")
        self.media_dur_label.add_css_class("media-time")
        self.media_dur_label.add_css_class("caption")
        seek_box.append(self.media_pos_label)
        seek_box.append(self.media_seek)
        seek_box.append(self.media_dur_label)
        seek_row.set_child(seek_box)
        self.media_seek_row = seek_row
        self.media_box.append(seek_row)


        self.media_box.set_visible(False)
        return self.media_box

    def _build_play_group(self) -> Gtk.Widget:
        self.play_group = Adw.PreferencesGroup(
            title="Play a File",
            description="Videos, music and photos play on the TV or speaker itself, "
            "at their full quality. Its remote control works too.",
        )
        self.renderer_row = Adw.ComboRow(title="Play on")
        self.renderer_row.set_use_subtitle(True)  # long TV names fit below the title
        self.renderer_row.set_model(Gtk.StringList.new(["Searching..."]))
        self.renderer_row.set_sensitive(False)
        self.renderer_row.connect("notify::selected", self._on_renderer_selected)
        self.play_group.add(self.renderer_row)

        self.pending_row = Adw.ActionRow()
        self.pending_row.add_prefix(Gtk.Image.new_from_icon_name("media-playback-start-symbolic"))
        pending_play = Gtk.Button(label="Play")
        pending_play.add_css_class("suggested-action")
        pending_play.set_valign(Gtk.Align.CENTER)
        pending_play.connect("clicked", lambda _b: self._play_pending())
        self.pending_row.add_suffix(pending_play)
        self.pending_row.set_visible(False)
        self.play_group.add(self.pending_row)

        self.choose_file_row = Adw.ActionRow(title="Choose a File...", activatable=True)
        self.choose_file_row.add_prefix(Gtk.Image.new_from_icon_name("document-open-symbolic"))
        self.choose_file_row.add_suffix(Gtk.Image.new_from_icon_name("go-next-symbolic"))
        self.choose_file_row.connect("activated", lambda _r: self.choose_file())
        self.choose_file_row.set_sensitive(False)
        self.play_group.add(self.choose_file_row)

        return self.play_group

    def _build_boost_group(self) -> Gtk.Widget:
        # Rows appear only for streams a boost would improve (see _schedule_boostable_poll).
        self.boost_group = Adw.PreferencesGroup(
            title="Boost a Stream",
            description="Plays what another app (3Cat, live TV…) is casting to a Chromecast "
            "at the best quality the stream offers.",
        )
        self.boost_group.set_visible(False)
        self.boostable: list[dict] = []
        self._boost_rows: list[Adw.ActionRow] = []
        self._boostable_busy = False
        self._boosting_id: str | None = None
        return self.boost_group

    # ── Play a File (DLNA) ──────────────────────────────────────────────────

    @staticmethod
    def _fmt_time(secs) -> str:
        if secs is None:
            return "--:--"
        secs = int(secs)
        h, rem = divmod(secs, 3600)
        m, sec = divmod(rem, 60)
        return f"{h}:{m:02d}:{sec:02d}" if h else f"{m}:{sec:02d}"

    @staticmethod
    def _media_kind(path: str) -> str:
        ctype, _uncertain = Gio.content_type_guess(path, None)
        mime = Gio.content_type_get_mime_type(ctype) or ""
        return mime.split("/", 1)[0] if "/" in mime else ""

    @staticmethod
    def _renderer_kinds(r: dict) -> set[str]:
        mimes = r.get("sink_mimes") or []
        if not mimes:
            return {"video", "audio", "image"}  # it did not say: assume it plays everything
        return {m.split("/", 1)[0] for m in mimes if m.split("/", 1)[0] in ("video", "audio", "image")}

    def _renderer_summary(self, r: dict) -> str:
        kinds = self._renderer_kinds(r)
        names = [n for k, n in (("video", "video"), ("audio", "music"), ("image", "photos")) if k in kinds]
        what = ", ".join(names[:-1]) + (" and " if len(names) > 1 else "") + names[-1] if names else "media"
        proto = "Chromecast" if r.get("protocol") == "chromecast" else "DLNA"
        return f"{r.get('name', 'It')} ({proto}) plays {what}"

    def _selected_renderer(self) -> dict | None:
        return next((r for r in self.renderers if r.get("id") == self.selected_renderer_id), None)

    def _refresh_renderers(self) -> None:
        def worker():
            self.daemon.ensure_running()
            resp = self.daemon.request({"cmd": "list_renderers", "duration_secs": 3}, timeout=20.0)
            GLib.idle_add(self._apply_renderers, resp)

        threading.Thread(target=worker, daemon=True).start()

    def _apply_renderers(self, resp: dict | None) -> bool:
        if not isinstance(resp, dict) or resp.get("status") != "renderers":
            if not self.renderers_loaded:
                self.renderers_loaded = True
                self._render_renderers()
            return False
        self.renderers = resp.get("renderers") or []
        self.renderers_loaded = True
        ids = [r.get("id") for r in self.renderers]
        if self.selected_renderer_id not in ids:
            self.selected_renderer_id = self._default_renderer_id()
        self._render_renderers()
        self._maybe_play_pending()
        return False

    def _default_renderer_id(self) -> str | None:
        # The display picked for screen casting, if it also plays files; else the first that plays video.
        sel = next((d for d in self.devices if d.get("id") == self.selected_device_id), None)
        if sel and sel.get("ip"):
            for r in self.renderers:
                if r.get("ip") == sel.get("ip"):
                    return r.get("id")
        for r in self.renderers:
            if "video" in self._renderer_kinds(r):
                return r.get("id")
        return self.renderers[0].get("id") if self.renderers else None

    def _render_renderers(self) -> None:
        self._syncing_renderers = True
        if not self.renderers:
            label = "Searching..." if not self.renderers_loaded else "No TV or speaker found"
            self.renderer_row.set_model(Gtk.StringList.new([label]))
            self.renderer_row.set_sensitive(False)
            self.choose_file_row.set_subtitle("" if not self.renderers_loaded else "Turn on the TV, then refresh")
            self.choose_file_row.set_sensitive(False)
        else:
            names = [r.get("name") or r.get("ip", "?") for r in self.renderers]
            self.renderer_row.set_model(Gtk.StringList.new(names))
            ids = [r.get("id") for r in self.renderers]
            idx = ids.index(self.selected_renderer_id) if self.selected_renderer_id in ids else 0
            self.renderer_row.set_selected(idx)
            self.choose_file_row.set_subtitle(GLib.markup_escape_text(self._renderer_summary(self.renderers[idx])))
            self.renderer_row.set_sensitive(True)
            self.choose_file_row.set_sensitive(True)
        self._syncing_renderers = False
        self._refresh_boost_row()

    def _refresh_boost_row(self) -> None:
        if not any(r.get("protocol") == "chromecast" for r in self.renderers):
            self.boostable = []
        self._render_boost_rows()

    def _schedule_boostable_poll(self) -> None:
        """Asks the daemon which Chromecasts another app is casting a boostable stream to."""
        if self._boostable_busy or not self.get_visible():
            return
        if not any(r.get("protocol") == "chromecast" for r in self.renderers):
            return
        self._boostable_busy = True

        def worker():
            resp = self.daemon.request({"cmd": "list_boostable"}, timeout=15.0)
            GLib.idle_add(self._apply_boostable, resp)

        threading.Thread(target=worker, daemon=True).start()

    def _apply_boostable(self, resp: dict | None) -> bool:
        self._boostable_busy = False
        if isinstance(resp, dict) and resp.get("status") == "boostable":
            streams = [s for s in resp.get("streams") or [] if s.get("renderer_id") != self._boosting_id]
            if streams != self.boostable:
                self.boostable = streams
                self._render_boost_rows()
        return False

    def _render_boost_rows(self) -> None:
        for row in self._boost_rows:
            self.boost_group.remove(row)
        self._boost_rows = []
        for st in self.boostable:
            rid = st.get("renderer_id")
            name = st.get("renderer_name") or "Chromecast"
            row = Adw.ActionRow(title=GLib.markup_escape_text(f"Boost {name} stream"))
            details = [
                st.get("title"),
                f"now {st['current_resolution']}" if st.get("current_resolution") else None,
                f"best {st.get('best_resolution')}",
            ]
            row.set_subtitle(GLib.markup_escape_text(" · ".join(d for d in details if d)))
            row.add_prefix(Gtk.Image.new_from_icon_name("video-display-symbolic"))
            busy = self._boosting_id == rid
            btn = Gtk.Button(label="Boosting…" if busy else "Boost")
            btn.set_valign(Gtk.Align.CENTER)
            btn.set_sensitive(self._boosting_id is None)
            btn.connect("clicked", lambda _b, r=rid: self._boost_chromecast(r))
            row.add_suffix(btn)
            self.boost_group.add(row)
            self._boost_rows.append(row)
        self.boost_group.set_visible(bool(self._boost_rows))

    def _boost_chromecast(self, renderer_id: str | None) -> None:
        self._clear_error()
        self._boosting_id = renderer_id
        self._render_boost_rows()

        def worker():
            self.daemon.ensure_running()
            resp = self.daemon.request(
                {"cmd": "boost_cast", "renderer": renderer_id},
                timeout=40.0,
            )
            GLib.idle_add(self._on_boost_done, renderer_id, resp)

        threading.Thread(target=worker, daemon=True).start()

    def _on_boost_done(self, renderer_id: str | None, resp: dict | None) -> bool:
        self._boosting_id = None
        if isinstance(resp, dict) and resp.get("status") == "ok":
            # Boosted: its button goes away (the next check would drop it too).
            self.boostable = [s for s in self.boostable if s.get("renderer_id") != renderer_id]
            self._schedule_media_poll()
        elif isinstance(resp, dict) and resp.get("status") == "error":
            self._show_error(resp.get("message", "Could not boost Chromecast stream"))
        else:
            self._show_error("Could not reach corpeti-castd daemon.")
        self._render_boost_rows()
        return False

    def _on_renderer_selected(self, row: Adw.ComboRow, _pspec) -> None:
        if self._syncing_renderers or not self.renderers:
            return
        idx = row.get_selected()
        if 0 <= idx < len(self.renderers):
            self.selected_renderer_id = self.renderers[idx].get("id")
            self.choose_file_row.set_subtitle(GLib.markup_escape_text(self._renderer_summary(self.renderers[idx])))
            self._refresh_boost_row()

    def choose_file(self) -> None:
        if hasattr(Gtk, "FileDialog"):
            dialog = Gtk.FileDialog(title="Play a File on the TV")
            filt = Gtk.FileFilter()
            filt.set_name("Videos, music and photos")
            for mime in ("video/*", "audio/*", "image/*"):
                filt.add_mime_type(mime)
            filters = Gio.ListStore.new(Gtk.FileFilter)
            filters.append(filt)
            dialog.set_filters(filters)
            dialog.set_default_filter(filt)
            dialog.open(self, None, self._on_file_chosen)
        else:  # GTK < 4.10
            chooser = Gtk.FileChooserNative.new("Play a File on the TV", self, Gtk.FileChooserAction.OPEN, None, None)
            chooser.connect("response", self._on_native_file_chosen)
            chooser.show()
            self._native_chooser = chooser

    def _on_file_chosen(self, dialog, result) -> None:
        try:
            gfile = dialog.open_finish(result)
        except GLib.Error:
            return  # cancelled
        if gfile is not None:
            self._play_gfile(gfile)

    def _on_native_file_chosen(self, chooser, response) -> None:
        if response == Gtk.ResponseType.ACCEPT and chooser.get_file() is not None:
            self._play_gfile(chooser.get_file())
        self._native_chooser = None

    def _play_gfile(self, gfile: Gio.File) -> None:
        path = gfile.get_path()
        if not path:
            self._show_error("Only files on this computer can be played (not network or cloud locations).")
            return
        self.play_path(path)

    def open_paths(self, paths: list[str]) -> None:
        """Files passed on the command line ("Open With Corpeti Cast")."""
        if not paths:
            return
        self.pending_file = paths[0]
        if self.renderers_loaded:
            self._maybe_play_pending()
        else:
            self._show_pending()

    def _show_pending(self) -> None:
        if not self.pending_file:
            self.pending_row.set_visible(False)
            return
        self.pending_row.set_title(GLib.markup_escape_text(os.path.basename(self.pending_file)))
        self.pending_row.set_subtitle("Choose where to play it, then press Play")
        self.pending_row.set_visible(True)

    def _maybe_play_pending(self) -> None:
        if not self.pending_file:
            return
        kind = self._media_kind(self.pending_file)
        able = [r for r in self.renderers if kind in self._renderer_kinds(r)]
        if len(able) == 1:
            # Only one player can play it: no need to ask.
            self.selected_renderer_id = able[0].get("id")
            self._render_renderers()
            self._play_pending()
        else:
            self._show_pending()

    def _play_pending(self) -> None:
        path, self.pending_file = self.pending_file, None
        self.pending_row.set_visible(False)
        if path:
            self.play_path(path)

    def play_path(
        self, path: str, subtitle: str | None = None, prepare: dict | None = None, resume: bool = False
    ) -> None:
        """Plays `path`; `subtitle` None = automatic, "" = none, else a subtitle file.
        `prepare` asks ffmpeg for a fixed copy first; `resume` starts where the TV is now."""
        renderer = self._selected_renderer()
        if renderer is None:
            self.pending_file = path
            self._show_pending()
            self._show_error("No TV or speaker found to play the file on. Turn it on and press refresh.")
            return
        kind = self._media_kind(path)
        if kind and kind not in self._renderer_kinds(renderer):
            what = {"video": "videos", "audio": "music", "image": "photos"}.get(kind, f"{kind} files")
            self.pending_file = path
            self._show_pending()
            self._show_error(f"{renderer.get('name', 'This player')} can't play {what}. Choose another player.")
            return
        self._clear_error()
        if path != self.current_media_path:
            self.media_probe = None
        self.current_media_path = path
        self.media_prepare = dict(prepare or {})
        self.media_subtitle_choice = subtitle
        self._last_media_error = None
        title = os.path.splitext(os.path.basename(path))[0]
        self.media = {"active": True, "title": title, "renderer_name": renderer.get("name"), "state": "transitioning"}
        self._apply_media_ui()
        request = {"cmd": "play_media", "path": path, "renderer": renderer.get("id"), "resume": resume}
        if subtitle is not None:
            request["subtitle"] = subtitle
        if any(self.media_prepare.values()):
            request["prepare"] = self.media_prepare
            self.media["prepare_progress"] = 0

        def worker():
            self.daemon.ensure_running()
            if self.media_probe is None:
                probe = self.daemon.request({"cmd": "probe_media", "path": path}, timeout=15.0)
                if isinstance(probe, dict) and probe.get("status") == "media_probe":
                    GLib.idle_add(self._apply_probe, path, probe.get("probe") or {})
            resp = self.daemon.request(request, timeout=50.0)
            if not isinstance(resp, dict):
                GLib.idle_add(self._show_error, "Could not reach corpeti-castd daemon.")
            elif resp.get("status") == "error":
                GLib.idle_add(self._show_error, resp.get("message", "Playback failed"))
            GLib.idle_add(self._schedule_media_poll)

        threading.Thread(target=worker, daemon=True).start()

    def _apply_probe(self, path: str, probe: dict) -> bool:
        if path != self.current_media_path:
            return False
        self.media_probe = probe
        self._syncing_subs = True
        names = ["Off"] + [os.path.basename(p) for p in probe.get("external_subtitles") or []]
        self.media_subs_row.set_model(Gtk.StringList.new(names))
        self._syncing_subs = False
        tracks = probe.get("tracks") or []

        def label(t: dict) -> str:
            return t.get("title") or (t.get("language") or "").upper() or t.get("codec", "?")

        audio = [t for t in tracks if t.get("kind") == "audio"]
        subs = [label(t) for t in tracks if t.get("kind") == "subtitle"]
        self._syncing_subs = True
        self.media_audio_row.set_model(
            Gtk.StringList.new([f"{i + 1}. {label(t)} · {self._audio_desc(t)}" for i, t in enumerate(audio)])
        )
        self._syncing_subs = False
        parts = []
        if subs:
            parts.append(f"{len(subs)} subtitle track{'s' if len(subs) > 1 else ''} inside: " + ", ".join(subs))
        self.media_tracks_row.set_title(GLib.markup_escape_text(" · ".join(parts)))
        self._apply_media_ui()
        return False

    @staticmethod
    def _audio_desc(t: dict) -> str:
        names = {"dts": "DTS", "truehd": "TrueHD", "eac3": "E-AC-3", "ac3": "AC-3", "aac": "AAC", "mp3": "MP3",
                 "opus": "Opus", "vorbis": "Vorbis", "flac": "FLAC"}
        codec = names.get(t.get("codec", ""), (t.get("codec") or "?").upper())
        ch = t.get("channels")
        layout = {1: "mono", 2: "stereo", 6: "5.1", 8: "7.1"}.get(ch, f"{ch} ch" if ch else "")
        return f"{codec} {layout}".strip()

    def _audio_tracks(self) -> list[dict]:
        return [t for t in (self.media_probe or {}).get("tracks") or [] if t.get("kind") == "audio"]

    def _default_audio_index(self) -> int:
        audio = self._audio_tracks()
        return next((i for i, t in enumerate(audio) if t.get("default")), 0)

    def _current_subtitle_path(self) -> str:
        """Subtitle file in use: the one chosen here, else the first found next to the video."""
        if self.media_subtitle_choice is not None:
            return self.media_subtitle_choice
        files = (self.media_probe or {}).get("external_subtitles") or []
        return files[0] if files else ""

    def _restart_media(self, subtitle: str | None = None, **changes) -> None:
        """Plays the current file again with other options, from where the TV is."""
        if not self.current_media_path:
            return
        prepare = dict(self.media_prepare)
        prepare.update(changes)
        if prepare.get("audio_track") == self._default_audio_index():
            prepare["audio_track"] = None
        sub = subtitle if subtitle is not None else self._current_subtitle_path()
        if not sub:
            prepare["embed_subtitles"] = False
        self.play_path(self.current_media_path, subtitle=sub, prepare=prepare, resume=True)

    def _on_media_subtitle_selected(self, row: Adw.ComboRow, _pspec) -> None:
        if self._syncing_subs or not self.media_probe or not self.current_media_path:
            return
        files = self.media_probe.get("external_subtitles") or []
        idx = row.get_selected()
        choice = "" if idx == 0 or idx > len(files) else files[idx - 1]
        if choice == self._current_subtitle_path():
            return
        self._restart_media(subtitle=choice)

    def _on_media_audio_selected(self, row: Adw.ComboRow, _pspec) -> None:
        if self._syncing_subs or not self.media_probe:
            return
        idx = row.get_selected()
        current = self.media_prepare.get("audio_track")
        if idx == (current if current is not None else self._default_audio_index()):
            return
        self._restart_media(audio_track=idx)

    def _on_media_convert_toggled(self, row: Adw.SwitchRow, _pspec) -> None:
        if self._syncing_subs or bool(self.media_prepare.get("convert_audio")) == row.get_active():
            return
        self._restart_media(convert_audio=row.get_active())

    def _on_media_embed_toggled(self, row: Adw.SwitchRow, _pspec) -> None:
        if self._syncing_subs or bool(self.media_prepare.get("embed_subtitles")) == row.get_active():
            return
        self._restart_media(embed_subtitles=row.get_active())

    def _media_action(self, action: dict) -> None:
        def worker():
            resp = self.daemon.request({"cmd": "media_control", "action": action}, timeout=10.0)
            if isinstance(resp, dict) and resp.get("status") == "error":
                GLib.idle_add(self._show_error, resp.get("message", "The TV did not respond"))
            GLib.idle_add(self._schedule_media_poll)

        threading.Thread(target=worker, daemon=True).start()

    def _on_media_playpause(self) -> None:
        playing = self.media.get("state") in ("playing", "transitioning")
        self.media["state"] = "paused" if playing else "playing"
        self._apply_media_ui()
        self._media_action({"action": "pause" if playing else "resume"})

    def _on_media_seek_changed(self, scale: Gtk.Scale, _scroll, value: float) -> bool:
        self._seek_block_until = time.monotonic() + 3.0
        self.media_pos_label.set_label(self._fmt_time(max(0, value)))
        if self._seek_timer:
            GLib.source_remove(self._seek_timer)

        def fire():
            self._seek_timer = 0
            self._media_action({"action": "seek", "secs": int(max(0, scale.get_value()))})
            return False

        self._seek_timer = GLib.timeout_add(350, fire)
        return False

    def _schedule_media_poll(self) -> bool:
        if self._media_poll_busy:
            return False
        self._media_poll_busy = True

        def worker():
            resp = self.daemon.request({"cmd": "get_media_status"}, timeout=8.0)
            GLib.idle_add(self._apply_media_poll, resp)

        threading.Thread(target=worker, daemon=True).start()
        return False

    def _apply_media_poll(self, resp: dict | None) -> bool:
        self._media_poll_busy = False
        if isinstance(resp, dict) and resp.get("status") == "media_status":
            self.media = resp.get("media") or {"active": False}
            err = self.media.get("error")
            if not self.media.get("active") and err and err != self._last_media_error:
                self._last_media_error = err
                self._show_error(err)
            self._apply_media_ui()
        return False

    def _apply_media_ui(self) -> None:
        m = self.media
        if not m.get("active"):
            self.media_box.set_visible(False)
            return
        self.media_box.set_visible(True)
        state = m.get("state") or "unknown"
        where = m.get("renderer_name") or "TV"
        label = {
            "playing": "Playing",
            "paused": "Paused",
            "stopped": "Stopped",
            "transitioning": "Starting",
            "no_media": "Stopped",
        }.get(state, "Playing")
        self.media_row.set_title(GLib.markup_escape_text(m.get("title") or "Media"))
        preparing = m.get("prepare_progress")
        if preparing is not None:
            self.media_row.set_subtitle(GLib.markup_escape_text(f"Preparing for {where}… {preparing}%"))
        elif m.get("error"):
            self.media_row.set_subtitle(GLib.markup_escape_text(f"Lost contact with {where}"))
        else:
            self.media_row.set_subtitle(GLib.markup_escape_text(f"{label} on {where}"))
        mime = m.get("mime") or ""
        icon = {"audio": "audio-x-generic-symbolic", "image": "image-x-generic-symbolic"}.get(
            mime.split("/", 1)[0], "video-x-generic-symbolic"
        )
        self.media_icon.set_from_icon_name(icon)
        playing = state in ("playing", "transitioning")
        self.media_playpause_btn.set_icon_name(
            "media-playback-pause-symbolic" if playing else "media-playback-start-symbolic"
        )
        self.media_playpause_btn.set_tooltip_text("Pause" if playing else "Play")

        dur = m.get("duration_secs")
        pos = m.get("position_secs")
        self.media_seek_row.set_visible(not mime.startswith("image/"))
        self.media_seek.set_sensitive(bool(dur) and preparing is None)
        self.media_playpause_btn.set_sensitive(preparing is None)
        self.media_dur_label.set_label(self._fmt_time(dur))
        if time.monotonic() >= self._seek_block_until:
            self.media_seek.set_range(0, max(1, dur or 1))
            self.media_seek.set_value(pos or 0)
            self.media_pos_label.set_label(self._fmt_time(pos or 0))

        # Subtitle/track rows only describe the file this window started.
        same_file = bool(self.current_media_path) and os.path.splitext(
            os.path.basename(self.current_media_path)
        )[0] == m.get("title")
        probe = self.media_probe if same_file else None
        sub_files = (probe or {}).get("external_subtitles") or []
        self.media_subs_row.set_visible(bool(sub_files))
        settled = state != "transitioning" or preparing is not None
        self._syncing_subs = True
        if sub_files and settled:
            # Embedded subtitles are not sent as a file, so the choice made here is the truth.
            current = (
                os.path.basename(self._current_subtitle_path())
                if self.media_prepare.get("embed_subtitles")
                else m.get("subtitle")
            )
            names = [os.path.basename(p) for p in sub_files]
            idx = names.index(current) + 1 if current in names else 0
            if self.media_subs_row.get_selected() != idx:
                self.media_subs_row.set_selected(idx)
        # ffmpeg fixes: only with track information (ffprobe) and for videos
        audio = self._audio_tracks() if probe and mime.startswith("video/") else []
        self.media_audio_row.set_visible(len(audio) > 1)
        chosen = self.media_prepare.get("audio_track")
        chosen = chosen if chosen is not None else self._default_audio_index()
        if audio and self.media_audio_row.get_selected() != chosen:
            self.media_audio_row.set_selected(chosen)
        self.media_convert_row.set_visible(bool(audio))
        if audio:
            track = audio[min(chosen, len(audio) - 1)]
            if track.get("codec") in ("dts", "truehd", "mlp"):
                hint = f"{self._audio_desc(track)}: many TVs can't play it. No sound? Turn this on."
            else:
                hint = "No sound? Converts the audio to AAC first (takes a moment)"
            self.media_convert_row.set_subtitle(GLib.markup_escape_text(hint))
            self.media_convert_row.set_active(bool(self.media_prepare.get("convert_audio")))
        self.media_embed_row.set_visible(bool(audio) and bool(self._current_subtitle_path()))
        self.media_embed_row.set_active(bool(self.media_prepare.get("embed_subtitles")))
        self._syncing_subs = False
        self.media_tracks_row.set_visible(bool(probe) and bool(self.media_tracks_row.get_title()))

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

        self.ip_entry_row = Adw.EntryRow(title="Direct IP (e.g. 192.168.1.50:7250 or :8009)")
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
            status = self.daemon.request({"cmd": "get_status"}, timeout=2.0)
            state = (status.get("state") or {}).get("state") if isinstance(status, dict) else None
            if state in ("streaming", "paused", "connecting_transport", "negotiating_rtsp"):
                # Mid-cast: show the known TVs; a Wi-Fi Direct search would disturb the stream
                devs = self.daemon.request({"cmd": "list_devices"}, timeout=3.0)
                GLib.idle_add(self._apply_bootstrap, diag, mons, devs)
                return
            # Start from an empty list: TVs found in an earlier session may be gone by now
            GLib.idle_add(self._apply_bootstrap, diag, mons, None)
            GLib.idle_add(self._set_scanning, True)
            scanned = self.daemon.request({"cmd": "start_scan", "duration_secs": 4}, timeout=20.0)
            GLib.idle_add(self._apply_scan_result, scanned)

        threading.Thread(target=worker, daemon=True).start()
        self._refresh_renderers()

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
        self._media_poll_tick += 1
        if self._media_poll_tick % 2 == 0:
            self._schedule_media_poll()
        if self._media_poll_tick % 12 == 1:  # every 6 s
            self._schedule_boostable_poll()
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
        self._refresh_renderers()

        def worker():
            self.daemon.ensure_running()
            resp = self.daemon.request({"cmd": "start_scan", "duration_secs": 4}, timeout=20.0)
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
                row.set_subtitle("Scanning local network (Miracast, Chromecast) and Wi-Fi Direct")
                row.add_prefix(Adw.Spinner())
            else:
                row.set_title("No Displays Found")
                row.set_subtitle("Make sure Screen Share, Miracast, or Chromecast is on the same network.")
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
                sub = "Chromecast · Local Network"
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
        return dev.get("protocol") in ("miracast_mice", "miracast_p2p", "direct_wfd", "chromecast")

    def _refresh_state_ui(self) -> None:
        st = self.state.get("state", "idle")
        streaming = self._is_streaming()
        connecting = self._is_connecting()

        # Display Mode switcher only appears while streaming (live mid-cast swaps);
        # before connecting, clicking Connect opens the 3-card mode chooser step.
        self.mode_group.set_visible(streaming)
        self.mode_group.set_title("Display Mode · switches live")
        self.res_row.set_subtitle("Applies on next connection" if streaming else "")
        self.freeze_row.set_visible(streaming)
        self.blank_row.set_visible(streaming)

        if isinstance(self.telemetry, dict):
            self._syncing_widgets = True
            self.freeze_row.set_active(bool(self.telemetry.get("freeze_frame", False)))
            self.blank_row.set_active(bool(self.telemetry.get("blank_screen", False)))
            self._syncing_widgets = False

        if st != "error":
            self._dismissed_daemon_error = None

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
            msg = self.state.get("message", "Unknown error")
            if msg != self._dismissed_daemon_error:
                self._show_error(msg)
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

    def _dismiss_error(self) -> None:
        if self.state.get("state") == "error":
            self._dismissed_daemon_error = self.state.get("message") or self.daemon_error
            threading.Thread(
                target=lambda: self.daemon.request({"cmd": "disconnect"}, timeout=5.0),
                daemon=True,
            ).start()
        self._clear_error()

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
        self._open_mode_picker(sel)

    def _open_mode_picker(self, device: dict) -> None:
        """Second step: 3 horizontal symbolic cards (Extend / Mirror / Single App)."""
        dev_name = device.get("name") or device.get("ip") or "Display"
        dlg = Adw.Window(
            transient_for=self,
            modal=True,
            resizable=False,
            title=f"Cast to {dev_name}",
        )
        dlg.set_default_size(680, 290)

        key_ctrl = Gtk.EventControllerKey()
        key_ctrl.connect(
            "key-pressed",
            lambda _c, keyval, _kc, _st: (dlg.close(), True)[1]
            if keyval == Gdk.KEY_Escape
            else False,
        )
        dlg.add_controller(key_ctrl)

        toolbar = Adw.ToolbarView()
        header = Adw.HeaderBar()
        header.set_show_end_title_buttons(True)
        header.set_title_widget(
            Adw.WindowTitle(
                title=f"Cast to {dev_name}",
                subtitle="Choose how to display your screen",
            )
        )
        toolbar.add_top_bar(header)

        outer = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=16)
        outer.set_margin_top(14)
        outer.set_margin_bottom(18)
        outer.set_margin_start(18)
        outer.set_margin_end(18)

        row = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=14)
        row.set_homogeneous(True)
        row.set_hexpand(True)

        options = [
            ("extend", "Extend", "Second display"),
            ("mirror", "Mirror", "Same screen"),
            ("present_window", "Single App", "Share one window"),
        ]
        for mode_key, title, subtitle in options:
            inner = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8)
            inner.set_halign(Gtk.Align.CENTER)

            pic = Gtk.Picture.new_for_paintable(build_mode_svg_texture(mode_key))
            pic.set_size_request(160, 96)
            pic.set_content_fit(Gtk.ContentFit.CONTAIN)
            pic.set_can_shrink(True)
            inner.append(pic)

            t_lbl = Gtk.Label(label=title)
            t_lbl.add_css_class("mode-picker-title")
            inner.append(t_lbl)

            s_lbl = Gtk.Label(label=subtitle)
            s_lbl.add_css_class("mode-picker-subtitle")
            inner.append(s_lbl)

            card = Gtk.Button(child=inner)
            card.add_css_class("flat")
            card.add_css_class("mode-picker-card")
            card.set_hexpand(True)
            card.connect(
                "clicked",
                lambda _b, m=mode_key: (
                    dlg.close(),
                    self._set_mode_ui(m),
                    self._start_connect(device),
                ),
            )
            row.append(card)

        outer.append(row)

        cancel_btn = Gtk.Button(label="Cancel")
        cancel_btn.add_css_class("pill")
        cancel_btn.set_halign(Gtk.Align.CENTER)
        cancel_btn.set_size_request(120, -1)
        cancel_btn.connect("clicked", lambda _b: dlg.close())
        outer.append(cancel_btn)

        toolbar.set_content(outer)
        dlg.set_content(toolbar)
        dlg.present()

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
        is_cc = port == 8009
        dev = {
            "id": f"chromecast:{ip}:{port}" if is_cc else f"direct:{ip}:{port}",
            "name": f"Chromecast ({ip})" if is_cc else f"TV ({ip})",
            "protocol": "chromecast" if is_cc else "direct_wfd",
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
        self._open_mode_picker(dev)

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
            flags=Gio.ApplicationFlags.HANDLES_COMMAND_LINE,
        )
        self.window: CorpetiCastWindow | None = None
        self.add_main_option(
            "choose-file",
            0,
            GLib.OptionFlags.NONE,
            GLib.OptionArg.NONE,
            "Open the file chooser to play a file on the TV",
            None,
        )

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

    def do_command_line(self, cmdline: Gio.ApplicationCommandLine) -> int:
        """Also runs in the first instance when the app is launched again (Open With, extension)."""
        self.activate()
        paths = []
        for arg in cmdline.get_arguments()[1:]:
            if arg.startswith("-"):
                continue
            path = cmdline.create_file_for_arg(arg).get_path()
            if path:
                paths.append(path)
        if paths:
            self.window.open_paths(paths)
        elif cmdline.get_options_dict().contains("choose-file"):
            self.window.choose_file()
        return 0


def main() -> int:
    app = CorpetiCastApp()
    return app.run(sys.argv)


if __name__ == "__main__":
    raise SystemExit(main())
