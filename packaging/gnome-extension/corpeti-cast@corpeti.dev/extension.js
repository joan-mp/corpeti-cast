// Corpeti Cast — Minimal GNOME Shell 45–52 Quick Settings Menu (Apple AirPlay Control Center style)
// Idle menu: discovered displays + Settings. Selecting a display opens a centered 3-card symbolic
// picker (Extend / Mirror / Single App). Single App opens a clean native live-thumbnail window
// grid backed by Mutter ScreenCast RecordWindow (zero XDG Portal popup). While casting,
// Extend / Mirror / Window appear inline for instant zero-disconnect live mode switching.
// Compliant with extensions.gnome.org (EGO) lifecycle & cancellable subprocess guidelines.

import Clutter from 'gi://Clutter';
import Gio from 'gi://Gio';
import GObject from 'gi://GObject';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import Pango from 'gi://Pango';
import Shell from 'gi://Shell';
import St from 'gi://St';

import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Dialog from 'resource:///org/gnome/shell/ui/dialog.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as ModalDialog from 'resource:///org/gnome/shell/ui/modalDialog.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';
import * as QuickSettings from 'resource:///org/gnome/shell/ui/quickSettings.js';

const PROJECT_URL = 'https://github.com/joan-mp/corpeti-cast';

const SHELL_DBUS_NAME = 'dev.corpeti.Cast.Shell';
const SHELL_DBUS_PATH = '/dev/corpeti/Cast/Shell';
const SHELL_DBUS_IFACE = `
<node>
  <interface name="dev.corpeti.Cast.Shell">
    <method name="PickWindow">
      <arg type="s" direction="in" name="device_label"/>
      <arg type="t" direction="out" name="window_id"/>
    </method>
  </interface>
</node>`;

function makeVerticalBox(props = {}) {
    const box = new St.BoxLayout(props);
    if ('orientation' in box)
        box.orientation = Clutter.Orientation.VERTICAL;
    else
        box.vertical = true;
    return box;
}

function resolveBin(name) {
    const inPath = GLib.find_program_in_path(name);
    if (inPath)
        return inPath;
    const local = GLib.build_filenamev([GLib.get_home_dir(), '.local', 'bin', name]);
    if (GLib.file_test(local, GLib.FileTest.IS_EXECUTABLE))
        return local;
    return null;
}

function runAsync(argv, cancellable) {
    try {
        const proc = Gio.Subprocess.new(
            argv,
            Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_PIPE
        );
        return new Promise((resolve) => {
            proc.communicate_utf8_async(null, cancellable, (p, res) => {
                try {
                    const [, stdout] = p.communicate_utf8_finish(res);
                    resolve(stdout ?? '');
                } catch (_e) {
                    resolve('');
                }
            });
        });
    } catch (_e) {
        return Promise.resolve('');
    }
}

// ── HiDPI Cairo symbolic artwork for the 3 cast mode cards (160×96 logical canvas) ──

function roundedRect(cr, x, y, w, h, r) {
    const radius = Math.min(r, w / 2, h / 2);
    cr.newSubPath();
    cr.arc(x + w - radius, y + radius, radius, -Math.PI / 2, 0);
    cr.arc(x + w - radius, y + h - radius, radius, 0, Math.PI / 2);
    cr.arc(x + radius, y + h - radius, radius, Math.PI / 2, Math.PI);
    cr.arc(x + radius, y + radius, radius, Math.PI, Math.PI * 1.5);
    cr.closePath();
}

function drawCenteredText(cr, cx, cy, size, text, r, g, b, a) {
    cr.selectFontFace('Sans', 0, 1);
    cr.setFontSize(size);
    const ext = cr.textExtents(text);
    cr.setSourceRGBA(r, g, b, a);
    cr.moveTo(cx - ext.width / 2 - ext.xBearing, cy - ext.height / 2 - ext.yBearing);
    cr.showText(text);
}

