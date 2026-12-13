//! `corpeti-cast-gui` — Clean GNOME / Adwaita HIG wireless display caster for Linux.
//!
//! - Minimal initial screen: HeaderBar (Refresh + small Advanced button), Adwaita boxed list
//!   of discovered displays with crisp vector-painted icons (zero missing font glyphs!), and
//!   primary Connect / Disconnect button.
//! - Clean Back-navigable Advanced Settings view organized in `AdwPreferencesGroup`-style cards.

use corpeti_core::{
    AudioCodec, AudioRoutingMode, CastDevice, CastProtocol, CastSessionConfig, DaemonRequest,
    DaemonResponse, DisplayMode, MonitorInfo, MonitorPosition, QualityPreset, SessionState,
    SystemDiagnostics, TelemetrySnapshot, VideoCodec, VideoEncodeConfig,
};
use corpeti_daemon::client::DaemonClient;
use corpeti_daemon::engine::LiveCommand;
use corpeti_daemon::CastEngine;
use corpeti_media::{collect_diagnostics, DisplayManager};
use eframe::egui::{self, Color32, CornerRadius, Margin, Pos2, RichText, Stroke, Vec2};
use std::net::IpAddr;
use std::process::Command;
use std::sync::Arc;
use tracing_subscriber::EnvFilter;

// Exact GNOME Adwaita Dark HIG color tokens
const ADW_WINDOW_BG: Color32 = Color32::from_rgb(36, 36, 36); // #242424
const ADW_HEADER_BG: Color32 = Color32::from_rgb(48, 48, 48); // #303030
const ADW_CARD_BG: Color32 = Color32::from_rgb(48, 48, 48); // #303030
const ADW_CARD_HOVER: Color32 = Color32::from_rgb(58, 58, 58); // #3a3a3a
const ADW_BORDER: Color32 = Color32::from_rgb(64, 64, 64); // #404040
const ADW_SEPARATOR: Color32 = Color32::from_rgb(30, 30, 30); // #1e1e1e
const ADW_TEXT_PRIMARY: Color32 = Color32::from_rgb(255, 255, 255);
const ADW_TEXT_DIM: Color32 = Color32::from_rgb(154, 153, 150); // #9a9996
const ADW_ACCENT_BLUE: Color32 = Color32::from_rgb(53, 132, 228); // #3584e4
const ADW_SUCCESS_GREEN: Color32 = Color32::from_rgb(51, 209, 122); // #33d17a
const ADW_DESTRUCTIVE_RED: Color32 = Color32::from_rgb(224, 27, 36); // #e01b24

fn main() -> eframe::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let runtime = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("create tokio runtime"),
    );

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Corpeti Cast")
            .with_app_id("corpeti-cast")
            .with_icon(Arc::new(build_app_icon()))
            .with_inner_size([460.0, 540.0])
            .with_min_inner_size([400.0, 460.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Corpeti Cast",
        native_options,
        Box::new(move |cc| {
            configure_adwaita_theme(&cc.egui_ctx);
            Ok(Box::new(CorpetiApp::new(runtime)))
        }),
    )
}

fn configure_adwaita_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = ADW_WINDOW_BG;
    visuals.window_fill = ADW_WINDOW_BG;
    visuals.faint_bg_color = ADW_CARD_BG;
    visuals.extreme_bg_color = Color32::from_rgb(28, 28, 28);
    visuals.override_text_color = Some(ADW_TEXT_PRIMARY);

    visuals.widgets.noninteractive.bg_fill = ADW_CARD_BG;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, ADW_BORDER);
    visuals.widgets.noninteractive.corner_radius = CornerRadius::same(8);

    visuals.widgets.inactive.bg_fill = Color32::from_rgb(62, 62, 62);
    visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(58, 58, 58);
    visuals.widgets.inactive.bg_stroke = Stroke::NONE;
    visuals.widgets.inactive.corner_radius = CornerRadius::same(8);

    visuals.widgets.hovered.bg_fill = Color32::from_rgb(74, 74, 74);
    visuals.widgets.hovered.bg_stroke = Stroke::NONE;
    visuals.widgets.hovered.corner_radius = CornerRadius::same(8);

    visuals.widgets.active.bg_fill = ADW_ACCENT_BLUE;
    visuals.widgets.active.bg_stroke = Stroke::NONE;
    visuals.widgets.active.corner_radius = CornerRadius::same(8);

    visuals.selection.bg_fill = ADW_ACCENT_BLUE;
    visuals.selection.stroke = Stroke::NONE;

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = Vec2::new(8.0, 8.0);
    style.spacing.button_padding = Vec2::new(12.0, 7.0);
    style.visuals = visuals;
    ctx.set_style(style);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Devices,
    AdvancedSettings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuiDisplayMode {
    Extend,
    Mirror,
    PresentWindow,
}

struct CorpetiApp {
    rt: Arc<tokio::runtime::Runtime>,
    daemon: DaemonClient,
    engine: Arc<CastEngine>,
    daemon_online: Arc<std::sync::atomic::AtomicBool>,
    daemon_state: Arc<parking_lot::RwLock<Option<SessionState>>>,
    daemon_config: Arc<parking_lot::RwLock<Option<CastSessionConfig>>>,
    daemon_telemetry: Arc<parking_lot::RwLock<Option<TelemetrySnapshot>>>,
    daemon_devices: Arc<parking_lot::RwLock<Option<Vec<CastDevice>>>>,
    daemon_error: Arc<parking_lot::RwLock<Option<String>>>,
    monitors: Arc<parking_lot::RwLock<Vec<MonitorInfo>>>,
    diagnostics: Arc<parking_lot::RwLock<Option<SystemDiagnostics>>>,

