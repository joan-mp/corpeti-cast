// Corpeti Cast — Native GNOME Shell 45–52 Quick Settings Menu (Apple AirPlay Control Center style)
// Lists discovered Miracast TVs directly in the GNOME Quick Settings menu for 1-click Extend/Mirror/Audio/Disconnect!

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
        this._resPreset = '1080p60'; // '1080p60' | '720p60' | '1080p30'
        this.menu.setHeader('video-display-symbolic', 'Screen Cast', 'Corpeti Cast');

        // Dynamic section populated with discovered Miracast displays
        this._devicesSection = new PopupMenu.PopupMenuSection();
        this.menu.addMenuItem(this._devicesSection);
        this._renderDevices([]);

        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem('Mode'));
        this._extendItem = this.menu.addAction('Extend Display', () => {
            this._castMode = 'extend';
            this._syncMarks();
        });
        this._mirrorItem = this.menu.addAction('Mirror Display', () => {
            this._castMode = 'mirror';
            this._syncMarks();
        });

        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem('Quality'));
        this._res1080p60Item = this.menu.addAction('1080p 60 fps (Best)', () => {
            this._resPreset = '1080p60';
            this._syncMarks();
        });
        this._res720Item = this.menu.addAction('720p 60 fps (Ultra-Fast)', () => {
            this._resPreset = '720p60';
            this._syncMarks();
        });
        this._res1080Item = this.menu.addAction('1080p 30 fps (Compat)', () => {
            this._resPreset = '1080p30';
            this._syncMarks();
        });
        this._syncMarks();

        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem('Audio'));
        this.menu.addAction('Route Audio to TV', () => runAsync([CLI_BIN, 'audio', 'tv']));
        this.menu.addAction('Keep Local Speakers', () => runAsync([CLI_BIN, 'audio', 'local']));

        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());
        this.menu.addAction('Refresh Displays', () => this._scanDevices());
        this.menu.addAction('Open Corpeti Cast...', () => {
            try {
                Gio.Subprocess.new([GUI_BIN], Gio.SubprocessFlags.NONE);
            } catch (_e) {
                GLib.spawn_command_line_async('corpeti-cast-gui');
            }
        });
        this.menu.addAction('Display Settings...', () => {
            GLib.spawn_command_line_async('gnome-control-center display');
        });
        this._disconnectItem = this.menu.addAction('Disconnect', () => {
            runAsync([CLI_BIN, 'stop']).then(() => this._setConnectedState(false, 'Off'));
        });

        // Sync real daemon status & auto-scan whenever the menu opens
        this.menu.connect('open-state-changed', (_menu, isOpen) => {
            if (isOpen) {
                this._syncStatus();
                this._scanDevices();
            }
        });

        // Clicking the pill toggles off if active, or opens the display picker
        this.connect('clicked', () => {
            if (this.checked) {
                runAsync([CLI_BIN, 'stop']).then(() => this._setConnectedState(false, 'Off'));
            } else {
                this.menu.open();
            }
        });

        // Initial status sync + lightweight 5-second background sync so active casts from GUI/CLI show up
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
        this.checked = active;
        this.subtitle = subtitle;
        if (this._indicatorIcon) {
            this._indicatorIcon.visible = active;
        }
    }

    _syncMarks() {
        this._extendItem.setOrnament(
            this._castMode === 'extend' ? PopupMenu.Ornament.DOT : PopupMenu.Ornament.NONE
        );
        this._mirrorItem.setOrnament(
            this._castMode === 'mirror' ? PopupMenu.Ornament.DOT : PopupMenu.Ornament.NONE
        );
        this._res1080p60Item.setOrnament(
            this._resPreset === '1080p60' ? PopupMenu.Ornament.DOT : PopupMenu.Ornament.NONE
        );
        this._res720Item.setOrnament(
            this._resPreset === '720p60' ? PopupMenu.Ornament.DOT : PopupMenu.Ornament.NONE
        );
        this._res1080Item.setOrnament(
            this._resPreset === '1080p30' ? PopupMenu.Ornament.DOT : PopupMenu.Ornament.NONE
        );
    }

    async _syncStatus() {
        const out = await runAsync([CLI_BIN, 'status', '--json']);
        try {
            const parsed = JSON.parse(out.trim());
            const st = parsed?.state;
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
        const scanningItem = new PopupMenu.PopupMenuItem('Searching for displays...', {reactive: false});
        this._devicesSection.addMenuItem(scanningItem);

        const out = await runAsync([CLI_BIN, 'scan', '--duration', '3', '--json']);
        let devices = [];
        try {
            devices = JSON.parse(out.trim());
        } catch (_e) {
            devices = [];
        }
        // Only show connectable Miracast displays in Quick Settings
        const connectable = (devices || []).filter(
            (d) => d.protocol === 'miracast_mice' || d.protocol === 'miracast_p2p' || d.protocol === 'direct_wfd'
        );
        this._renderDevices(connectable);
    }

    _renderDevices(devices) {
        this._devicesSection.removeAll();
        if (!devices || devices.length === 0) {
            const empty = new PopupMenu.PopupMenuItem('No displays found (click Refresh)', {reactive: false});
            this._devicesSection.addMenuItem(empty);
            return;
        }
        for (const dev of devices) {
            const label = dev.name || dev.id;
            const target = dev.ip ? `${dev.ip}:${dev.port}` : dev.id;
            const [w, h, fps] = this._resPreset === '1080p30'
                ? ['1920', '1080', '30']
                : this._resPreset === '720p60'
                    ? ['1280', '720', '60']
                    : ['1920', '1080', '60'];
            this._devicesSection.addAction(label, () => {
                this._setConnectedState(true, `Connecting to ${label}...`);
                runAsync([
                    CLI_BIN, 'cast', target,
                    '--mode', this._castMode,
                    '--width', w,
                    '--height', h,
                    '--fps', fps,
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