function paintModeArtwork(area, mode) {
    const cr = area.get_context();
    const [width, height] = area.get_surface_size();
    if (width <= 0 || height <= 0) {
        cr.$dispose();
        return;
    }

    const fg = area.get_theme_node().get_foreground_color();
    const r = fg.red / 255;
    const g = fg.green / 255;
    const b = fg.blue / 255;

    cr.scale(width / 160, height / 96);
    cr.setLineCap(1);  // CAIRO_LINE_CAP_ROUND
    cr.setLineJoin(1); // CAIRO_LINE_JOIN_ROUND

    if (mode === 'extend') {
        // Screen 1 (left, softer)
        roundedRect(cr, 14, 22, 58, 42, 7);
        cr.setSourceRGBA(r, g, b, 0.06);
        cr.fillPreserve();
        cr.setSourceRGBA(r, g, b, 0.56);
        cr.setLineWidth(3.2);
        cr.stroke();
        cr.moveTo(33, 72);
        cr.lineTo(53, 72);
        cr.stroke();
        drawCenteredText(cr, 43, 43, 18, '1', r, g, b, 0.65);

        // Screen 2 (right, primary focus)
        roundedRect(cr, 84, 18, 62, 46, 7);
        cr.setSourceRGBA(r, g, b, 0.12);
        cr.fillPreserve();
        cr.setSourceRGBA(r, g, b, 0.94);
        cr.setLineWidth(3.2);
        cr.stroke();
        cr.moveTo(104, 72);
        cr.lineTo(126, 72);
        cr.stroke();
        drawCenteredText(cr, 115, 41, 19, '2', r, g, b, 0.96);
    } else if (mode === 'mirror') {
        // Back overlapping screen (top-left)
        roundedRect(cr, 34, 14, 68, 48, 8);
        cr.setSourceRGBA(r, g, b, 0.06);
        cr.fillPreserve();
        cr.setSourceRGBA(r, g, b, 0.48);
        cr.setLineWidth(3.2);
        cr.stroke();

        // Clear overlapped region so front display masks cleanly on any theme/hover surface
        roundedRect(cr, 56, 28, 68, 48, 8);
        cr.setOperator(0); // CAIRO_OPERATOR_CLEAR
        cr.fillPreserve();
        cr.setOperator(2); // CAIRO_OPERATOR_OVER
        cr.setSourceRGBA(r, g, b, 0.12);
        cr.fillPreserve();
        cr.setSourceRGBA(r, g, b, 0.94);
        cr.setLineWidth(3.2);
        cr.stroke();

        // Minimal duplicate "=" bars centered inside front display
        cr.setSourceRGBA(r, g, b, 0.92);
        cr.setLineWidth(3.4);
        cr.moveTo(81, 47.5);
        cr.lineTo(99, 47.5);
        cr.moveTo(81, 56.5);
        cr.lineTo(99, 56.5);
        cr.stroke();
    } else {
        // Single App: crisp symbolic application window
        roundedRect(cr, 38, 16, 84, 62, 9);
        cr.setSourceRGBA(r, g, b, 0.10);
        cr.fillPreserve();
        cr.setSourceRGBA(r, g, b, 0.94);
        cr.setLineWidth(3.2);
        cr.stroke();

        // Headerbar divider
        cr.setSourceRGBA(r, g, b, 0.85);
        cr.setLineWidth(2.6);
        cr.moveTo(39.5, 32);
        cr.lineTo(120.5, 32);
        cr.stroke();

        // Single close dot on top-right
        cr.setSourceRGBA(r, g, b, 0.90);
        cr.arc(112, 24, 2.4, 0, Math.PI * 2);
        cr.fill();

        // Clean inner window block
        roundedRect(cr, 52, 43, 56, 23, 4);
        cr.setSourceRGBA(r, g, b, 0.22);
        cr.fill();
    }

    cr.$dispose();
}

// ── Live window collection for the Single-App thumbnail picker ──

function collectCastableWindows() {
    const tracker = Shell.WindowTracker.get_default();
    const seen = new Set();
    const items = [];

    for (const actor of global.get_window_actors()) {
        const win = actor.get_meta_window?.();
        if (!win)
            continue;
        if (win.is_skip_taskbar() || win.get_window_type() !== Meta.WindowType.NORMAL)
            continue;
        const id = win.get_id();
        if (!id || seen.has(id))
            continue;
        seen.add(id);

        const app = tracker.get_window_app(win);
        const appName = app?.get_name() || win.get_wm_class() || '';
        const title = (win.get_title() || '').trim() || appName || 'Untitled Window';
        items.push({
            id,
            win,
            actor,
            app,
            appName,
            title,
            minimized: Boolean(win.minimized),
            userTime: win.get_user_time?.() ?? 0,
        });
    }

    // Active / non-minimized windows first, ordered by most recently interacted
    items.sort((a, b) => {
        if (a.minimized !== b.minimized)
            return a.minimized ? 1 : -1;
        return b.userTime - a.userTime;
    });

    return items;
}

