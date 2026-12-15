//! Native Linux Virtual Monitor & Screen Capture Engine:
//!
//! 1. **GNOME Wayland (`org.gnome.Mutter.ScreenCast` + `org.gnome.Mutter.DisplayConfig`)**:
//!    - `Extend` mode calls `RecordVirtual`, creating a **real virtual monitor** that immediately
//!      appears inside **GNOME Settings -> Displays** (with drag-to-arrange, HiDPI scaling, resolution,
//!      refresh rate, and proper multi-monitor workspace behavior!).
//!    - Automatically positions the new virtual monitor relative to the primary monitor
//!      (`Right` / `Left` / `Above` / `Below`) via `org.gnome.Mutter.DisplayConfig.ApplyMonitorsConfig`!
//!    - `Mirror` mode calls `RecordMonitor` on the chosen physical display for zero-overhead mirroring.
//! 2. **Universal Wayland Fallback (`org.freedesktop.portal.ScreenCast`)**:
//!    - Works on KDE Plasma, Hyprland, Sway, Cosmic, etc. with `persist_mode=2` permission caching.

use anyhow::{anyhow, bail, Context, Result};
use crate::dash_to_panel;
use corpeti_core::{DisplayMode, MonitorInfo, MonitorPosition};
use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use zbus::{Connection, Proxy};

const MUTTER_SC_SERVICE: &str = "org.gnome.Mutter.ScreenCast";
const MUTTER_SC_PATH: &str = "/org/gnome/Mutter/ScreenCast";
const MUTTER_SC_IFACE: &str = "org.gnome.Mutter.ScreenCast";
const MUTTER_SC_SESSION_IFACE: &str = "org.gnome.Mutter.ScreenCast.Session";
const MUTTER_SC_STREAM_IFACE: &str = "org.gnome.Mutter.ScreenCast.Stream";

const MUTTER_DC_SERVICE: &str = "org.gnome.Mutter.DisplayConfig";
const MUTTER_DC_PATH: &str = "/org/gnome/Mutter/DisplayConfig";
const MUTTER_DC_IFACE: &str = "org.gnome.Mutter.DisplayConfig";

const PORTAL_SERVICE: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const PORTAL_SC_IFACE: &str = "org.freedesktop.portal.ScreenCast";

const SHELL_PICKER_SERVICE: &str = "dev.corpeti.Cast.Shell";
const SHELL_PICKER_PATH: &str = "/dev/corpeti/Cast/Shell";
const SHELL_PICKER_IFACE: &str = "dev.corpeti.Cast.Shell";

/// Outcome of asking the GNOME Shell extension's native live-thumbnail window picker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellWindowPick {
    Selected(u64),
    Cancelled,
    Unavailable,
}

/// Output of starting display capture — PipeWire node ID + optional portal FD.
#[derive(Debug)]
pub struct CaptureSource {
    pub pipewire_node_id: u32,
    pub pipewire_fd: Option<OwnedFd>,
    pub backend_name: String,
    pub virtual_monitor_created: bool,
}

impl CaptureSource {
    pub fn raw_fd(&self) -> Option<RawFd> {
        self.pipewire_fd.as_ref().map(|f| f.as_raw_fd())
    }
}

/// Active display capture & virtual monitor handle (keeps D-Bus session connection alive
/// so Mutter / XDG Portal keep the virtual monitor & PipeWire node active until `stop()`!).
pub struct DisplayCaptureHandle {
    pub source: CaptureSource,
    session_path: Option<OwnedObjectPath>,
    dbus_conn: Option<Connection>,
    is_mutter: bool,
    session_closed: Arc<AtomicBool>,
    closed_notify: Arc<Notify>,
    closed_watcher: Option<JoinHandle<()>>,
    /// Dash to Panel IDs of virtual monitors that existed before our `RecordVirtual`
    /// (`None` when no virtual monitor was created or the layout could not be read).
    virtual_ids_before: Option<Vec<String>>,
    /// Our virtual monitor's Dash to Panel ID, while its panel layout entry exists.
    panel_layout_id: Option<String>,
}