    page: Page,
    selected_device_id: Option<String>,
    last_synced_daemon_mode: Option<GuiDisplayMode>,

    gui_display_mode: GuiDisplayMode,
    position: MonitorPosition,
    width: u32,
    height: u32,
    fps: u32,
    scale: f64,
    selected_mirror_connector: Option<String>,
    audio_mode: AudioRoutingMode,
    audio_codec: AudioCodec,
    video_codec: VideoCodec,
    preset: QualityPreset,
    bitrate_kbps: u32,
    wps_pin: String,

    manual_ip: String,
    manual_port: String,
    blank_screen: bool,
    freeze_frame: bool,
}

impl CorpetiApp {
    fn new(rt: Arc<tokio::runtime::Runtime>) -> Self {
        let daemon = DaemonClient::default();
        let engine = CastEngine::new();
        let daemon_online = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let daemon_state = Arc::new(parking_lot::RwLock::new(None));
        let daemon_config = Arc::new(parking_lot::RwLock::new(None));
        let daemon_telemetry = Arc::new(parking_lot::RwLock::new(None));
        let daemon_devices = Arc::new(parking_lot::RwLock::new(None));
        let daemon_error = Arc::new(parking_lot::RwLock::new(None));
        let monitors = Arc::new(parking_lot::RwLock::new(Vec::new()));
        let diagnostics = Arc::new(parking_lot::RwLock::new(None));

        let m_clone = monitors.clone();
        let d_clone = diagnostics.clone();
        let e_clone = engine.clone();
        let dm_init = daemon.clone();
        let dm_on_init = daemon_online.clone();
        let ds_init = daemon_devices.clone();
        rt.spawn(async move {
            let diag = collect_diagnostics().await;
            *d_clone.write() = Some(diag);
            if let Ok(mons) = DisplayManager::list_monitors().await {
                *m_clone.write() = mons;
            }
            if dm_init.request(&DaemonRequest::Ping).await.is_ok() {
                dm_on_init.store(true, std::sync::atomic::Ordering::Release);
                if let Ok(DaemonResponse::Devices { devices }) =
                    dm_init.request(&DaemonRequest::StartScan { duration_secs: 4 }).await
                {
                    *ds_init.write() = Some(devices);
                }
            } else {
                let _ = e_clone.scan_devices(4).await;
            }
        });

        // Poll `corpeti-castd` every 400 ms so GUI, CLI, and GNOME Quick Settings share a single owner!
        let dm_poll = daemon.clone();
        let dm_on_poll = daemon_online.clone();
        let st_poll = daemon_state.clone();
        let cfg_poll = daemon_config.clone();
        let tel_poll = daemon_telemetry.clone();
        let dev_poll = daemon_devices.clone();
        rt.spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_millis(400));
            loop {
                tick.tick().await;
                match dm_poll.request(&DaemonRequest::GetStatus).await {
                    Ok(DaemonResponse::Status {
                        state,
                        config,
                        telemetry,
                    }) => {
                        dm_on_poll.store(true, std::sync::atomic::Ordering::Release);
                        *st_poll.write() = Some(state);
                        *cfg_poll.write() = config;
                        *tel_poll.write() = telemetry;
                        if dev_poll.read().is_none() {
                            if let Ok(DaemonResponse::Devices { devices }) =
                                dm_poll.request(&DaemonRequest::ListDevices).await
                            {
                                if !devices.is_empty() {
                                    *dev_poll.write() = Some(devices);
                                }
                            }
                        }
                    }
                    _ => {
                        dm_on_poll.store(false, std::sync::atomic::Ordering::Release);
                        *st_poll.write() = None;
                        *cfg_poll.write() = None;
                        *tel_poll.write() = None;
                    }
                }
            }
        });

        Self {
            rt,
            daemon,
            engine,
            daemon_online,
            daemon_state,
            daemon_config,
            daemon_telemetry,
            daemon_devices,
            daemon_error,
            monitors,
            diagnostics,
            page: Page::Devices,
            selected_device_id: None,
            last_synced_daemon_mode: None,
            gui_display_mode: GuiDisplayMode::Extend,
            position: MonitorPosition::Right,
            width: 1920,
            height: 1080,
            fps: 60,
            scale: 1.0,
            selected_mirror_connector: None,
            audio_mode: AudioRoutingMode::RouteToTv,
            audio_codec: AudioCodec::Lpcm48k,
            video_codec: VideoCodec::H264,
            preset: QualityPreset::UltraLowLatency,
            bitrate_kbps: 16_000,
            wps_pin: String::new(),
            manual_ip: String::new(),
            manual_port: "7250".into(),
            blank_screen: false,
            freeze_frame: false,
        }
    }

    fn build_display_mode(&self) -> DisplayMode {
        match self.gui_display_mode {
            GuiDisplayMode::Extend => DisplayMode::Extend {
                position: self.position,
                width: self.width,
                height: self.height,
                refresh_hz: self.fps,
                scale: self.scale,
            },
            GuiDisplayMode::Mirror => DisplayMode::Mirror {
                connector: self.selected_mirror_connector.clone(),
            },
            GuiDisplayMode::PresentWindow => DisplayMode::PresentWindow,
        }
    }

    fn build_session_config(&self) -> CastSessionConfig {
        let mut video = VideoEncodeConfig::from_preset(self.preset);
        video.codec = self.video_codec;
        video.width = self.width;
        video.height = self.height;
        video.fps = self.fps;
        video.bitrate_kbps = self.bitrate_kbps;
        video.cpb_size_kbits = (self.bitrate_kbps / 12).clamp(600, 1200);

        CastSessionConfig {
            display_mode: self.build_display_mode(),
            audio_mode: self.audio_mode,
            audio_codec: self.audio_codec,
            video,
            prefer_5ghz_p2p: true,
            wps_pin: if self.wps_pin.trim().is_empty() {
                None
            } else {
                Some(self.wps_pin.trim().to_string())
            },
            synthetic_source: false,
            ..CastSessionConfig::default()
        }
    }

    fn start_connect(&mut self, device: CastDevice) {
        let cfg = self.build_session_config();
        let dm = self.daemon.clone();
        let eng = self.engine.clone();
        let err_slot = self.daemon_error.clone();
        let was_daemon = self.daemon_online.load(std::sync::atomic::Ordering::Acquire);
        *err_slot.write() = None;
        self.rt.spawn(async move {
            let req = DaemonRequest::Connect {
                device: device.clone(),
                config: cfg.clone(),
            };
            match dm.request(&req).await {
                Ok(DaemonResponse::Error { message }) => {
                    *err_slot.write() = Some(message);
                }
                Ok(_) => {}
                Err(e) => {
                    // On a lost reply, probe daemon status BEFORE ever falling back locally!
                    if was_daemon || dm.request(&DaemonRequest::GetStatus).await.is_ok() {
                        *err_slot.write() = Some(format!(
                            "Lost reply from corpeti-castd ({:#}); check status before retrying",
                            e
                        ));
                    } else if let Err(local_err) = eng.start_cast(device, cfg).await {
                        *err_slot.write() = Some(format!("{:#}", local_err));
                    }
                }
            }
        });
    }

    fn disconnect(&mut self) {
        let dm = self.daemon.clone();
        let eng = self.engine.clone();
        let err_slot = self.daemon_error.clone();
        let use_daemon = self.daemon_online.load(std::sync::atomic::Ordering::Acquire);
        self.blank_screen = false;
        self.freeze_frame = false;
        *err_slot.write() = None;
        self.rt.spawn(async move {
            if use_daemon {
                if let Ok(DaemonResponse::Error { message }) =
                    dm.request(&DaemonRequest::Disconnect).await
                {
                    *err_slot.write() = Some(message);
                }
            } else {
                let _ = dm.request(&DaemonRequest::Disconnect).await;
                eng.stop_cast().await;
            }
        });
    }

    fn trigger_scan(&mut self) {
        let dm = self.daemon.clone();
        let eng = self.engine.clone();
        let devs = self.daemon_devices.clone();
        let err_slot = self.daemon_error.clone();
        let use_daemon = self.daemon_online.load(std::sync::atomic::Ordering::Acquire);
        self.rt.spawn(async move {
            if use_daemon || dm.request(&DaemonRequest::Ping).await.is_ok() {
                match dm.request(&DaemonRequest::StartScan { duration_secs: 4 }).await {
                    Ok(DaemonResponse::Devices { devices }) => {
                        *devs.write() = Some(devices);
                    }
                    Ok(DaemonResponse::Error { message }) => {
                        *err_slot.write() = Some(message);
                    }
                    _ => {}
                }
            } else {
                let _ = eng.scan_devices(4).await;
            }
        });
    }

    fn select_display_mode(&mut self, mode: GuiDisplayMode, is_streaming: bool) {
        if self.gui_display_mode == mode {
            return;
        }
        self.gui_display_mode = mode;
        if is_streaming {
            self.apply_live_display_mode();
        }
    }

    fn apply_live_display_mode(&self) {
        let mode = self.build_display_mode();
        let dm = self.daemon.clone();
        let eng = self.engine.clone();
        let err_slot = self.daemon_error.clone();
        let use_daemon = self.daemon_online.load(std::sync::atomic::Ordering::Acquire);
        *err_slot.write() = None;
        self.rt.spawn(async move {
            if use_daemon {
                if let Ok(DaemonResponse::Error { message }) =
                    dm.request(&DaemonRequest::SetDisplayMode { mode }).await
                {
                    *err_slot.write() = Some(message);
                }
            } else if let Err(e) = eng.send_live_command(LiveCommand::SetDisplayMode(mode)).await {
                *err_slot.write() = Some(format!("{:#}", e));
            }
        });
    }

    fn apply_live_bitrate(&self, kbps: u32) {
        let dm = self.daemon.clone();
        let eng = self.engine.clone();
        let use_daemon = self.daemon_online.load(std::sync::atomic::Ordering::Acquire);
        self.rt.spawn(async move {
            if use_daemon {
                let _ = dm.request(&DaemonRequest::SetBitrate { bitrate_kbps: kbps }).await;
            } else {
                let _ = eng.send_live_command(LiveCommand::SetBitrate(kbps)).await;
            }
        });
    }

    fn toggle_blank(&mut self) {
        self.blank_screen = !self.blank_screen;
        let enabled = self.blank_screen;
        let dm = self.daemon.clone();
        let eng = self.engine.clone();
        let use_daemon = self.daemon_online.load(std::sync::atomic::Ordering::Acquire);
        self.rt.spawn(async move {
            if use_daemon {
                let _ = dm.request(&DaemonRequest::SetBlankScreen { enabled }).await;
            } else {
                let _ = eng.send_live_command(LiveCommand::SetBlankScreen(enabled)).await;
            }
        });
    }

    fn toggle_freeze(&mut self) {
        self.freeze_frame = !self.freeze_frame;
        let enabled = self.freeze_frame;
        let dm = self.daemon.clone();
        let eng = self.engine.clone();
        let use_daemon = self.daemon_online.load(std::sync::atomic::Ordering::Acquire);
        self.rt.spawn(async move {
            if use_daemon {
                let _ = dm.request(&DaemonRequest::SetFreezeFrame { enabled }).await;
            } else {
                let _ = eng.send_live_command(LiveCommand::SetFreezeFrame(enabled)).await;
            }
        });
    }
}