const CorpetiModeDialog = GObject.registerClass(
class CorpetiModeDialog extends ModalDialog.ModalDialog {
    _init(deviceLabel, onSelect) {
        super._init({styleClass: 'corpeti-mode-dialog'});
        this._onSelect = onSelect;

        const content = new Dialog.MessageDialogContent({
            title: `Cast to ${deviceLabel}`,
            description: 'Choose how to display your screen',
        });

        const row = new St.BoxLayout({
            style_class: 'corpeti-mode-row',
            x_align: Clutter.ActorAlign.CENTER,
            x_expand: true,
        });

        const options = [
            {mode: 'extend', title: 'Extend', subtitle: 'Second display'},
            {mode: 'mirror', title: 'Mirror', subtitle: 'Same screen'},
            {mode: 'window', title: 'Single App', subtitle: 'Share one window'},
        ];

        for (const opt of options) {
            const inner = makeVerticalBox({
                style_class: 'corpeti-mode-card-inner',
                x_align: Clutter.ActorAlign.CENTER,
            });

            const art = new St.DrawingArea({
                style_class: 'corpeti-mode-art',
                width: 160,
                height: 96,
                x_align: Clutter.ActorAlign.CENTER,
            });
            art.connect('repaint', (area) => paintModeArtwork(area, opt.mode));
            inner.add_child(art);

            inner.add_child(new St.Label({
                style_class: 'corpeti-mode-title',
                text: opt.title,
                x_align: Clutter.ActorAlign.CENTER,
            }));

            inner.add_child(new St.Label({
                style_class: 'corpeti-mode-subtitle',
                text: opt.subtitle,
                x_align: Clutter.ActorAlign.CENTER,
            }));

            const card = new St.Button({
                style_class: 'corpeti-mode-card',
                can_focus: true,
                x_expand: true,
                child: inner,
            });
            card.connect('clicked', () => {
                const cb = this._onSelect;
                this._onSelect = null;
                if (opt.mode === 'window')
                    this._shouldFadeOut = false;
                this.close();
                if (cb)
                    cb(opt.mode);
            });
            row.add_child(card);
        }

        content.add_child(row);
        this.contentLayout.add_child(content);

        this.addButton({
            label: 'Cancel',
            action: () => this.close(),
            key: Clutter.KEY_Escape,
        });
    }
});

