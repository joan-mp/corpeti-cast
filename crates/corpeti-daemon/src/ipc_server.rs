//! Unix Domain Socket JSON-RPC IPC Server for `corpeti-castd`.

use crate::engine::{CastEngine, LiveCommand};
use anyhow::{Context, Result};
use corpeti_core::{default_ipc_socket_path, DaemonRequest, DaemonResponse};
use corpeti_media::{cleanup_stale_virtual_sinks, collect_diagnostics, DisplayManager};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tracing::{error, info, warn};

/// Runs the `corpeti-castd` background daemon listening on a Unix domain socket.
pub async fn run_daemon(socket_path: Option<PathBuf>) -> Result<()> {
    let sock_path = socket_path.unwrap_or_else(default_ipc_socket_path);
    if sock_path.exists() {
        let _ = std::fs::remove_file(&sock_path);
    }

    let listener = UnixListener::bind(&sock_path)
        .with_context(|| format!("bind daemon IPC socket at {}", sock_path.display()))?;
    info!("corpeti-castd listening on {}", sock_path.display());

    cleanup_stale_virtual_sinks();

    let engine = CastEngine::new();

    // Handle SIGINT / SIGTERM cleanly so active virtual monitors & PipeWire audio sinks ALWAYS restore!
    let sig_engine = engine.clone();
    let sig_path = sock_path.clone();
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = async {
                    if let Some(ref mut s) = sigterm {
                        s.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        info!("corpeti-castd received shutdown signal -> cleaning up active cast...");
        sig_engine.stop_cast().await;
        let _ = std::fs::remove_file(&sig_path);
        std::process::exit(0);
    });

    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let eng = engine.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_ipc_client(stream, eng).await {
                        warn!("IPC client error: {:#}", e);
                    }
                });
            }
            Err(e) => error!("IPC accept error: {}", e),
        }
    }
}

async fn handle_ipc_client(stream: UnixStream, engine: Arc<CastEngine>) -> Result<()> {
    let (rh, mut wh) = stream.into_split();
    let mut reader = BufReader::new(rh);
    let mut line = String::new();

    while reader.read_line(&mut line).await? > 0 {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            line.clear();
            continue;
        }
        let resp = match serde_json::from_str::<DaemonRequest>(trimmed) {
            Ok(req) => dispatch_request(req, &engine).await,
            Err(e) => DaemonResponse::Error {
                message: format!("invalid JSON request: {}", e),
            },
        };
        let mut out = serde_json::to_string(&resp)?;
        out.push('\n');
        wh.write_all(out.as_bytes()).await?;
        wh.flush().await?;
        line.clear();
    }
    Ok(())
}