impl eframe::App for CorpetiApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(std::time::Duration::from_millis(250));

        let state = self
            .daemon_state
            .read()
            .clone()
            .unwrap_or_else(|| self.engine.state.read().clone());
        let devices = self
            .daemon_devices
            .read()
            .clone()
            .unwrap_or_else(|| self.engine.devices.read().clone());
        let telemetry = self
            .daemon_telemetry
            .read()
            .clone()
            .or_else(|| self.engine.latest_telemetry.read().clone());
        let active_cfg = self
            .daemon_config
            .read()
            .clone()
            .or_else(|| self.engine.active_config.read().clone());

        // Keep GUI display-mode selector synced when switched externally (Quick Settings / CLI)
        if let Some(ref cfg) = active_cfg {
            let daemon_mode = match cfg.display_mode {
                DisplayMode::Extend { .. } => GuiDisplayMode::Extend,
                DisplayMode::Mirror { .. } => GuiDisplayMode::Mirror,
                DisplayMode::PresentWindow => GuiDisplayMode::PresentWindow,
            };
            if self.last_synced_daemon_mode != Some(daemon_mode) {
                self.gui_display_mode = daemon_mode;
                self.last_synced_daemon_mode = Some(daemon_mode);
            }
        } else {
            self.last_synced_daemon_mode = None;
        }

        if self.selected_device_id.is_none() {
            if let Some(first) = devices.first() {
                self.selected_device_id = Some(first.id.clone());
            }
        } else if let Some(ref sel) = self.selected_device_id {
            if !devices.iter().any(|d| &d.id == sel) {
                self.selected_device_id = devices.first().map(|d| d.id.clone());
            }
        }

        // --- ADWAITA HEADER BAR ---
        egui::TopBottomPanel::top("adw_headerbar")
            .frame(
                egui::Frame::new()
                    .fill(ADW_HEADER_BG)
                    .stroke(Stroke::new(1.0, ADW_SEPARATOR))
                    .inner_margin(Margin::symmetric(12, 9)),
            )
            .show(ctx, |ui| {
                ui.columns(3, |cols| {
                    cols[0].with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        match self.page {
                            Page::Devices => {
                                let is_scanning = matches!(state, SessionState::Discovering);
                                let lbl = if is_scanning { "Scanning..." } else { "Refresh" };
                                if ui.add_enabled(!is_scanning, egui::Button::new(lbl)).clicked() {
                                    self.trigger_scan();
                                }
                            }
                            Page::AdvancedSettings => {
                                if ui.button("< Back").clicked() {
                                    self.page = Page::Devices;
                                }
                            }
                        }
                    });

                    cols[1].with_layout(
                        egui::Layout::centered_and_justified(egui::Direction::LeftToRight),
                        |ui| {
                            let title = match self.page {
                                Page::Devices => "Corpeti Cast",
                                Page::AdvancedSettings => "Advanced Settings",
                            };
                            ui.label(RichText::new(title).size(15.0).strong());
                        },
                    );

                    cols[2].with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if self.page == Page::Devices {
                            if ui
                                .add(
                                    egui::Button::new(RichText::new("Advanced").size(12.5))
                                        .min_size(Vec2::new(76.0, 28.0)),
                                )
                                .on_hover_text("Display, Audio, Video & Connection settings")
                                .clicked()
                            {
                                self.page = Page::AdvancedSettings;
                            }
                        }
                    });
                });
            });

        // --- MAIN CONTENT AREA ---
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(ADW_WINDOW_BG)
                    .inner_margin(Margin::symmetric(18, 16)),
            )
            .show(ctx, |ui| match self.page {
                Page::Devices => self.render_devices_page(ui, &state, &devices, telemetry.as_ref()),
                Page::AdvancedSettings => self.render_advanced_page(ui, &state),
            });
    }
}