const CorpetiWindowDialog = GObject.registerClass(
class CorpetiWindowDialog extends ModalDialog.ModalDialog {
    _init(deviceLabel, onPick, onBack) {
        super._init({styleClass: 'corpeti-window-dialog'});
        this._onPick = onPick;
        this._onBack = onBack;

        const title = deviceLabel ? `Cast a Window to ${deviceLabel}` : 'Choose a Window';
        const content = new Dialog.MessageDialogContent({
            title,
            description: 'Only the selected window will appear on the TV',
        });

        const windows = collectCastableWindows();
        if (windows.length === 0) {
            content.add_child(new St.Label({
                style_class: 'corpeti-window-empty',
                text: 'No open windows found to cast.',
                x_align: Clutter.ActorAlign.CENTER,
            }));
        } else {
            const grid = makeVerticalBox({
                style_class: 'corpeti-window-grid',
                x_expand: true,
            });

            const columns = 3;
            for (let i = 0; i < windows.length; i += columns) {
                const row = new St.BoxLayout({
                    style_class: 'corpeti-window-row',
                    x_align: Clutter.ActorAlign.CENTER,
                    x_expand: true,
                });
                const slice = windows.slice(i, i + columns);
                for (const item of slice)
                    row.add_child(this._buildWindowCard(item));
                grid.add_child(row);
            }

            const scroll = new St.ScrollView({
                style_class: 'corpeti-window-scroll',
                hscrollbar_policy: St.PolicyType.NEVER,
                vscrollbar_policy: St.PolicyType.AUTOMATIC,
                overlay_scrollbars: true,
                x_expand: true,
            });
            if ('set_child' in scroll)
                scroll.set_child(grid);
            else
                scroll.add_actor(grid);

            content.add_child(scroll);
        }

        this.contentLayout.add_child(content);

        if (this._onBack) {
            this.addButton({
                label: 'Back',
                action: () => {
                    const cb = this._onBack;
                    this._onBack = null;
                    this._onPick = null;
                    this._shouldFadeOut = false;
                    this.close();
                    cb();
                },
            });
        }

        this.addButton({
            label: 'Cancel',
            action: () => this.close(),
            key: Clutter.KEY_Escape,
        });
    }

    _buildWindowCard(item) {
        const inner = makeVerticalBox({
            style_class: 'corpeti-win-card-inner',
            x_expand: true,
        });

        // Live GPU thumbnail preview inside a clean dark rounded 16:10 stage
        const preview = new St.Bin({
            style_class: 'corpeti-win-preview',
            x_align: Clutter.ActorAlign.CENTER,
            y_align: Clutter.ActorAlign.CENTER,
            clip_to_allocation: true,
        });

        const [aw, ah] = item.actor.get_size();
        if (aw > 16 && ah > 16) {
            const maxW = 186;
            const maxH = 112;
            const scale = Math.min(1.0, maxW / aw, maxH / ah);
            const clone = new Clutter.Clone({
                source: item.actor,
                width: Math.max(1, Math.round(aw * scale)),
                height: Math.max(1, Math.round(ah * scale)),
                x_align: Clutter.ActorAlign.CENTER,
                y_align: Clutter.ActorAlign.CENTER,
                x_expand: true,
                y_expand: true,
            });
            preview.set_child(clone);
        } else {
            const fallbackIcon = item.app
                ? item.app.create_icon_texture(48)
                : new St.Icon({icon_name: 'application-x-executable-symbolic', icon_size: 48});
            preview.set_child(fallbackIcon);
        }
        inner.add_child(preview);

        // Footer: crisp app icon + ellipsized window title (+ app name if distinct)
        const meta = new St.BoxLayout({
            style_class: 'corpeti-win-meta',
            x_expand: true,
            y_align: Clutter.ActorAlign.CENTER,
        });

        const icon = item.app
            ? item.app.create_icon_texture(22)
            : new St.Icon({icon_name: 'application-x-executable-symbolic', icon_size: 22});
        icon.set_y_align(Clutter.ActorAlign.CENTER);
        meta.add_child(icon);

        const texts = makeVerticalBox({
            style_class: 'corpeti-win-texts',
            x_expand: true,
            y_align: Clutter.ActorAlign.CENTER,
        });

        const titleLbl = new St.Label({
            style_class: 'corpeti-win-title',
            text: item.title,
            x_expand: true,
            x_align: Clutter.ActorAlign.START,
        });
        titleLbl.clutter_text.ellipsize = Pango.EllipsizeMode.END;
        texts.add_child(titleLbl);

        if (item.appName && item.appName.toLowerCase() !== item.title.toLowerCase()) {
            const appLbl = new St.Label({
                style_class: 'corpeti-win-app',
                text: item.appName,
                x_expand: true,
                x_align: Clutter.ActorAlign.START,
            });
            appLbl.clutter_text.ellipsize = Pango.EllipsizeMode.END;
            texts.add_child(appLbl);
        }

        meta.add_child(texts);
        inner.add_child(meta);

        const card = new St.Button({
            style_class: 'corpeti-win-card',
            can_focus: true,
            child: inner,
        });
        card.connect('clicked', () => {
            const cb = this._onPick;
            this._onPick = null;
            this._onBack = null;
            this.close();
            if (cb)
                cb(item.id);
        });
        return card;
    }
});

