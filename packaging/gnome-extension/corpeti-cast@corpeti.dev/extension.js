// Corpeti Cast — Minimal GNOME Shell 45–52 Quick Settings Menu (Apple AirPlay Control Center style)
// Clean menu: Device list · Extend / Mirror / Window · Settings (default 1080p60).
// Compliant with extensions.gnome.org (EGO) lifecycle & cancellable subprocess guidelines.

import Gio from 'gi://Gio';
import GObject from 'gi://GObject';
import GLib from 'gi://GLib';

import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';
import * as QuickSettings from 'resource:///org/gnome/shell/ui/quickSettings.js';

const PROJECT_URL = 'https://github.com/joan-mp/corpeti-cast';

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
        this._cancellable = new Gio.Cancellable();

        this.menu.setHeader('video-display-symbolic', 'Screen Cast', 'Corpeti Cast');

        // 1. Discovered Miracast displays
        this._devicesSection = new PopupMenu.PopupMenuSection();
        this.menu.addMenuItem(this._devicesSection);
        this._renderDevices([]);

        // 2. Display mode: Extend / Mirror / Window (live-switches mid-cast with zero disconnect!)
        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());
        this._extendItem = this.menu.addAction('Extend', () => this._selectMode('extend'));
        this._mirrorItem = this.menu.addAction('Mirror', () => this._selectMode('mirror'));
        this._windowItem = this.menu.addAction('Window', () => this._selectMode('window'));
        this._syncModeMarks();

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

        this.menu.addAction('Play a File on TV...', () => {
            const gui = resolveBin('corpeti-cast-gui');
            if (!gui)
                return;
            try {
                Gio.Subprocess.new([gui, '--choose-file'], Gio.SubprocessFlags.NONE);
            } catch (_e) {
                // GUI not launchable
            }
        });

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

    _setConnectedState(active, subtitle) {
        if (this._destroyed)
            return;
        this._isActive = active;
        this.checked = active;
        this.subtitle = subtitle;
        this._disconnectItem.visible = active;
        if (this._indicatorIcon)
            this._indicatorIcon.visible = active;
    }

    _selectMode(mode) {
        this._castMode = mode;
        this._syncModeMarks();
        const cli = resolveBin('corpeti-cast');
        if (!cli)
            return;
        // Always send the live mode switch to corpeti-castd (never gate on stale local
        // flags): if a cast is active it switches immediately with zero disconnect; if
        // idle the daemon ignores it and the chosen mode applies on next connect.
        runAsync([cli, 'mode', mode], this._cancellable).then(() => {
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
            this._devicesSection.addAction(label, () => {
                const cli = resolveBin('corpeti-cast');
                if (!cli) {
                    this._renderMissingBackend();
                    return;
                }
                this._setConnectedState(true, 'Connecting...');
                runAsync([
                    cli, 'cast', target,
                    '--mode', this._castMode,
                    '--width', '1920',
                    '--height', '1080',
                    '--fps', '60',
                    '--audio', 'tv',
                ], this._cancellable).then(() => {
                    if (!this._destroyed)
                        this._syncStatus();
                });
            });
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
        this._toggle = null;
        this._indicator = null;
        super.destroy();
    }
});

export default class CorpetiCastExtension extends Extension {
    enable() {
        this._indicator = new CorpetiCastIndicator();
        Main.panel.statusArea.quickSettings.addExternalIndicator(this._indicator);
    }

    disable() {
        this._indicator?.destroy();
        this._indicator = null;
    }
}