impl CorpetiApp {
    fn render_devices_page(
        &mut self,
        ui: &mut egui::Ui,
        state: &SessionState,
        devices: &[CastDevice],
        telemetry: Option<&corpeti_core::TelemetrySnapshot>,
    ) {
        let is_streaming = matches!(state, SessionState::Streaming { .. } | SessionState::Paused { .. });
        let is_connecting = matches!(
            state,
            SessionState::ConnectingTransport { .. } | SessionState::NegotiatingRtsp { .. }
        );

        if let Some(err_msg) = self.daemon_error.read().clone() {
            adw_card(ui, |ui| {
                ui.label(RichText::new("Daemon notice").strong().color(ADW_DESTRUCTIVE_RED));
                ui.label(RichText::new(&err_msg).size(12.0).color(ADW_TEXT_DIM));
            });
            ui.add_space(10.0);
        }

        match state {
            SessionState::Streaming {
                device_name,
                negotiated_resolution,
                ..
            } => {
                adw_card(ui, |ui| {
                    ui.horizontal(|ui| {
                        draw_status_dot(ui, ADW_SUCCESS_GREEN);
                        ui.vertical(|ui| {
                            ui.label(RichText::new(format!("Connected to {}", device_name)).strong().size(14.0));
                            let fps_str = telemetry
                                .map(|t| {
                                    format!(
                                        " - {:.0} fps (fresh {:.0}) - {:.1} Mbps [{}]",
                                        t.video_fps,
                                        t.fresh_fps,
                                        t.video_bitrate_kbps / 1000.0,
                                        if t.memory_path.is_empty() { "DMABuf" } else { &t.memory_path }
                                    )
                                })
                                .unwrap_or_default();
                            ui.label(
                                RichText::new(format!("{}{}", negotiated_resolution, fps_str))
                                    .size(12.0)
                                    .color(ADW_TEXT_DIM),
                            );
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add(
                                    egui::Button::new(RichText::new("Disconnect").strong().color(Color32::WHITE))
                                        .fill(ADW_DESTRUCTIVE_RED),
                                )
                                .clicked()
                            {
                                self.disconnect();
                            }
                        });
                    });
                });
                ui.add_space(14.0);
            }
            SessionState::ConnectingTransport { device_name, detail } => {
                adw_card(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.vertical(|ui| {
                            ui.label(RichText::new(format!("Connecting to {}...", device_name)).strong());
                            ui.label(RichText::new(detail).size(12.0).color(ADW_TEXT_DIM));
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Cancel").clicked() {
                                self.disconnect();
                            }
                        });
                    });
                });
                ui.add_space(14.0);
            }
            SessionState::NegotiatingRtsp { device_name } => {
                adw_card(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(RichText::new(format!("Starting display stream on {}...", device_name)).strong());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Cancel").clicked() {
                                self.disconnect();
                            }
                        });
                    });
                });
                ui.add_space(14.0);
            }
            SessionState::Paused { device_name, .. } => {
                adw_card(ui, |ui| {
                    ui.horizontal(|ui| {
                        draw_status_dot(ui, ADW_ACCENT_BLUE);
                        ui.label(RichText::new(format!("Paused on {}", device_name)).strong().size(14.0));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add(
                                    egui::Button::new(RichText::new("Disconnect").strong().color(Color32::WHITE))
                                        .fill(ADW_DESTRUCTIVE_RED),
                                )
                                .clicked()
                            {
                                self.disconnect();
                            }
                        });
                    });
                });
                ui.add_space(14.0);
            }
            SessionState::Error { message } => {
                adw_card(ui, |ui| {
                    ui.label(RichText::new("Connection failed").strong().color(ADW_DESTRUCTIVE_RED));
                    ui.label(RichText::new(message).size(12.0).color(ADW_TEXT_DIM));
                });
                ui.add_space(14.0);
            }
            _ => {}
        }

        ui.label(RichText::new("Available Displays").size(13.0).strong().color(ADW_TEXT_DIM));
        ui.add_space(4.0);

        egui::ScrollArea::vertical()
            .max_height(310.0)
            .show(ui, |ui| {
                adw_boxed_list(ui, |ui| {
                    if devices.is_empty() {
                        ui.add_space(18.0);
                        ui.vertical_centered(|ui| {
                            if matches!(state, SessionState::Discovering) {
                                ui.spinner();
                                ui.add_space(6.0);
                                ui.label(RichText::new("Searching for displays...").color(ADW_TEXT_DIM));
                            } else {
                                ui.label(RichText::new("No Displays Found").strong().size(14.0));
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new("Make sure Screen Share / Miracast is enabled on your TV.")
                                        .size(12.0)
                                        .color(ADW_TEXT_DIM),
                                );
                            }
                        });
                        ui.add_space(18.0);
                    } else {
                        for (idx, dev) in devices.iter().enumerate() {
                            if idx > 0 {
                                let sep_rect = ui.allocate_space(Vec2::new(ui.available_width(), 1.0)).1;
                                ui.painter().rect_filled(sep_rect, 0.0, ADW_SEPARATOR);
                            }
                            let selected = self.selected_device_id.as_deref() == Some(dev.id.as_str());
                            let row_bg = if selected {
                                ADW_ACCENT_BLUE.gamma_multiply(0.22)
                            } else {
                                Color32::TRANSPARENT
                            };
                            let resp = egui::Frame::new()
                                .fill(row_bg)
                                .inner_margin(Margin::symmetric(14, 11))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        draw_display_icon(ui, if selected { ADW_ACCENT_BLUE } else { ADW_TEXT_DIM });
                                        ui.add_space(4.0);
                                        ui.vertical(|ui| {
                                            ui.label(RichText::new(&dev.name).size(14.0).strong());
                                            let sub = match dev.protocol {
                                                CastProtocol::MiracastMice => "Miracast - Local Network".into(),
                                                CastProtocol::MiracastP2p => {
                                                    let sig = dev
                                                        .signal_strength
                                                        .map(|s| format!(" - {}%", s))
                                                        .unwrap_or_default();
                                                    format!("Miracast - Wi-Fi Direct{}", sig)
                                                }
                                                CastProtocol::Chromecast => "Chromecast (Discovery)".into(),
                                                _ => dev.protocol.to_string(),
                                            };
                                            ui.label(RichText::new(sub).size(12.0).color(ADW_TEXT_DIM));
                                        });
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if selected {
                                                    draw_checkmark_icon(ui, ADW_ACCENT_BLUE);
                                                }
                                            },
                                        );
                                    });
                                })
                                .response
                                .interact(egui::Sense::click());

                            if resp.hovered() && !selected {
                                ui.painter().rect_filled(resp.rect, 0.0, ADW_CARD_HOVER.gamma_multiply(0.35));
                            }
                            if resp.clicked() {
                                self.selected_device_id = Some(dev.id.clone());
                            }
                        }
                    }
                });
            });

        ui.add_space(12.0);

        // Display Mode selector right on the Main Screen (also live-switches without disconnecting!)
        let mode_title = if is_streaming {
            "Display Mode (switches live)"
        } else {
            "Display Mode"
        };
        ui.label(RichText::new(mode_title).size(13.0).strong().color(ADW_TEXT_DIM));
        ui.add_space(4.0);
        adw_card(ui, |ui| {
            ui.columns(3, |cols| {
                for (idx, (mode, label)) in [
                    (GuiDisplayMode::Extend, "Extend"),
                    (GuiDisplayMode::Mirror, "Mirror"),
                    (GuiDisplayMode::PresentWindow, "Window"),
                ]
                .into_iter()
                .enumerate()
                {
                    let selected = self.gui_display_mode == mode;
                    let btn = egui::Button::new(
                        RichText::new(label)
                            .size(13.0)
                            .strong()
                            .color(if selected { Color32::WHITE } else { ADW_TEXT_PRIMARY }),
                    )
                    .fill(if selected {
                        ADW_ACCENT_BLUE
                    } else {
                        Color32::from_rgb(60, 60, 60)
                    })
                    .min_size(Vec2::new(cols[idx].available_width(), 32.0));
                    if cols[idx].add(btn).clicked() {
                        self.select_display_mode(mode, is_streaming);
                    }
                }
            });
        });

        ui.add_space(14.0);

        let selected_device = self
            .selected_device_id
            .as_deref()
            .and_then(|id| devices.iter().find(|d| d.id == id))
            .cloned();

        let is_connectable = selected_device.as_ref().map_or(false, |d| {
            matches!(
                d.protocol,
                CastProtocol::MiracastP2p | CastProtocol::MiracastMice | CastProtocol::DirectWfd
            )
        });
        let can_connect = is_connectable && !is_connecting && !is_streaming;
        let btn_label = if selected_device.is_some() && !is_connectable {
            "Discovery Only (Not Yet Supported)"
        } else {
            "Connect"
        };
        let connect_btn = egui::Button::new(
            RichText::new(btn_label)
                .size(14.5)
                .strong()
                .color(Color32::WHITE),
        )
        .fill(if can_connect {
            ADW_ACCENT_BLUE
        } else {
            Color32::from_rgb(56, 56, 56)
        })
        .min_size(Vec2::new(ui.available_width(), 40.0));

        if ui.add_enabled(can_connect, connect_btn).clicked() {
            if let Some(dev) = selected_device {
                self.start_connect(dev);
            }
        }
    }

    fn render_advanced_page(&mut self, ui: &mut egui::Ui, state: &SessionState) {
        let is_streaming = matches!(state, SessionState::Streaming { .. });

        egui::ScrollArea::vertical().show(ui, |ui| {
            // 1. DISPLAY GROUP
            adw_group_title(ui, "Display");
            adw_card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(if is_streaming { "Mode (live)" } else { "Mode" });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        for (mode, lbl) in [
                            (GuiDisplayMode::PresentWindow, "Window"),
                            (GuiDisplayMode::Mirror, "Mirror"),
                            (GuiDisplayMode::Extend, "Extend"),
                        ] {
                            if ui.selectable_label(self.gui_display_mode == mode, lbl).clicked() {
                                self.select_display_mode(mode, is_streaming);
                            }
                        }
                    });
                });
                ui.separator();

                match self.gui_display_mode {
                    GuiDisplayMode::Extend => {
                        ui.label(
                            RichText::new("Arrange virtual monitor position & scale anytime in GNOME Display Settings.")
                                .size(11.5)
                                .color(ADW_TEXT_DIM),
                        );
                    }
                    GuiDisplayMode::Mirror => {
                        let mons = self.monitors.read().clone();
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Source:");
                            if ui.selectable_label(self.selected_mirror_connector.is_none(), "Primary").clicked() {
                                self.selected_mirror_connector = None;
                                if is_streaming {
                                    self.apply_live_display_mode();
                                }
                            }
                            for m in mons {
                                let act = self.selected_mirror_connector.as_deref() == Some(&m.connector);
                                if ui.selectable_label(act, &m.connector).clicked() {
                                    self.selected_mirror_connector = Some(m.connector);
                                    if is_streaming {
                                        self.apply_live_display_mode();
                                    }
                                }
                            }
                        });
                    }
                    GuiDisplayMode::PresentWindow => {
                        ui.label(
                            RichText::new("Streams only the selected window, hiding desktop and notifications.")
                                .size(12.0)
                                .color(ADW_TEXT_DIM),
                        );
                    }
                }
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(if is_streaming {
                        "Resolution (next cast)"
                    } else {
                        "Resolution"
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .selectable_label(self.width == 1280 && self.fps == 60, "720p60")
                            .on_hover_text("Silky 60 fps motion on WFD-R1 TVs (e.g. LG webOS)")
                            .clicked()
                        {
                            self.width = 1280;
                            self.height = 720;
                            self.fps = 60;
                        }
                        if ui
                            .selectable_label(self.width == 1920 && self.fps == 30, "1080p30")
                            .on_hover_text("Sharpest 1080p text & desktop on WFD-R1 TVs")
                            .clicked()
                        {
                            self.width = 1920;
                            self.height = 1080;
                            self.fps = 30;
                        }
                        if ui
                            .selectable_label(self.width == 1920 && self.fps == 60, "1080p60")
                            .on_hover_text("Full 1080p60 on bit-8 TVs (falls back to 1080p30 on WFD-R1 TVs)")
                            .clicked()
                        {
                            self.width = 1920;
                            self.height = 1080;
                            self.fps = 60;
                        }
                    });
                });
                if is_streaming {
                    ui.separator();
                    ui.horizontal(|ui| {
                        let f_lbl = if self.freeze_frame { "Resume Screen" } else { "Freeze Screen" };
                        if ui.button(f_lbl).clicked() {
                            self.toggle_freeze();
                        }
                        let b_lbl = if self.blank_screen { "Show TV" } else { "Blank TV" };
                        if ui.button(b_lbl).clicked() {
                            self.toggle_blank();
                        }
                    });
                }
                ui.separator();
                if ui.button("Open GNOME Display Settings...").clicked() {
                    let _ = Command::new("gnome-control-center").arg("display").spawn();
                }
            });

            ui.add_space(12.0);

            // 2. AUDIO GROUP
            adw_group_title(ui, "Audio");
            adw_card(ui, |ui| {
                ui.label(
                    RichText::new("Select native speakers or your casted display directly from the system volume picker.")
                        .size(12.0)
                        .color(ADW_TEXT_DIM),
                );
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label("Codec");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.selectable_value(&mut self.audio_codec, AudioCodec::AacLc48k, "AAC-LC");
                        ui.selectable_value(&mut self.audio_codec, AudioCodec::Lpcm48k, "LPCM (0ms)");
                    });
                });
            });

            ui.add_space(12.0);

            // 3. VIDEO & CONNECTION GROUP
            adw_group_title(ui, "Video & Connection");
            adw_card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Video Codec");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.selectable_value(&mut self.video_codec, VideoCodec::Hevc, "H.265 (WFD-R2)")
                            .on_hover_text("Automatically falls back to H.264 High Profile on WFD-R1 TVs");
                        ui.selectable_value(&mut self.video_codec, VideoCodec::H264, "H.264 High");
                    });
                });
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label("Max Bitrate");
                    let mut mbps = self.bitrate_kbps as f32 / 1000.0;
                    if ui
                        .add(egui::Slider::new(&mut mbps, 4.0..=30.0).suffix(" Mbps").fixed_decimals(0))
                        .changed()
                    {
                        self.bitrate_kbps = (mbps * 1000.0) as u32;
                        if is_streaming {
                            self.apply_live_bitrate(self.bitrate_kbps);
                        }
                    }
                });
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label("Direct IP");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.manual_ip)
                            .desired_width(140.0)
                            .hint_text("192.168.0.210"),
                    );
                    ui.label(":");
                    ui.add(egui::TextEdit::singleline(&mut self.manual_port).desired_width(48.0));
                    if ui.button("Connect").clicked() {
                        if let (Ok(ip), Ok(port)) = (
                            self.manual_ip.trim().parse::<IpAddr>(),
                            self.manual_port.trim().parse::<u16>(),
                        ) {
                            let dev = CastDevice::direct_ip(format!("TV ({})", ip), ip, port);
                            self.page = Page::Devices;
                            self.start_connect(dev);
                        }
                    }
                });
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label("WPS PIN");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.wps_pin)
                            .desired_width(120.0)
                            .hint_text("Optional"),
                    );
                });
                if let Some(ref d) = *self.diagnostics.read() {
                    ui.separator();
                    ui.label(
                        RichText::new(format!("Hardware: {}", d.preferred_encoder))
                            .size(11.5)
                            .color(ADW_TEXT_DIM),
                    );
                }
            });
        });
    }
}