const CorpetiCastMenuToggle = GObject.registerClass(
class CorpetiCastMenuToggle extends QuickSettings.QuickMenuToggle {
    _init(indicatorIcon) {
        super._init({
            title: 'Screen Cast',
            subtitle: 'Off',
            iconName: 'video-display-symbolic',
            toggleMode: false,
        });

        this._indicatorIcon = indicatorIcon;
        this._castMode = 'extend';
        this._isActive = false;
        this._hasDevices = false;
        this._destroyed = false;
        this._activeDialog = null;
        this._cancellable = new Gio.Cancellable();

        this.menu.setHeader('video-display-symbolic', 'Screen Cast', 'Corpeti Cast');

        // 1. Discovered Miracast & Chromecast displays
        this._devicesSection = new PopupMenu.PopupMenuSection();
        this.menu.addMenuItem(this._devicesSection);
        this._renderDevices([]);

        // 2. Live display mode switcher (only shown while casting to swap modes mid-cast!)
        this._modesSeparator = new PopupMenu.PopupSeparatorMenuItem();
        this.menu.addMenuItem(this._modesSeparator);
        this._extendItem = this.menu.addAction('Extend', () => this._selectMode('extend'));
        this._mirrorItem = this.menu.addAction('Mirror', () => this._selectMode('mirror'));
        this._windowItem = this.menu.addAction('Window', () => this._selectMode('window'));
        this._syncModeMarks();
        this._setModeItemsVisible(false);

        // 3. Conditional Disconnect + Settings (opens native GTK4/libadwaita GUI)
        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());
        this._disconnectItem = this.menu.addAction('Disconnect', () => {
            const cli = resolveBin('corpeti-cast');
            if (!cli)
                return;
            runAsync([cli, 'stop'], this._cancellable).then(() => {
                if (!this._destroyed)
                    this._setConnectedState(false, 'Off');
            });
        });
        this._disconnectItem.visible = false;

        this.menu.addAction('Settings...', () => {
            const gui = resolveBin('corpeti-cast-gui');
            if (gui) {
                try {
                    Gio.Subprocess.new([gui], Gio.SubprocessFlags.NONE);
                    return;
                } catch (_e) {
                    // Fall through to project URL if launch fails
                }
            }
            try {
                Gio.AppInfo.launch_default_for_uri(PROJECT_URL, null);
            } catch (_e) {
                // Ignore if no browser handler is registered
            }
        });

        // Auto-sync status whenever the menu opens; only scan when idle or empty so mode swaps are instant
        this._menuOpenId = this.menu.connect('open-state-changed', (_menu, isOpen) => {
            if (isOpen && !this._destroyed) {
                this._syncStatus();
                if (!this._isActive || !this._hasDevices)
                    this._scanDevices();
            }
        });

        // Clicking the pill stops an active cast, or opens the picker when idle
        this._clickedId = this.connect('clicked', () => {
            if (this._isActive) {
                const cli = resolveBin('corpeti-cast');
                if (cli) {
                    runAsync([cli, 'stop'], this._cancellable).then(() => {
                        if (!this._destroyed)
                            this._setConnectedState(false, 'Off');
                    });
                }
            } else {
                this.menu.open();
            }
        });

        this._syncStatus();
        this._pollId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, 5, () => {
            if (this._destroyed)
                return GLib.SOURCE_REMOVE;
            this._syncStatus();
            return GLib.SOURCE_CONTINUE;
        });
    }

    destroy() {
        this._destroyed = true;
        this._closeActiveDialog();
        if (this._cancellable) {
            this._cancellable.cancel();
            this._cancellable = null;
        }
        if (this._pollId) {
            GLib.source_remove(this._pollId);
            this._pollId = 0;
        }
        if (this._menuOpenId) {
            this.menu.disconnect(this._menuOpenId);
            this._menuOpenId = 0;
        }
        if (this._clickedId) {
            this.disconnect(this._clickedId);
            this._clickedId = 0;
        }
        this._indicatorIcon = null;
        super.destroy();
    }

    _closeActiveDialog() {
        if (this._activeDialog) {
            this._activeDialog.close();
            this._activeDialog = null;
        }
    }

    _presentDialog(dialog) {
        this._closeActiveDialog();
        dialog.connect('closed', () => {
            if (this._activeDialog === dialog)
                this._activeDialog = null;
        });
        this._activeDialog = dialog;
        dialog.open();
    }

    _setModeItemsVisible(visible) {
        this._modesSeparator.visible = visible;
        this._extendItem.visible = visible;
        this._mirrorItem.visible = visible;
        this._windowItem.visible = visible;
    }

    _setConnectedState(active, subtitle) {
        if (this._destroyed)
            return;
        this._isActive = active;
        this.checked = active;
        this.subtitle = subtitle;
        this._disconnectItem.visible = active;
        this._setModeItemsVisible(active);
        if (this._indicatorIcon)
            this._indicatorIcon.visible = active;
    }

    _selectMode(mode, windowId = null) {
        if (mode === 'window' && windowId === null) {
            this.menu.close(true);
            Main.panel.statusArea.quickSettings?.menu?.close(true);
            this._openWindowPicker(this.subtitle || '', null, false);
            return;
        }
        this._castMode = mode;
        this._syncModeMarks();
        const cli = resolveBin('corpeti-cast');
        if (!cli)
            return;
        const argv = [cli, 'mode', mode];
        if (mode === 'window' && windowId !== null)
            argv.push('--window-id', String(windowId));
        runAsync(argv, this._cancellable).then(() => {
            if (!this._destroyed)
                this._syncStatus();
        });
    }

    _syncModeMarks() {
        this._extendItem.setOrnament(
            this._castMode === 'extend' ? PopupMenu.Ornament.DOT : PopupMenu.Ornament.NONE
        );
        this._mirrorItem.setOrnament(
            this._castMode === 'mirror' ? PopupMenu.Ornament.DOT : PopupMenu.Ornament.NONE
        );
        this._windowItem.setOrnament(
            this._castMode === 'window' ? PopupMenu.Ornament.DOT : PopupMenu.Ornament.NONE
        );
    }

    _openModePicker(label, target) {
        this.menu.close(true);
        Main.panel.statusArea.quickSettings?.menu?.close(true);

        const dialog = new CorpetiModeDialog(label, (mode) => {
            if (this._destroyed)
                return;
            if (mode === 'window')
                this._openWindowPicker(label, target, true);
            else
                this._startCast(target, mode, null);
        });
        this._presentDialog(dialog);
    }

    _openWindowPicker(label, target, allowBack) {
        const onBack = allowBack && target
            ? () => {
                if (!this._destroyed)
                    this._openModePicker(label, target);
            }
            : null;
        const dialog = new CorpetiWindowDialog(
            label,
            (windowId) => {
                if (this._destroyed)
                    return;
                if (target)
                    this._startCast(target, 'window', windowId);
                else
                    this._selectMode('window', windowId);
            },
            onBack
        );
        this._presentDialog(dialog);
    }

    _startCast(target, mode, windowId = null) {
        const cli = resolveBin('corpeti-cast');
        if (!cli) {
            this._renderMissingBackend();
            return;
        }
        this._castMode = mode;
        this._syncModeMarks();
        this._setConnectedState(true, 'Connecting...');
        const argv = [
            cli, 'cast', target,
            '--mode', mode,
            '--width', '1920',
            '--height', '1080',
            '--fps', '60',
            '--audio', 'tv',
        ];
        if (mode === 'window' && windowId !== null)
            argv.push('--window-id', String(windowId));
        runAsync(argv, this._cancellable).then(() => {
            if (!this._destroyed)
                this._syncStatus();
        });
    }

    async _syncStatus() {
        const cli = resolveBin('corpeti-cast');
        if (!cli) {
            this._setConnectedState(false, 'Not installed');
            return;
        }
        const out = await runAsync([cli, 'status', '--json'], this._cancellable);
        if (this._destroyed)
            return;
        try {
            const parsed = JSON.parse(out.trim());
            const st = parsed?.state;
            const isActive = Boolean(
                st && (
                    st.state === 'streaming' ||
                    st.state === 'paused' ||
                    st.state === 'connecting_transport' ||
                    st.state === 'negotiating_rtsp'
                )
            );
            if (isActive) {
                const dm = parsed?.config?.display_mode?.type;
                if (dm === 'extend' || dm === 'mirror') {
                    this._castMode = dm;
                    this._syncModeMarks();
                } else if (dm === 'present_window') {
                    this._castMode = 'window';
                    this._syncModeMarks();
                }
            }
            if (st && (st.state === 'streaming' || st.state === 'paused'))
                this._setConnectedState(true, st.device_name || 'Connected');
            else if (st && (st.state === 'connecting_transport' || st.state === 'negotiating_rtsp'))
                this._setConnectedState(true, 'Connecting...');
            else
                this._setConnectedState(false, 'Off');
        } catch (_e) {
            // Daemon unreachable or idle
        }
    }

    async _scanDevices() {
        const cli = resolveBin('corpeti-cast');
        if (!cli) {
            this._renderMissingBackend();
            return;
        }

        this._devicesSection.removeAll();
        const scanningItem = new PopupMenu.PopupMenuItem('Searching...', {reactive: false});
        this._devicesSection.addMenuItem(scanningItem);

        const out = await runAsync([cli, 'scan', '--duration', '3', '--json'], this._cancellable);
        if (this._destroyed)
            return;
        let devices = [];
        try {
            devices = JSON.parse(out.trim());
        } catch (_e) {
            devices = [];
        }
        const connectable = (devices || []).filter(
            (d) =>
                d.protocol === 'miracast_mice' ||
                d.protocol === 'miracast_p2p' ||
                d.protocol === 'direct_wfd' ||
                d.protocol === 'chromecast'
        );
        this._renderDevices(connectable);
    }

    _renderMissingBackend() {
        if (this._destroyed)
            return;
        this._devicesSection.removeAll();
        this._hasDevices = false;
        const info = new PopupMenu.PopupMenuItem('corpeti-cast is not installed', {reactive: false});
        this._devicesSection.addMenuItem(info);
        this._devicesSection.addAction('Install Instructions...', () => {
            try {
                Gio.AppInfo.launch_default_for_uri(PROJECT_URL, null);
            } catch (_e) {
                // Ignore
            }
        });
    }

    _renderDevices(devices) {
        if (this._destroyed)
            return;
        this._devicesSection.removeAll();
        this._hasDevices = Boolean(devices && devices.length > 0);
        if (!devices || devices.length === 0) {
            const empty = new PopupMenu.PopupMenuItem('No displays found', {reactive: false});
            this._devicesSection.addMenuItem(empty);
            return;
        }
        for (const dev of devices) {
            const label = dev.name || dev.id;
            const target = dev.protocol === 'chromecast'
                ? dev.id
                : (dev.ip ? `${dev.ip}:${dev.port}` : dev.id);
            this._devicesSection.addAction(label, () => this._openModePicker(label, target));
        }
    }
});