impl DisplayCaptureHandle {
    /// Gives the virtual monitor the user's Dash to Panel layout (see `dash_to_panel`).
    /// A no-op without Dash to Panel; never fails the cast.
    pub async fn adopt_desktop_panel_layout(&mut self) {
        let Some(before) = self.virtual_ids_before.clone() else { return };
        let conn = match &self.dbus_conn {
            Some(c) => c.clone(),
            None => return,
        };
        if !dash_to_panel_enabled(&conn).await {
            debug!("Dash to Panel not enabled; leaving panel settings alone");
            return;
        }
        // The monitor normally exists already; allow Mutter a moment if not.
        for _ in 0..8 {
            if let Ok(monitors) = dash_to_panel_monitors(&conn).await {
                let ids = dash_to_panel::monitor_ids(&monitors);
                if let Some(id) = ids
                    .into_iter()
                    .find(|i| i.starts_with(dash_to_panel::VIRTUAL_ID_PREFIX) && !before.contains(i))
                {
                    let id_c = id.clone();
                    let _ = tokio::task::spawn_blocking(move || dash_to_panel::adopt(&monitors, &id_c)).await;
                    self.panel_layout_id = Some(id);
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        debug!("Dash to Panel: virtual monitor not found in the display layout");
    }

    fn release_panel_layout_blocking(&mut self) {
        if let Some(id) = self.panel_layout_id.take() {
            dash_to_panel::release(&id);
        }
    }

    /// Returns true if Mutter or XDG Portal closed/revoked the screencast session externally.
    pub fn is_closed(&self) -> bool {
        self.session_closed.load(Ordering::Acquire)
    }

    /// Returns a notifier signaled immediately when Mutter / Portal emits `Session::Closed`.
    pub fn closed_notifier(&self) -> Arc<Notify> {
        self.closed_notify.clone()
    }

    /// Explicitly closes the Mutter/Portal screencast session (immediately removing the virtual monitor!).
    pub async fn stop(&mut self) {
        if let Some(w) = self.closed_watcher.take() {
            w.abort();
        }
        if let Some(path) = self.session_path.take() {
            let conn = match self.dbus_conn.take() {
                Some(c) => Ok(c),
                None => Connection::session().await,
            };
            if let Ok(conn) = conn {
                let (svc, iface) = if self.is_mutter {
                    (MUTTER_SC_SERVICE, MUTTER_SC_SESSION_IFACE)
                } else {
                    (PORTAL_SERVICE, "org.freedesktop.portal.Session")
                };
                if let Ok(proxy) = Proxy::new(&conn, svc, path.as_str(), iface).await {
                    let method = if self.is_mutter { "Stop" } else { "Close" };
                    let _ = proxy.call::<_, _, ()>(method, &()).await;
                    info!("Closed {} display session {}", svc, path.as_str());
                }
            }
        }
        self.dbus_conn = None;
        // After Stop, so the panel on the departing monitor is never rebuilt with defaults.
        if let Some(id) = self.panel_layout_id.take() {
            let _ = tokio::task::spawn_blocking(move || dash_to_panel::release(&id)).await;
        }
    }
}

impl Drop for DisplayCaptureHandle {
    fn drop(&mut self) {
        if let Some(w) = self.closed_watcher.take() {
            w.abort();
        }
        // Dropping `self.dbus_conn` automatically signals Mutter / XDG Portal to tear down the session
        // and remove the virtual monitor cleanly even on unexpected exit!
        let _ = self.dbus_conn.take();
        let _ = self.session_path.take();
        self.release_panel_layout_blocking();
    }
}

/// True when GNOME Shell reports Dash to Panel as enabled and running (state 1).
async fn dash_to_panel_enabled(conn: &Connection) -> bool {
    let Ok(proxy) = Proxy::new(
        conn,
        "org.gnome.Shell.Extensions",
        "/org/gnome/Shell/Extensions",
        "org.gnome.Shell.Extensions",
    )
    .await
    else {
        return false;
    };
    let info: HashMap<String, OwnedValue> =
        match proxy.call("GetExtensionInfo", &(dash_to_panel::EXTENSION_UUID,)).await {
            Ok(i) => i,
            Err(_) => return false,
        };
    info.get("state")
        .and_then(|v| f64::try_from(v).ok())
        .is_some_and(|s| s == 1.0)
}

/// Logical monitors in Mutter's order, described the way Dash to Panel identifies them.
async fn dash_to_panel_monitors(conn: &Connection) -> Result<Vec<dash_to_panel::LogicalMonitorSpec>> {
    let dc = Proxy::new(conn, MUTTER_DC_SERVICE, MUTTER_DC_PATH, MUTTER_DC_IFACE).await?;
    #[allow(clippy::type_complexity)]
    let (_serial, _monitors, logical_monitors, _props): (
        u32,
        Vec<(
            (String, String, String, String),
            Vec<(String, i32, i32, f64, f64, Vec<f64>, HashMap<String, OwnedValue>)>,
            HashMap<String, OwnedValue>,
        )>,
        Vec<(i32, i32, f64, u32, bool, Vec<(String, String, String, String)>, HashMap<String, OwnedValue>)>,
        HashMap<String, OwnedValue>,
    ) = dc.call("GetCurrentState", &()).await?;
    Ok(logical_monitors
        .into_iter()
        .filter_map(|(_, _, _, _, primary, mons, _)| {
            let (connector, vendor, _product, serial) = mons.into_iter().next()?;
            Some(dash_to_panel::LogicalMonitorSpec { connector, vendor, serial, primary })
        })
        .collect())
}

/// Manages monitor enumeration, Mutter virtual monitors, DisplayConfig layout, and Portal fallback.
pub struct DisplayManager;

impl DisplayManager {
    /// Lists all active monitors (physical & virtual) from `org.gnome.Mutter.DisplayConfig`.
    pub async fn list_monitors() -> Result<Vec<MonitorInfo>> {
        let conn = Connection::session().await.context("connect to session D-Bus")?;
        let dc = Proxy::new(&conn, MUTTER_DC_SERVICE, MUTTER_DC_PATH, MUTTER_DC_IFACE)
            .await
            .context("connect to org.gnome.Mutter.DisplayConfig")?;

        #[allow(clippy::type_complexity)]
        let (
            _serial,
            monitors,
            logical_monitors,
            _props,
        ): (
            u32,
            Vec<(
                (String, String, String, String),
                Vec<(String, i32, i32, f64, f64, Vec<f64>, HashMap<String, OwnedValue>)>,
                HashMap<String, OwnedValue>,
            )>,
            Vec<(i32, i32, f64, u32, bool, Vec<(String, String, String, String)>, HashMap<String, OwnedValue>)>,
            HashMap<String, OwnedValue>,
        ) = dc
            .call("GetCurrentState", &())
            .await
            .context("Mutter DisplayConfig.GetCurrentState failed")?;

        let mut out = Vec::new();
        for ((connector, vendor, product, _serial_str), modes, _mprops) in monitors {
            // Find current mode or fallback to first mode
            let cur_mode = modes
                .iter()
                .find(|m| {
                    m.6.get("is-current")
                        .and_then(|v| bool::try_from(v).ok())
                        .unwrap_or(false)
                })
                .or_else(|| modes.first());

            let (width, height, refresh_hz) = cur_mode
                .map(|m| (m.1 as u32, m.2 as u32, m.3))
                .unwrap_or((1920, 1080, 60.0));

            let mut x = 0;
            let mut y = 0;
            let mut scale = 1.0;
            let mut is_primary = false;

            for (lx, ly, lscale, _transform, primary, lmons, _lprops) in &logical_monitors {
                if lmons.iter().any(|(c, _, _, _)| c == &connector) {
                    x = *lx;
                    y = *ly;
                    scale = *lscale;
                    is_primary = *primary;
                    break;
                }
            }

            let is_virtual = is_virtual_display(&connector, &vendor, &product);

            out.push(MonitorInfo {
                connector,
                vendor,
                product,
                width,
                height,
                refresh_hz,
                x,
                y,
                scale,
                is_primary,
                is_virtual,
            });
        }
        Ok(out)
    }

    /// Starts screen capture according to `DisplayMode` (Extend = real virtual monitor in System Settings;
    /// Mirror = direct physical monitor capture; PresentWindow = private single-window Chromecast-style cast!).
    pub async fn start_capture(mode: &DisplayMode) -> Result<DisplayCaptureHandle> {
        if matches!(mode, DisplayMode::PresentWindow { window_id: None }) {
            // Prefer our native GNOME Shell live-thumbnail window picker (`dev.corpeti.Cast.Shell`)
            // + Mutter `RecordWindow` so both the GTK4 GUI and CLI get the clean picker with zero
            // XDG Portal popup. Falls back seamlessly to XDG Portal when the extension isn't active.
            match Self::pick_window_via_shell("").await {
                ShellWindowPick::Selected(wid) => {
                    let resolved = DisplayMode::PresentWindow {
                        window_id: Some(wid),
                    };
                    return Self::start_mutter_capture(&resolved).await;
                }
                ShellWindowPick::Cancelled => {
                    bail!("Window selection cancelled");
                }
                ShellWindowPick::Unavailable => {
                    return Self::start_portal_capture(mode).await;
                }
            }
        }
        match Self::start_mutter_capture(mode).await {
            Ok(handle) => Ok(handle),
            Err(mutter_err) => {
                warn!(
                    "Mutter native ScreenCast unavailable ({:#}); falling back to XDG Desktop Portal",
                    mutter_err
                );
                Self::start_portal_capture(mode).await.with_context(|| {
                    format!(
                        "Both Mutter ScreenCast ({}) and XDG Desktop Portal failed",
                        mutter_err
                    )
                })
            }
        }
    }

    /// GNOME Wayland native capture using `org.gnome.Mutter.ScreenCast`.
    /// Creates a real virtual monitor visible in GNOME Settings -> Displays when `DisplayMode::Extend` is used!
    async fn start_mutter_capture(mode: &DisplayMode) -> Result<DisplayCaptureHandle> {
        let conn = Connection::session().await.context("connect to session D-Bus")?;
        let sc = Proxy::new(&conn, MUTTER_SC_SERVICE, MUTTER_SC_PATH, MUTTER_SC_IFACE).await?;

        let session_opts: HashMap<&str, Value<'_>> = HashMap::new();
        let session_path: OwnedObjectPath = sc
            .call("CreateSession", &(session_opts,))
            .await
            .context("Mutter ScreenCast.CreateSession failed")?;
        debug!("Created Mutter ScreenCast session: {}", session_path.as_str());

        let session = Proxy::new(&conn, MUTTER_SC_SERVICE, session_path.as_str(), MUTTER_SC_SESSION_IFACE).await?;

        let mut virtual_ids_before: Option<Vec<String>> = None;
        let (stream_path, virtual_created, hw_virtual_connector) = match mode {
            DisplayMode::Extend {
                width,
                height,
                refresh_hz,
                ..
            } => {
                // PRIORITY 1: If a real hardware-CRTC virtual display (`Corpeti TV` via DRM EDID
                // override + force=on, or kernel `vkms` `Virtual-*`) is present in Mutter, use
                // `RecordMonitor` on it! Real hardware VBlank CRTC delivers rock-solid 60.0 fps
                // zero-copy DMA-BUF identical to Mirror Mode (zero RecordVirtual throttling!).
                let existing_hw_virtual = Self::list_monitors()
                    .await
                    .ok()
                    .and_then(|ms| {
                        ms.into_iter()
                            .find(|m| {
                                !m.is_primary
                                    && (m.product.contains("Corpeti")
                                        || m.vendor.eq_ignore_ascii_case("CRP")
                                        || m.connector.starts_with("Virtual-"))
                            })
                            .map(|m| m.connector)
                    });

                if let Some(hw_conn) = existing_hw_virtual {
                    let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
                    opts.insert("cursor-mode", Value::from(1u32));
                    let sp: OwnedObjectPath = session
                        .call("RecordMonitor", &(hw_conn.as_str(), opts))
                        .await
                        .with_context(|| format!("Mutter RecordMonitor({}) failed", hw_conn))?;
                    info!(
                        "Using hardware-CRTC virtual display '{}' via RecordMonitor (real 60Hz VSync + zero-copy DMA-BUF!)",
                        hw_conn
                    );
                    (sp, false, Some(hw_conn))
                } else {
                    // Remember existing virtual monitors so ours can be told apart later.
                    virtual_ids_before = dash_to_panel_monitors(&conn)
                        .await
                        .ok()
                        .map(|m| dash_to_panel::monitor_ids(&m));
                    // PRIORITY 2: Native Mutter `RecordVirtual` (zero kernel config needed)
                    let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
                    opts.insert("cursor-mode", Value::from(1u32));
                    opts.insert("is-platform", Value::from(false));
                    let sp: OwnedObjectPath = session
                        .call("RecordVirtual", &(opts,))
                        .await
                        .context("Mutter ScreenCast.RecordVirtual failed")?;
                    info!(
                        "Created Mutter native virtual monitor ({}x{}@{}Hz) -> visible in GNOME Display Settings!",
                        width, height, refresh_hz
                    );
                    (sp, true, None)
                }
            }
            DisplayMode::Mirror { connector } => {
                let target_connector = match connector {
                    Some(c) => c.clone(),
                    None => {
                        let mons = Self::list_monitors().await.unwrap_or_default();
                        mons.iter()
                            .find(|m| m.is_primary)
                            .or_else(|| mons.first())
                            .map(|m| m.connector.clone())
                            .unwrap_or_else(|| "eDP-1".into())
                    }
                };
                let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
                opts.insert("cursor-mode", Value::from(1u32));
                let sp: OwnedObjectPath = session
                    .call("RecordMonitor", &(target_connector.as_str(), opts))
                    .await
                    .with_context(|| format!("Mutter RecordMonitor({}) failed", target_connector))?;
                info!("Mirroring physical monitor '{}' via Mutter ScreenCast", target_connector);
                (sp, false, None)
            }
            DisplayMode::PresentWindow { window_id: Some(wid) } => {
                let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
                opts.insert("window-id", Value::from(*wid));
                opts.insert("cursor-mode", Value::from(1u32));
                let sp: OwnedObjectPath = session
                    .call("RecordWindow", &(opts,))
                    .await
                    .with_context(|| format!("Mutter RecordWindow(window-id={wid}) failed"))?;
                info!("Capturing single window id={} via Mutter ScreenCast", wid);
                (sp, false, None)
            }
            DisplayMode::PresentWindow { window_id: None } => {
                bail!("PresentWindow without window_id uses XDG Desktop Portal window picker");
            }
        };

        let stream = Proxy::new(&conn, MUTTER_SC_SERVICE, stream_path.as_str(), MUTTER_SC_STREAM_IFACE).await?;

        // Subscribe to PipeWireStreamAdded signal BEFORE calling Start()!
        let mut pw_stream = stream.receive_signal("PipeWireStreamAdded").await?;
        session.call::<_, _, ()>("Start", &()).await.context("Mutter Session.Start failed")?;

        // Wait up to 5s for PipeWire node_id
        use futures_lite::StreamExt;
        let msg = tokio::time::timeout(Duration::from_secs(5), pw_stream.next())
            .await
            .context("timed out waiting for Mutter PipeWireStreamAdded")?
            .ok_or_else(|| anyhow!("PipeWireStreamAdded stream ended"))?;
        let node_id: u32 = msg.body().deserialize()?;
        info!("Mutter ScreenCast active on PipeWire node {}", node_id);

        // Watch Mutter Session::Closed so external virtual monitor removal / permission revocation
        // notifies the session supervisor immediately instead of leaving the cast stuck in Streaming!
        let session_closed = Arc::new(AtomicBool::new(false));
        let closed_notify = Arc::new(Notify::new());
        let closed_watcher = spawn_session_closed_watcher(
            conn.clone(),
            MUTTER_SC_SERVICE,
            session_path.to_string(),
            MUTTER_SC_SESSION_IFACE,
            session_closed.clone(),
            closed_notify.clone(),
        );

        // CRITICAL: Keep `conn` alive inside `DisplayCaptureHandle`! Mutter destroys the virtual
        // monitor & PipeWire node immediately if the owning D-Bus connection drops!
        Ok(DisplayCaptureHandle {
            source: CaptureSource {
                pipewire_node_id: node_id,
                pipewire_fd: None,
                backend_name: if let Some(ref hw_conn) = hw_virtual_connector {
                    format!("Mutter Hardware-CRTC Virtual Display ({hw_conn}, Zero-Copy)")
                } else if virtual_created {
                    "Mutter Virtual Monitor (GNOME Settings Native)".into()
                } else {
                    "Mutter Direct Monitor Mirror".into()
                },
                virtual_monitor_created: virtual_created,
            },
            session_path: Some(session_path),
            dbus_conn: Some(conn),
            is_mutter: true,
            session_closed,
            closed_notify,
            closed_watcher: Some(closed_watcher),
            virtual_ids_before: if virtual_created { virtual_ids_before } else { None },
            panel_layout_id: None,
        })
    }

    /// Public helper called after `pipewiresrc` connects and Mutter finishes creating the virtual monitor.
    /// Preserves the user's exact existing monitor scales (e.g. fractional `1.33x` on HiDPI laptops)
    /// and `layout-mode` so connecting the TV NEVER changes the laptop screen's scale!
    pub async fn position_virtual_monitor(
        position: MonitorPosition,
        desired_scale: f64,
        saved_primary_scale: Option<f64>,
    ) -> Result<()> {
        Self::apply_virtual_monitor_position(position, desired_scale, saved_primary_scale).await
    }

    /// Positions the newly created Mutter virtual monitor relative to the primary monitor
    /// via `org.gnome.Mutter.DisplayConfig.ApplyMonitorsConfig` (temporary method=1 so reboot never breaks layout).
    async fn apply_virtual_monitor_position(
        position: MonitorPosition,
        desired_scale: f64,
        saved_primary_scale: Option<f64>,
    ) -> Result<()> {
        let conn = Connection::session().await?;
        let dc = Proxy::new(&conn, MUTTER_DC_SERVICE, MUTTER_DC_PATH, MUTTER_DC_IFACE).await?;

        #[allow(clippy::type_complexity)]
        let (
            serial,
            monitors,
            logical_monitors,
            state_props,
        ): (
            u32,
            Vec<(
                (String, String, String, String),
                Vec<(String, i32, i32, f64, f64, Vec<f64>, HashMap<String, OwnedValue>)>,
                HashMap<String, OwnedValue>,
            )>,
            Vec<(i32, i32, f64, u32, bool, Vec<(String, String, String, String)>, HashMap<String, OwnedValue>)>,
            HashMap<String, OwnedValue>,
        ) = dc.call("GetCurrentState", &()).await?;

        // Preserve GNOME's layout-mode (1 = LOGICAL for independent per-monitor HiDPI / fractional scaling!)
        let layout_mode: u32 = state_props
            .get("layout-mode")
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(1);

        // Find primary monitor bounds & virtual monitor connector/mode
        let mut primary_rect = (0i32, 0i32, 1920i32, 1080i32);
        let mut virt_connector: Option<(String, String, i32, i32)> = None;
        let mut active_mode_map: HashMap<String, (String, i32, i32)> = HashMap::new();

        for ((conn_name, vendor, product, _), modes, _) in &monitors {
            let mode = modes
                .iter()
                .find(|m| {
                    m.6.get("is-current")
                        .and_then(|v| bool::try_from(v).ok())
                        .unwrap_or(false)
                })
                .or_else(|| modes.first());
            if let Some((mode_id, w, h, _, _, _, _)) = mode {
                active_mode_map.insert(conn_name.clone(), (mode_id.clone(), *w, *h));
                let is_virt = is_virtual_display(conn_name, vendor, product);
                if is_virt {
                    virt_connector = Some((conn_name.clone(), mode_id.clone(), *w, *h));
                }
            }
        }

        let Some((virt_conn, virt_mode_id, vw, vh)) = virt_connector else {
            return Ok(());
        };

        #[allow(clippy::type_complexity)]
        let mut new_logical: Vec<(i32, i32, f64, u32, bool, Vec<(String, String, HashMap<String, Value<'_>>)>)> =
            Vec::new();

        for (lx, ly, lscale, transform, is_primary, lmons, _) in &logical_monitors {
            let mut entries = Vec::new();
            let mut contains_virt = false;
            let effective_scale = if *is_primary {
                saved_primary_scale.unwrap_or(*lscale)
            } else {
                *lscale
            };
            for (c, _, _, _) in lmons {
                if c == &virt_conn {
                    contains_virt = true;
                    continue;
                }
                if let Some((mid, pw, ph)) = active_mode_map.get(c) {
                    if *is_primary {
                        let (logical_w, logical_h) = if layout_mode == 1 {
                            (
                                ((*pw as f64) / effective_scale).round() as i32,
                                ((*ph as f64) / effective_scale).round() as i32,
                            )
                        } else {
                            (*pw, *ph)
                        };
                        primary_rect = (*lx, *ly, logical_w, logical_h);
                    }
                    entries.push((c.clone(), mid.clone(), HashMap::new()));
                }
            }
            if !entries.is_empty() && !contains_virt {
                new_logical.push((*lx, *ly, effective_scale, *transform, *is_primary, entries));
            }
        }

        let scale = desired_scale.clamp(1.0, 2.0);
        let (v_lw, v_lh) = if layout_mode == 1 {
            (
                ((vw as f64) / scale).round() as i32,
                ((vh as f64) / scale).round() as i32,
            )
        } else {
            (vw, vh)
        };
        let (px, py, pw, ph) = primary_rect;

        let (vx, vy) = match position {
            MonitorPosition::Right => (px + pw, py),
            MonitorPosition::Left => (px - v_lw, py),
            MonitorPosition::Above => (px, py - v_lh),
            MonitorPosition::Below => (px, py + ph),
        };

        new_logical.push((
            vx,
            vy,
            scale,
            0u32,
            false,
            vec![(virt_conn.clone(), virt_mode_id, HashMap::new())],
        ));

        let mut apply_props: HashMap<&str, Value<'_>> = HashMap::new();
        apply_props.insert("layout-mode", Value::from(layout_mode));
        // method = 1 (temporary, doesn't overwrite monitors.xml permanently!)
        dc.call::<_, _, ()>("ApplyMonitorsConfig", &(serial, 1u32, new_logical, apply_props))
            .await
            .context("DisplayConfig.ApplyMonitorsConfig")?;
        info!(
            "Positioned virtual monitor '{}' at ({}, {}) relative to primary ({}, layout-mode={})",
            virt_conn, vx, vy, position, layout_mode
        );
        Ok(())
    }

    /// Asks our GNOME Shell extension (`dev.corpeti.Cast.Shell`) to show the native
    /// live-thumbnail window picker modal and return the chosen `Meta.Window` ID.
    pub async fn pick_window_via_shell(device_label: &str) -> ShellWindowPick {
        let Ok(conn) = Connection::session().await else {
            return ShellWindowPick::Unavailable;
        };
        let Ok(dbus) = Proxy::new(
            &conn,
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
        )
        .await
        else {
            return ShellWindowPick::Unavailable;
        };
        let has_owner: bool = dbus
            .call("NameHasOwner", &(SHELL_PICKER_SERVICE,))
            .await
            .unwrap_or(false);
        if !has_owner {
            return ShellWindowPick::Unavailable;
        }
        let Ok(picker) = Proxy::new(
            &conn,
            SHELL_PICKER_SERVICE,
            SHELL_PICKER_PATH,
            SHELL_PICKER_IFACE,
        )
        .await
        else {
            return ShellWindowPick::Unavailable;
        };
        match picker.call::<_, _, u64>("PickWindow", &(device_label,)).await {
            Ok(0) => ShellWindowPick::Cancelled,
            Ok(wid) => {
                info!("GNOME Shell picker selected window id={}", wid);
                ShellWindowPick::Selected(wid)
            }
            Err(e) => {
                warn!("GNOME Shell window picker failed ({e:#}); falling back to XDG Portal");
                ShellWindowPick::Unavailable
            }
        }
    }

    /// Universal Wayland fallback via `org.freedesktop.portal.ScreenCast` (KDE/Hyprland/Sway/etc.).
    async fn start_portal_capture(mode: &DisplayMode) -> Result<DisplayCaptureHandle> {
        let conn = Connection::session().await.context("connect to session D-Bus")?;
        let portal = Proxy::new(&conn, PORTAL_SERVICE, PORTAL_PATH, PORTAL_SC_IFACE).await?;
        let token_suffix = format!("corpeti_{}", rand::random::<u32>());

        // 1. CreateSession
        let mut create_opts: HashMap<&str, Value<'_>> = HashMap::new();
        create_opts.insert("handle_token", Value::from(format!("{}_cs", token_suffix)));
        create_opts.insert("session_handle_token", Value::from(format!("{}_sess", token_suffix)));

        let req_path: OwnedObjectPath = portal.call("CreateSession", &(create_opts,)).await?;
        let res = wait_portal_response(&conn, &req_path).await?;
        let session_handle_str = res
            .get("session_handle")
            .and_then(|v| <&str>::try_from(v).ok())
            .ok_or_else(|| anyhow!("Portal CreateSession missing session_handle"))?
            .to_string();
        let session_path = OwnedObjectPath::try_from(session_handle_str)?;

        // 2. SelectSources (types: 1=Monitor, 2=Window, 4=Virtual! persist_mode=2 remembers permission!)
        // PRIVACY: Extend MUST request ONLY Virtual (4) so it NEVER silently leaks the user's primary screen!
        let mut sel_opts: HashMap<&str, Value<'_>> = HashMap::new();
        sel_opts.insert("handle_token", Value::from(format!("{}_ss", token_suffix)));
        let source_types: u32 = match mode {
            DisplayMode::Extend { .. } => 4, // Virtual display ONLY — never expose physical desktop!
            DisplayMode::Mirror { .. } => 1,
            DisplayMode::PresentWindow { .. } => 2, // Single Window only (private app/tab cast!)
        };
        sel_opts.insert("types", Value::from(source_types));
        sel_opts.insert("multiple", Value::from(false));
        sel_opts.insert("cursor_mode", Value::from(2u32)); // Embedded cursor
        sel_opts.insert("persist_mode", Value::from(2u32));

        let req_path2: OwnedObjectPath = portal
            .call("SelectSources", &(session_path.clone(), sel_opts))
            .await?;
        let _ = wait_portal_response(&conn, &req_path2).await?;

        // 3. Start
        let mut start_opts: HashMap<&str, Value<'_>> = HashMap::new();
        start_opts.insert("handle_token", Value::from(format!("{}_st", token_suffix)));
        let req_path3: OwnedObjectPath = portal
            .call("Start", &(session_path.clone(), "", start_opts))
            .await?;
        let start_res = wait_portal_response(&conn, &req_path3).await?;

        // Extract PipeWire node ID and validate source_type from `streams: a(ua{sv})`
        let streams_val = start_res
            .get("streams")
            .ok_or_else(|| anyhow!("Portal Start returned no PipeWire streams (user cancelled?)"))?;
        let streams: Vec<(u32, HashMap<String, OwnedValue>)> =
            streams_val.try_clone()?.try_into()?;
        let (node_id, stream_props) = streams
            .first()
            .ok_or_else(|| anyhow!("Portal returned empty streams list"))?;
        let node_id = *node_id;

        if matches!(mode, DisplayMode::Extend { .. }) {
            let returned_type = stream_props
                .get("source_type")
                .and_then(|v| u32::try_from(v).ok());
            if let Some(st) = returned_type
                && st != 4 {
                    if let Ok(sp) = Proxy::new(&conn, PORTAL_SERVICE, session_path.as_str(), "org.freedesktop.portal.Session").await {
                        let _ = sp.call::<_, _, ()>("Close", &()).await;
                    }
                    bail!(
                        "XDG Portal returned source_type={} instead of Virtual (4) for Extend mode; aborting to keep desktop private (choose Mirror mode explicitly if you want to mirror)",
                        st
                    );
                }
        }

        // 4. OpenPipeWireRemote -> OwnedFd
        let empty_opts: HashMap<&str, Value<'_>> = HashMap::new();
        let fd: zbus::zvariant::OwnedFd = portal
            .call("OpenPipeWireRemote", &(session_path.clone(), empty_opts))
            .await?;
        let std_fd: OwnedFd = fd.into();
        info!("XDG Desktop Portal ScreenCast active on PipeWire node {} (fd={})", node_id, std_fd.as_raw_fd());

        let session_closed = Arc::new(AtomicBool::new(false));
        let closed_notify = Arc::new(Notify::new());
        let closed_watcher = spawn_session_closed_watcher(
            conn.clone(),
            PORTAL_SERVICE,
            session_path.to_string(),
            "org.freedesktop.portal.Session",
            session_closed.clone(),
            closed_notify.clone(),
        );

        Ok(DisplayCaptureHandle {
            source: CaptureSource {
                pipewire_node_id: node_id,
                pipewire_fd: Some(std_fd),
                backend_name: "XDG Desktop Portal (Universal Wayland)".into(),
                virtual_monitor_created: matches!(mode, DisplayMode::Extend { .. }),
            },
            session_path: Some(session_path),
            dbus_conn: Some(conn),
            is_mutter: false,
            session_closed,
            closed_notify,
            closed_watcher: Some(closed_watcher),
            virtual_ids_before: None,
            panel_layout_id: None,
        })
    }
}

fn spawn_session_closed_watcher(
    conn: Connection,
    service: &'static str,
    path: String,
    iface: &'static str,
    closed_flag: Arc<AtomicBool>,
    notify: Arc<Notify>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        use futures_lite::StreamExt;
        if let Ok(proxy) = Proxy::new(&conn, service, path.as_str(), iface).await
            && let Ok(mut stream) = proxy.receive_signal("Closed").await
                && stream.next().await.is_some() {
                    warn!("Display capture session {} emitted Closed signal!", path);
                    closed_flag.store(true, Ordering::Release);
                    notify.notify_waiters();
                }
    })
}

fn is_virtual_display(connector: &str, vendor: &str, product: &str) -> bool {
    connector.starts_with("Meta-")
        || connector.starts_with("Virtual")
        || vendor.eq_ignore_ascii_case("MetaProducts")
        || vendor.eq_ignore_ascii_case("CRP")
        || product.contains("Corpeti")
}

async fn wait_portal_response(
    conn: &Connection,
    request_path: &OwnedObjectPath,
) -> Result<HashMap<String, OwnedValue>> {
    use futures_lite::StreamExt;
    let proxy = Proxy::new(
        conn,
        PORTAL_SERVICE,
        request_path.as_str(),
        "org.freedesktop.portal.Request",
    )
    .await?;
    let mut stream = proxy.receive_signal("Response").await?;
    let msg = tokio::time::timeout(Duration::from_secs(60), stream.next())
        .await
        .context("timed out waiting for XDG Portal response")?
        .ok_or_else(|| anyhow!("XDG Portal Request signal stream ended"))?;
    let (code, results): (u32, HashMap<String, OwnedValue>) = msg.body().deserialize()?;
    if code != 0 {
        bail!("XDG Portal request rejected or cancelled (code={})", code);
    }
    Ok(results)
}