/// Crisp vector-painted status dot (zero missing font glyphs!).
fn draw_status_dot(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(12.0, 12.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.5, color);
}

/// Crisp vector-painted monitor/TV icon.
fn draw_display_icon(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(22.0, 20.0), egui::Sense::hover());
    let p = ui.painter();
    let screen = egui::Rect::from_min_max(
        Pos2::new(rect.left() + 1.0, rect.top() + 2.0),
        Pos2::new(rect.right() - 1.0, rect.bottom() - 5.0),
    );
    p.rect_stroke(screen, 2.5, Stroke::new(1.6, color), egui::StrokeKind::Inside);
    let cx = rect.center().x;
    p.line_segment(
        [Pos2::new(cx, screen.bottom()), Pos2::new(cx, rect.bottom() - 1.5)],
        Stroke::new(1.6, color),
    );
    p.line_segment(
        [Pos2::new(cx - 5.0, rect.bottom() - 1.5), Pos2::new(cx + 5.0, rect.bottom() - 1.5)],
        Stroke::new(1.6, color),
    );
}

/// Crisp vector-painted checkmark icon (zero missing Unicode square!).
fn draw_checkmark_icon(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(18.0, 18.0), egui::Sense::hover());
    let p = ui.painter();
    let p1 = Pos2::new(rect.left() + 3.0, rect.center().y + 0.5);
    let p2 = Pos2::new(rect.center().x - 1.5, rect.bottom() - 4.0);
    let p3 = Pos2::new(rect.right() - 2.5, rect.top() + 4.0);
    p.line_segment([p1, p2], Stroke::new(2.2, color));
    p.line_segment([p2, p3], Stroke::new(2.2, color));
}