const CorpetiCastIndicator = GObject.registerClass(
class CorpetiCastIndicator extends QuickSettings.SystemIndicator {
    _init() {
        super._init();
        this._indicator = this._addIndicator();
        this._indicator.icon_name = 'video-display-symbolic';
        this._indicator.visible = false;

        this._toggle = new CorpetiCastMenuToggle(this._indicator);
        this.quickSettingsItems.push(this._toggle);
    }

    destroy() {
        this.quickSettingsItems.forEach((item) => item.destroy());
        this.quickSettingsItems = [];
        super.destroy();
    }
});

class CorpetiShellDBus {
    constructor() {
        this._dialog = null;
        this._pending = null;
        this._dbusImpl = Gio.DBusExportedObject.wrapJSObject(SHELL_DBUS_IFACE, this);
        this._dbusImpl.export(Gio.DBus.session, SHELL_DBUS_PATH);
        this._ownerId = Gio.DBus.session.own_name(
            SHELL_DBUS_NAME,
            Gio.BusNameOwnerFlags.REPLACE,
            null,
            null
        );
    }

    _resolvePending(windowId) {
        const inv = this._pending;
        this._pending = null;
        if (inv) {
            try {
                inv.return_value(GLib.Variant.new('(t)', [windowId]));
            } catch (_e) {
                // Caller already disconnected
            }
        }
    }