async fn dispatch_request(req: DaemonRequest, engine: &Arc<CastEngine>) -> DaemonResponse {
    match req {
        DaemonRequest::Ping => DaemonResponse::Pong {
            version: env!("CARGO_PKG_VERSION").to_string(),
        },
        DaemonRequest::ListDevices => DaemonResponse::Devices {
            devices: engine.devices.read().clone(),
        },
        DaemonRequest::StartScan { duration_secs } => match engine.scan_devices(duration_secs).await {
            Ok(devices) => DaemonResponse::Devices { devices },
            Err(e) => DaemonResponse::Error {
                message: format!("scan failed: {:#}", e),
            },
        },
        DaemonRequest::Connect { device, config } => match engine.start_cast(device, config).await {
            Ok(()) => DaemonResponse::Ok {
                message: "Cast session starting".into(),
            },
            Err(e) => DaemonResponse::Error {
                message: format!("connect failed: {:#}", e),
            },
        },
        DaemonRequest::Disconnect => {
            engine.stop_cast().await;
            DaemonResponse::Ok {
                message: "Disconnected cleanly".into(),
            }
        }
        DaemonRequest::GetStatus => DaemonResponse::Status {
            state: engine.state.read().clone(),
            config: engine.active_config.read().clone(),
            telemetry: engine.latest_telemetry.read().clone(),
        },
        DaemonRequest::SetAudioMode { mode } => match engine.send_live_command(LiveCommand::SetAudioMode(mode)).await {
            Ok(()) => DaemonResponse::Ok {
                message: format!("Audio routing set to {}", mode),
            },
            Err(e) => DaemonResponse::Error {
                message: format!("{:#}", e),
            },
        },
        DaemonRequest::SetDisplayMode { mode } => match engine.send_live_command(LiveCommand::SetDisplayMode(mode)).await {
            Ok(()) => DaemonResponse::Ok {
                message: "Display mode updated".into(),
            },
            Err(e) => DaemonResponse::Error {
                message: format!("{:#}", e),
            },
        },
        DaemonRequest::SetBitrate { bitrate_kbps } => {
            match engine.send_live_command(LiveCommand::SetBitrate(bitrate_kbps)).await {
                Ok(()) => DaemonResponse::Ok {
                    message: format!("Bitrate updated to {} kbps", bitrate_kbps),
                },
                Err(e) => DaemonResponse::Error {
                    message: format!("{:#}", e),
                },
            }
        }
        DaemonRequest::ForceIdr => match engine.send_live_command(LiveCommand::ForceIdr).await {
            Ok(()) => DaemonResponse::Ok {
                message: "Hardware IDR keyframe injected".into(),
            },
            Err(e) => DaemonResponse::Error {
                message: format!("{:#}", e),
            },
        },
        DaemonRequest::PresentUrl {
            url,
            open_speaker_notes,
        } => match engine.present_url(&url, open_speaker_notes).await {
            Ok(msg) => DaemonResponse::Ok { message: msg },
            Err(e) => DaemonResponse::Error {
                message: format!("present failed: {:#}", e),
            },
        },
        DaemonRequest::SetBlankScreen { enabled } => {
            match engine.send_live_command(LiveCommand::SetBlankScreen(enabled)).await {
                Ok(()) => DaemonResponse::Ok {
                    message: format!("Blank screen {}", if enabled { "ON" } else { "OFF" }),
                },
                Err(e) => DaemonResponse::Error {
                    message: format!("{:#}", e),
                },
            }
        }
        DaemonRequest::SetFreezeFrame { enabled } => {
            match engine.send_live_command(LiveCommand::SetFreezeFrame(enabled)).await {
                Ok(()) => DaemonResponse::Ok {
                    message: format!("Freeze frame {}", if enabled { "ON" } else { "OFF" }),
                },
                Err(e) => DaemonResponse::Error {
                    message: format!("{:#}", e),
                },
            }
        }
        DaemonRequest::ListMonitors => match DisplayManager::list_monitors().await {
            Ok(monitors) => DaemonResponse::Monitors { monitors },
            Err(e) => DaemonResponse::Error {
                message: format!("list monitors failed: {:#}", e),
            },
        },
        DaemonRequest::Diagnostics => DaemonResponse::Diagnostics {
            diag: collect_diagnostics().await,
        },
        DaemonRequest::ListRenderers { duration_secs } => match engine.media.discover(duration_secs).await {
            Ok(renderers) => DaemonResponse::Renderers { renderers },
            Err(e) => DaemonResponse::Error {
                message: format!("media player search failed: {:#}", e),
            },
        },
        DaemonRequest::PlayMedia { path, renderer, subtitle, prepare, start_at, resume } => {
            let req = crate::media::PlayRequest { path, renderer, subtitle, prepare, start_at, resume };
            match engine.media.play(engine, req).await {
                Ok(message) => DaemonResponse::Ok { message },
                Err(e) => DaemonResponse::Error {
                    message: format!("{:#}", e),
                },
            }
        }
        DaemonRequest::MediaControl { action } => match engine.media.control(action).await {
            Ok(message) => DaemonResponse::Ok { message },
            Err(e) => DaemonResponse::Error {
                message: format!("{:#}", e),
            },
        },
        DaemonRequest::ProbeMedia { path } => match crate::media::probe(&path).await {
            Ok(probe) => DaemonResponse::MediaProbe { probe },
            Err(e) => DaemonResponse::Error {
                message: format!("{:#}", e),
            },
        },
        DaemonRequest::GetMediaStatus => DaemonResponse::MediaStatus {
            media: engine.media.status().await,
        },
        DaemonRequest::ListBoostable => DaemonResponse::Boostable {
            streams: engine.media.boostable_streams().await,
        },
        DaemonRequest::BoostCast { renderer } => {
            match engine.media.boost_chromecast(engine, renderer.as_deref()).await {
                Ok(message) => DaemonResponse::Ok { message },
                Err(e) => DaemonResponse::Error {
                    message: format!("{:#}", e),
                },
            }
        }
    }
}