fn adw_group_title(ui: &mut egui::Ui, title: &str) {
    ui.label(RichText::new(title).size(12.5).strong().color(ADW_TEXT_DIM));
    ui.add_space(4.0);
}

fn adw_card(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(ADW_CARD_BG)
        .stroke(Stroke::new(1.0, ADW_BORDER))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add_contents(ui);
        });
}

fn adw_boxed_list(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(ADW_CARD_BG)
        .stroke(Stroke::new(1.0, ADW_BORDER))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::ZERO)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add_contents(ui);
        });
}

/// Generates a crisp 64x64 RGBA window icon matching `packaging/corpeti-cast.svg`
/// (dark rounded squircle + blue-to-emerald display frame + cast signal arcs + stand).
fn build_app_icon() -> egui::IconData {
    let size = 64u32;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    for py in 0..size {
        for px in 0..size {
            let x = px as f32 + 0.5;
            let y = py as f32 + 0.5;
            // Rounded square background (r = 14)
            let dx = (x - 32.0).abs() - 18.0;
            let dy = (y - 32.0).abs() - 18.0;
            let dist_bg = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - 14.0;
            if dist_bg > 0.5 {
                continue;
            }
            let bg_alpha = (0.5 - dist_bg).clamp(0.0, 1.0);
            let mut r = 15.0f32;
            let mut g = 23.0f32;
            let mut b = 42.0f32;

            // Blue -> emerald gradient along diagonal
            let t = ((x + y) / 128.0).clamp(0.0, 1.0);
            let gr = 14.0 + t * (16.0 - 14.0);
            let gg = 165.0 + t * (185.0 - 165.0);
            let gb = 233.0 + t * (129.0 - 233.0);

            // Monitor bezel outline: rect [9..55] x [11..43], thickness 3.2
            let mdx = (x - 32.0).abs() - 19.0;
            let mdy = (y - 27.0).abs() - 12.0;
            let mdist = (mdx.max(0.0).hypot(mdy.max(0.0)) + mdx.max(mdy).min(0.0) - 4.0).abs();
            if mdist < 2.1 {
                let a = (2.1 - mdist).clamp(0.0, 1.0);
                r = r * (1.0 - a) + gr * a;
                g = g * (1.0 - a) + gg * a;
                b = b * (1.0 - a) + gb * a;
            }

            // Wi-Fi / Cast signal waves cleanly INSIDE the bottom-left of the screen (16.5, 36.0)
            if x >= 15.0 && x <= 40.0 && y >= 15.0 && y <= 37.5 {
                let d = (x - 16.5).hypot(y - 36.0);
                if d < 2.4 {
                    r = 56.0;
                    g = 189.0;
                    b = 248.0;
                } else if (d - 7.0).abs() < 1.5 && x >= 16.5 && y <= 36.0 {
                    r = 56.0;
                    g = 189.0;
                    b = 248.0;
                } else if (d - 13.0).abs() < 1.5 && x >= 16.5 && y <= 36.0 {
                    r = 52.0;
                    g = 211.0;
                    b = 153.0;
                } else if (d - 19.0).abs() < 1.5 && x >= 16.5 && y <= 36.0 {
                    r = gr;
                    g = gg;
                    b = gb;
                }
            }

            // Sleek monitor stand below screen
            if ((44.0..=49.0).contains(&y) && (28.5..=35.5).contains(&x))
                || ((49.0..=52.5).contains(&y) && (20.0..=44.0).contains(&x))
            {
                r = gr;
                g = gg;
                b = gb;
            }

            let idx = ((py * size + px) * 4) as usize;
            rgba[idx] = r.round() as u8;
            rgba[idx + 1] = g.round() as u8;
            rgba[idx + 2] = b.round() as u8;
            rgba[idx + 3] = (bg_alpha * 255.0).round() as u8;
        }
    }
    egui::IconData {
        rgba,
        width: size,
        height: size,
    }
}