    PickWindowAsync(params, invocation) {
        const [deviceLabel] = params;
        if (this._dialog) {
            this._dialog.close();
            this._dialog = null;
        }
        this._resolvePending(0);

        this._pending = invocation;
        const dialog = new CorpetiWindowDialog(
            deviceLabel || '',
            (windowId) => this._resolvePending(windowId),
            null
        );
        dialog.connect('closed', () => {
            if (this._dialog === dialog)
                this._dialog = null;
            this._resolvePending(0);
        });
        this._dialog = dialog;
        dialog.open();
    }

    destroy() {
        if (this._dialog) {
            this._dialog.close();
            this._dialog = null;
        }
        this._resolvePending(0);
        if (this._dbusImpl) {
            this._dbusImpl.unexport();
            this._dbusImpl = null;
        }
        if (this._ownerId) {
            Gio.DBus.session.unown_name(this._ownerId);
            this._ownerId = 0;
        }
    }
}

export default class CorpetiCastExtension extends Extension {
    enable() {
        this._shellDbus = new CorpetiShellDBus();
        this._indicator = new CorpetiCastIndicator();
        Main.panel.statusArea.quickSettings.addExternalIndicator(this._indicator);
    }

    disable() {
        if (this._shellDbus) {
            this._shellDbus.destroy();
            this._shellDbus = null;
        }
        if (this._indicator) {
            this._indicator.destroy();
            this._indicator = null;
        }
    }
}
