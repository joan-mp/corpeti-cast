// Corpeti Cast — Minimal GNOME Shell 45–52 Quick Settings Menu (Apple AirPlay Control Center style)
// Clean menu: Device list · Extend / Mirror / Window · Settings (default 1080p60).

import Gio from 'gi://Gio';
import GObject from 'gi://GObject';
import GLib from 'gi://GLib';

import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';
import * as QuickSettings from 'resource:///org/gnome/shell/ui/quickSettings.js';

const BIN_DIR = `${GLib.get_home_dir()}/.local/bin`;
const CLI_BIN = `${BIN_DIR}/corpeti-cast`;
const GUI_BIN = `${BIN_DIR}/corpeti-cast-gui`;

function runAsync(argv) {
    try {
        const proc = Gio.Subprocess.new(
            argv,
            Gio.SubprocessFlags.STDOUT_PIPE | Gio.SubprocessFlags.STDERR_PIPE
        );
        return new Promise((resolve) => {
            proc.communicate_utf8_async(null, null, (p, res) => {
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

        // 3. Settings (opens full Corpeti Cast GUI) + conditional Disconnect when active
        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());
        this._disconnectItem = this.menu.addAction('Disconnect', () => {
            runAsync([CLI_BIN, 'stop']).then(() => this._setConnectedState(false, 'Off'));
        });
        this._disconnectItem.visible = false;

        this.menu.addAction('Settings...', () => {
            try {
                Gio.Subprocess.new([GUI_BIN], Gio.SubprocessFlags.NONE);
            } catch (_e) {
                GLib.spawn_command_line_async('corpeti-cast-gui');
            }
        });

        // Auto-sync status whenever the menu opens; only scan when idle or empty so switching modes mid-cast is instant
        this.menu.connect('open-state-changed', (_menu, isOpen) => {
            if (isOpen) {
                this._syncStatus();
                if (!this._isActive || !this._hasDevices) {
                    this._scanDevices();
                }
            }
        });

        // Clicking the pill stops an active cast, or opens the picker when idle
        this.connect('clicked', () => {
            if (this._isActive) {
                runAsync([CLI_BIN, 'stop']).then(() => this._setConnectedState(false, 'Off'));
            } else {
                this.menu.open();
            }
        });

        this._syncStatus();
        this._pollId = GLib.timeout_add_seconds(GLib.PRIORITY_DEFAULT, 5, () => {
            this._syncStatus();
            return GLib.SOURCE_CONTINUE;
        });
    }

    destroy() {
        if (this._pollId) {
            GLib.source_remove(this._pollId);
            this._pollId = 0;
        }
        super.destroy();
    }

    _setConnectedState(active, subtitle) {
        this._isActive = active;
        this.checked = active;
        this.subtitle = subtitle;
        this._disconnectItem.visible = active;
        if (this._indicatorIcon) {
            this._indicatorIcon.visible = active;
        }
    }

    _selectMode(mode) {
        this._castMode = mode;
        this._syncModeMarks();
        // Always send the live mode switch to corpeti-castd (never gate on stale local
        // checked/mode flags): if a cast is active it switches immediately with zero
        // disconnect; if idle the daemon simply ignores it and the choice applies on connect.
        runAsync([CLI_BIN, 'mode', mode]).then(() => this._syncStatus());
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
        const out = await runAsync([CLI_BIN, 'status', '--json']);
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
            if (st && (st.state === 'streaming' || st.state === 'paused')) {
                this._setConnectedState(true, st.device_name || 'Connected');
            } else if (st && (st.state === 'connecting_transport' || st.state === 'negotiating_rtsp')) {
                this._setConnectedState(true, 'Connecting...');
            } else {
                this._setConnectedState(false, 'Off');
            }
        } catch (_e) {
            // Daemon unreachable or idle
        }
    }

    async _scanDevices() {
        this._devicesSection.removeAll();
        const scanningItem = new PopupMenu.PopupMenuItem('Searching...', {reactive: false});
        this._devicesSection.addMenuItem(scanningItem);

        const out = await runAsync([CLI_BIN, 'scan', '--duration', '3', '--json']);
        let devices = [];
        try {
            devices = JSON.parse(out.trim());
        } catch (_e) {
            devices = [];
        }
        const connectable = (devices || []).filter(
            (d) => d.protocol === 'miracast_mice' || d.protocol === 'miracast_p2p' || d.protocol === 'direct_wfd'
        );
        this._renderDevices(connectable);
    }

    _renderDevices(devices) {
        this._devicesSection.removeAll();
        this._hasDevices = Boolean(devices && devices.length > 0);
        if (!devices || devices.length === 0) {
            const empty = new PopupMenu.PopupMenuItem('No displays found', {reactive: false});
            this._devicesSection.addMenuItem(empty);
            return;
        }
        for (const dev of devices) {
            const label = dev.name || dev.id;
            const target = dev.ip ? `${dev.ip}:${dev.port}` : dev.id;
            this._devicesSection.addAction(label, () => {
                this._setConnectedState(true, `Connecting...`);
                runAsync([
                    CLI_BIN, 'cast', target,
                    '--mode', this._castMode,
                    '--width', '1920',
                    '--height', '1080',
                    '--fps', '60',
                    '--audio', 'tv',
                ]).then(() => this._syncStatus());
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
        this.quickSettingsItems.forEach(item => item.destroy());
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
