//! Full Wi-Fi Display (Miracast WFD R1/R2) RTSP 1.0 Control Plane (M1–M16).
//!
//! Implements both:
//! - `RtspSourceServer` (our Linux caster: listens on TCP 7236, performs M1–M7 handshake with TV,
//!   drives M16 keep-alives, and immediately forwards M13 IDR requests / M8 teardown / M9 pause)
//! - `RtspSinkClient` (built-in Miracast Sink simulator for autonomous end-to-end verification!)

use crate::wfd_params::{NegotiatedAudio, NegotiatedVideo, WfdAudioCap, WfdSinkCapabilities, WfdVideoFormat};
use anyhow::{anyhow, bail, Context, Result};
use corpeti_core::{AtomicPipelineMetrics, AudioCodec};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

pub const DEFAULT_WFD_RTSP_PORT: u16 = 7236;
const WFD_REQUIRE_HEADER: &str = "org.wfa.wfd1.0";
const WFD_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(18);

/// Parsed RTSP 1.0 request or response message.
#[derive(Debug, Clone)]
pub enum RtspMessage {
    Request {
        method: String,
        uri: String,
        headers: HashMap<String, String>,
        body: String,
    },
    Response {
        status_code: u16,
        reason: String,
        headers: HashMap<String, String>,
        body: String,
    },
}

impl RtspMessage {
    pub fn cseq(&self) -> u32 {
        let hdrs = match self {
            Self::Request { headers, .. } | Self::Response { headers, .. } => headers,
        };
        hdrs.get("cseq")
            .and_then(|v| v.trim().parse::<u32>().ok())
            .unwrap_or(1)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        let hdrs = match self {
            Self::Request { headers, .. } | Self::Response { headers, .. } => headers,
        };
        hdrs.get(&name.to_ascii_lowercase()).map(|s| s.as_str())
    }
}

/// Reads a single complete RTSP 1.0 message (headers + exact Content-Length body).
pub async fn read_rtsp_message<R: AsyncBufReadExt + Unpin>(reader: &mut R) -> Result<RtspMessage> {
    let mut start_line = String::new();
    loop {
        start_line.clear();
        let n = reader.read_line(&mut start_line).await.context("read RTSP start line")?;
        if n == 0 {
            bail!("RTSP peer closed connection");
        }
        if !start_line.trim().is_empty() {
            break;
        }
    }

    let mut headers = HashMap::new();
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await.context("read RTSP header")?;
        if n == 0 {
            bail!("RTSP EOF while reading headers");
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    let mut body = String::new();
    if content_len > 0 {
        let mut buf = vec![0u8; content_len];
        reader.read_exact(&mut buf).await.context("read RTSP body")?;
        body = String::from_utf8_lossy(&buf).into_owned();
    }

    let trimmed_start = start_line.trim();
    if let Some(rest) = trimmed_start.strip_prefix("RTSP/1.0") {
        let mut parts = rest.trim().splitn(2, ' ');
        let code: u16 = parts
            .next()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| anyhow!("invalid RTSP response line: {}", trimmed_start))?;
        let reason = parts.next().unwrap_or("OK").to_string();
        Ok(RtspMessage::Response {
            status_code: code,
            reason,
            headers,
            body,
        })
    } else {
        let mut parts = trimmed_start.split_whitespace();
        let method = parts
            .next()
            .ok_or_else(|| anyhow!("invalid RTSP request line: {}", trimmed_start))?
            .to_string();
        let uri = parts.next().unwrap_or("*").to_string();
        Ok(RtspMessage::Request {
            method,
            uri,
            headers,
            body,
        })
    }
}

async fn write_rtsp<W: AsyncWriteExt + Unpin>(writer: &mut W, raw: &str) -> Result<()> {
    writer.write_all(raw.as_bytes()).await.context("write RTSP message")?;
    writer.flush().await.context("flush RTSP message")?;
    Ok(())
}

/// Control events emitted by the active RTSP session to the media pipeline.
#[derive(Debug, Clone)]
pub enum RtspControlEvent {
    /// Sink sent M13 (`wfd_idr_request`) -> encoder MUST emit an immediate IDR keyframe!
    IdrRequested,
    /// Sink sent M9 (`PAUSE`).
    Paused,
    /// Sink sent M10 (`PLAY`).
    Resumed,
    /// Sink sent M8 (`TEARDOWN`) or dropped TCP connection.
    Teardown { reason: String },
}

/// Negotiated session parameters ready to start RTP/MPEG-TS streaming.
#[derive(Debug, Clone)]
pub struct NegotiatedSession {
    pub sink_addr: SocketAddr,
    pub sink_rtp_addr: SocketAddr,
    pub local_rtp_port: u16,
    pub session_id: String,
    pub video: NegotiatedVideo,
    pub audio: NegotiatedAudio,
    pub capabilities: WfdSinkCapabilities,
    /// MS-WFDPE latency mode the sink accepted after M4 (`None` if unsupported, refused or off).
    pub sink_latency_mode: Option<&'static str>,
}

/// MS-WFDPE §2.4.1.1 parameter. Sinks that can change their buffering reply
/// `supported` (or their preferred mode) in M3; `none` means fixed buffering.
pub const MS_LATENCY_PARAM: &str = "microsoft_latency_management_capability";

/// Reads the sink's M3 answer for [`MS_LATENCY_PARAM`].
pub fn sink_supports_latency_management(m3_body: &str) -> bool {
    m3_body.lines().any(|line| {
        line.split_once(':').is_some_and(|(k, v)| {
            k.trim().eq_ignore_ascii_case(MS_LATENCY_PARAM)
                && matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "supported" | "low" | "normal" | "high"
                )
        })
    })
}

/// Active RTSP control loop handle (keeps M16 heartbeats & M13 IDR handling alive).
pub struct ActiveRtspSession {
    pub negotiated: NegotiatedSession,
    pub events_rx: mpsc::Receiver<RtspControlEvent>,
    teardown_tx: mpsc::Sender<tokio::sync::oneshot::Sender<()>>,
}

impl ActiveRtspSession {
    /// Sends WFD M5 (`wfd_trigger_method: TEARDOWN`) and waits up to 1.5s for the TV's
    /// M8 `TEARDOWN` + our `200 OK` reply so sinks (especially LG webOS) cleanly exit
    /// Screen Share and immediately reopen MS-MICE port 7250 for reconnections.
    pub async fn request_teardown(&self) {
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        if self.teardown_tx.send(done_tx).await.is_ok() {
            let _ = tokio::time::timeout(Duration::from_millis(1500), done_rx).await;
        }
    }
}

/// Miracast WFD Source RTSP 1.0 Server (runs on our Linux PC).
pub struct RtspSourceServer {
    listener: TcpListener,
    local_addr: SocketAddr,
    sink_latency_mode: Option<&'static str>,
}

impl RtspSourceServer {
    pub async fn bind(bind_addr: SocketAddr) -> Result<Self> {
        let listener = TcpListener::bind(bind_addr)
            .await
            .with_context(|| format!("bind WFD RTSP server on {}", bind_addr))?;
        let local_addr = listener.local_addr()?;
        info!("WFD RTSP Source server listening on {}", local_addr);
        Ok(Self {
            listener,
            local_addr,
            sink_latency_mode: None,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Ask MS-WFDPE sinks for this latency mode (`"low"`, `"normal"`, `"high"`) after M4.
    /// `None` leaves the M3 request exactly as plain WFD.
    pub fn set_sink_latency_mode(&mut self, mode: Option<&'static str>) {
        self.sink_latency_mode = mode;
    }

    /// Waits for a Miracast Sink (TV) to connect, completes the full M1–M7 handshake,
    /// and spawns the background M13/M16 control task.
    pub async fn accept_and_negotiate(
        &self,
        desired_width: u32,
        desired_height: u32,
        desired_fps: u32,
        preferred_audio: AudioCodec,
        local_rtp_port: u16,
        metrics: Arc<AtomicPipelineMetrics>,
        accept_timeout: Duration,
    ) -> Result<ActiveRtspSession> {
        let (stream, peer_addr) = tokio::time::timeout(accept_timeout, self.listener.accept())
            .await
            .context("timed out waiting for Miracast Sink to connect to RTSP port")??;
        let _ = stream.set_nodelay(true);
        let local_ip = stream.local_addr()?.ip();
        info!("Miracast Sink connected to RTSP from {}", peer_addr);

        let (read_half, mut writer) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let mut cseq: u32 = 1;

        // --- M1: Source -> Sink OPTIONS ---
        let m1 = format!(
            "OPTIONS * RTSP/1.0\r\nCSeq: {}\r\nRequire: {}\r\n\r\n",
            cseq, WFD_REQUIRE_HEADER
        );
        cseq += 1;
        write_rtsp(&mut writer, &m1).await?;

        // Some TVs send M2 before replying to M1, or reply to M1 then send M2. Handle both orders cleanly!
        let mut got_m1_ok = false;
        let mut got_m2 = false;
        while !(got_m1_ok && got_m2) {
            let msg = read_rtsp_message(&mut reader).await?;
            match msg {
                RtspMessage::Response { status_code: 200, .. } => {
                    debug!("WFD M1 response: 200 OK");
                    got_m1_ok = true;
                }
                RtspMessage::Request { ref method, .. } if method == "OPTIONS" => {
                    let req_cseq = msg.cseq();
                    let resp = format!(
                        "RTSP/1.0 200 OK\r\nCSeq: {}\r\nPublic: {}, SETUP, TEARDOWN, PLAY, PAUSE, GET_PARAMETER, SET_PARAMETER\r\n\r\n",
                        req_cseq, WFD_REQUIRE_HEADER
                    );
                    write_rtsp(&mut writer, &resp).await?;
                    debug!("WFD M2 handled");
                    got_m2 = true;
                }
                other => {
                    warn!("Unexpected RTSP message during M1/M2: {:?}", other);
                }
            }
        }

        // --- M3: Source -> Sink GET_PARAMETER (query Sink capabilities) ---
        const M3_WFD_PARAMS: &str = "\
wfd_video_formats\r\n\
wfd_audio_codecs\r\n\
wfd_client_rtp_ports\r\n\
wfd_content_protection\r\n\
wfd_uibc_capability\r\n\
wfd_standby_resume_capability\r\n";
        let mut ask_latency = self.sink_latency_mode.is_some();
        let (capabilities, latency_supported) = loop {
            let m3_body = if ask_latency {
                format!("{M3_WFD_PARAMS}{MS_LATENCY_PARAM}\r\n")
            } else {
                M3_WFD_PARAMS.to_string()
            };
            let m3 = format!(
                "GET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\nCSeq: {}\r\nContent-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{}",
                cseq,
                m3_body.len(),
                m3_body
            );
            cseq += 1;
            write_rtsp(&mut writer, &m3).await?;

            match read_rtsp_message(&mut reader).await? {
                RtspMessage::Response { status_code: 200, body, .. } => {
                    info!("WFD M3 sink capabilities:\n{}", body.trim());
                    let caps = WfdSinkCapabilities::parse_m3_body(&body)
                        .context("parse WFD M3 sink capabilities")?;
                    break (caps, ask_latency && sink_supports_latency_management(&body));
                }
                // A strict sink may refuse a parameter it does not know (RTSP 451).
                // Never let the optional extension cost the connection.
                other if ask_latency => {
                    warn!("Sink refused M3 with {MS_LATENCY_PARAM} ({:?}); retrying plain WFD M3", other);
                    ask_latency = false;
                }
                other => bail!("WFD M3 failed: {:?}", other),
            }
        };

        let mut neg_video = capabilities
            .negotiate_video(desired_width, desired_height, desired_fps)
            .context("negotiate WFD video format")?;
        let neg_audio = capabilities.negotiate_audio(preferred_audio);
        if let Some(ref reason) = neg_video.fallback_reason {
            warn!("WFD video mode fallback: {}", reason);
        }
        info!(
            "WFD Negotiated: Video={} | M4='{}' | Audio={} | Sink RTP Port={}",
            neg_video, neg_video.wfd_format_string, neg_audio, capabilities.rtp_port0
        );

        // --- M4: Source -> Sink SET_PARAMETER (configure selected video/audio/transport) ---
        // If a sink rejects a native-derived mode (e.g. bit 8 from native=0x40), automatically retry
        // once with the strict bitmap-only mode so older WFD-R1 TVs always connect cleanly!
        let pres_url = format!("rtsp://{}/wfd1.0/streamid=0", local_ip);
        let send_m4 = |v_str: &str, cseq_num: u32| {
            let body = format!(
                "wfd_video_formats: {}\r\n\
wfd_audio_codecs: {}\r\n\
wfd_presentation_URL: {} none\r\n\
wfd_client_rtp_ports: RTP/AVP/UDP;unicast {} 0 mode=play\r\n",
                v_str, neg_audio.wfd_audio_string, pres_url, capabilities.rtp_port0,
            );
            format!(
                "SET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\nCSeq: {}\r\nContent-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{}",
                cseq_num,
                body.len(),
                body
            )
        };

        let m4 = send_m4(&neg_video.wfd_format_string, cseq);
        cseq += 1;
        write_rtsp(&mut writer, &m4).await?;

        match read_rtsp_message(&mut reader).await? {
            RtspMessage::Response { status_code: 200, .. } => debug!("WFD M4 accepted"),
            first_err => {
                let strict_vid = capabilities.negotiate_video_strict(desired_width, desired_height, desired_fps)?;
                if strict_vid.wfd_format_string != neg_video.wfd_format_string {
                    warn!(
                        "Sink rejected M4 {} ({:?}); retrying with strict bitmap mode {}",
                        neg_video, first_err, strict_vid
                    );
                    neg_video = strict_vid;
                    let m4_retry = send_m4(&neg_video.wfd_format_string, cseq);
                    cseq += 1;
                    write_rtsp(&mut writer, &m4_retry).await?;
                    match read_rtsp_message(&mut reader).await? {
                        RtspMessage::Response { status_code: 200, .. } => {
                            info!("WFD M4 retry accepted: {}", neg_video);
                        }
                        retry_err => bail!("WFD M4 rejected by Sink after strict fallback: {:?}", retry_err),
                    }
                } else {
                    bail!("WFD M4 rejected by Sink: {:?}", first_err);
                }
            }
        }

        // --- MS-WFDPE: request the sink's latency mode before streaming starts ---
        let mut sink_latency_mode = None;
        match (self.sink_latency_mode, latency_supported) {
            (Some(mode), true) => {
                let body = format!("{MS_LATENCY_PARAM}: {mode}\r\n");
                let req = format!(
                    "SET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\nCSeq: {}\r\nContent-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{}",
                    cseq,
                    body.len(),
                    body
                );
                cseq += 1;
                write_rtsp(&mut writer, &req).await?;
                match read_rtsp_message(&mut reader).await? {
                    RtspMessage::Response { status_code: 200, .. } => {
                        info!("Sink accepted MS-WFDPE latency mode '{}'", mode);
                        sink_latency_mode = Some(mode);
                    }
                    other => warn!("Sink refused MS-WFDPE latency mode '{}': {:?}", mode, other),
                }
            }
            (Some(mode), false) => info!(
                "Sink does not advertise {MS_LATENCY_PARAM}; cannot request '{}' (its own buffering applies)",
                mode
            ),
            (None, _) => {}
        }

        // --- M5: Source -> Sink SET_PARAMETER (trigger SETUP) ---
        let m5_body = "wfd_trigger_method: SETUP\r\n";
        let m5 = format!(
            "SET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\nCSeq: {}\r\nContent-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{}",
            cseq,
            m5_body.len(),
            m5_body
        );
        cseq += 1;
        write_rtsp(&mut writer, &m5).await?;

        // Expect M5 200 OK AND Sink's M6 SETUP (again handle either arrival order).
        let session_id = format!("{:08X}", rand::random::<u32>());
        let mut sink_rtp_port = capabilities.rtp_port0;
        let mut got_m5_ok = false;
        let mut got_m6 = false;
        while !(got_m5_ok && got_m6) {
            let msg = read_rtsp_message(&mut reader).await?;
            match msg {
                RtspMessage::Response { status_code: 200, .. } => {
                    got_m5_ok = true;
                }
                RtspMessage::Request { ref method, .. } if method == "SETUP" => {
                    if let Some(transport) = msg.header("transport") {
                        if let Some(port) = parse_client_port(transport) {
                            sink_rtp_port = port;
                        }
                    }
                    let resp = format!(
                        "RTSP/1.0 200 OK\r\nCSeq: {}\r\nSession: {};timeout=60\r\nTransport: RTP/AVP/UDP;unicast;client_port={};server_port={}\r\n\r\n",
                        msg.cseq(),
                        session_id,
                        sink_rtp_port,
                        local_rtp_port
                    );
                    write_rtsp(&mut writer, &resp).await?;
                    debug!("WFD M6 SETUP acknowledged (sink RTP port {})", sink_rtp_port);
                    got_m6 = true;
                }
                other => warn!("Unexpected message during M5/M6: {:?}", other),
            }
        }

        // --- M7: Sink -> Source PLAY ---
        loop {
            let msg = read_rtsp_message(&mut reader).await?;
            match msg {
                RtspMessage::Request { ref method, .. } if method == "PLAY" => {
                    let resp = format!(
                        "RTSP/1.0 200 OK\r\nCSeq: {}\r\nSession: {}\r\n\r\n",
                        msg.cseq(),
                        session_id
                    );
                    write_rtsp(&mut writer, &resp).await?;
                    info!("WFD M7 PLAY received -> STREAMING ACTIVE!");
                    break;
                }
                RtspMessage::Request { ref method, .. } if method == "TEARDOWN" => {
                    bail!("Sink aborted with TEARDOWN before PLAY");
                }
                other => warn!("Ignoring message before M7 PLAY: {:?}", other),
            }
        }

        let sink_rtp_addr = SocketAddr::new(peer_addr.ip(), sink_rtp_port);
        let negotiated = NegotiatedSession {
            sink_addr: peer_addr,
            sink_rtp_addr,
            local_rtp_port,
            session_id: session_id.clone(),
            video: neg_video,
            audio: neg_audio,
            capabilities,
            sink_latency_mode,
        };

        let (events_tx, events_rx) = mpsc::channel(32);
        let (teardown_tx, mut teardown_rx) = mpsc::channel::<tokio::sync::oneshot::Sender<()>>(4);

        // Background RTSP control task (handles M16 keep-alives, M13 IDR requests, M8/M9/M10).
        tokio::spawn(async move {
            let mut keepalive_tick = tokio::time::interval(WFD_KEEPALIVE_INTERVAL);
            keepalive_tick.tick().await; // skip immediate tick
            let mut last_ka_sent: Option<Instant> = None;

            loop {
                tokio::select! {
                    Some(done_tx) = teardown_rx.recv() => {
                        let td_start = Instant::now();
                        let m5_td = format!(
                            "SET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\nCSeq: {}\r\nSession: {}\r\nContent-Type: text/parameters\r\nContent-Length: 30\r\n\r\nwfd_trigger_method: TEARDOWN\r\n",
                            cseq, session_id
                        );
                        info!("RTSP sending M5 TEARDOWN (CSeq={} Session={})", cseq, session_id);
                        let _ = write_rtsp(&mut writer, &m5_td).await;
                        // Complete the WFD §6.1.12 M5 -> M8 handshake: wait briefly for Sink's
                        // `200 OK` + `TEARDOWN` request and reply `200 OK` before closing TCP.
                        let deadline = Instant::now() + Duration::from_millis(1200);
                        let mut got_m8 = false;
                        while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
                            match tokio::time::timeout(rem, read_rtsp_message(&mut reader)).await {
                                Ok(Ok(msg @ RtspMessage::Request { .. })) => {
                                    if let RtspMessage::Request { ref method, .. } = msg {
                                        if method == "TEARDOWN" {
                                            let resp = format!(
                                                "RTSP/1.0 200 OK\r\nCSeq: {}\r\nSession: {}\r\n\r\n",
                                                msg.cseq(),
                                                session_id
                                            );
                                            let _ = write_rtsp(&mut writer, &resp).await;
                                            got_m8 = true;
                                            info!("RTSP completed M5->M8 TEARDOWN handshake in {} ms", td_start.elapsed().as_millis());
                                            break;
                                        }
                                    }
                                }
                                Ok(Ok(RtspMessage::Response { status_code, .. })) => {
                                    info!("RTSP M5 response {} in {} ms", status_code, td_start.elapsed().as_millis());
                                    continue;
                                }
                                Ok(Err(e)) => {
                                    info!("RTSP teardown read ended ({}) in {} ms", e, td_start.elapsed().as_millis());
                                    break;
                                }
                                Err(_) => {
                                    warn!("RTSP M8 TEARDOWN wait timed out after {} ms", td_start.elapsed().as_millis());
                                    break;
                                }
                            }
                        }
                        if !got_m8 {
                            info!("RTSP teardown closing without explicit M8 after {} ms", td_start.elapsed().as_millis());
                        }
                        let _ = done_tx.send(());
                        break;
                    }
                    _ = keepalive_tick.tick() => {
                        // M16 Keep-Alive
                        let ka = format!(
                            "GET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\nCSeq: {}\r\nSession: {}\r\n\r\n",
                            cseq, session_id
                        );
                        cseq += 1;
                        last_ka_sent = Some(Instant::now());
                        if let Err(e) = write_rtsp(&mut writer, &ka).await {
                            let _ = events_tx.send(RtspControlEvent::Teardown {
                                reason: format!("M16 keep-alive write failed: {}", e),
                            }).await;
                            break;
                        }
                    }
                    msg_res = read_rtsp_message(&mut reader) => {
                        match msg_res {
                            Ok(RtspMessage::Response { status_code: 200, .. }) => {
                                if let Some(sent) = last_ka_sent.take() {
                                    let rtt_us = sent.elapsed().as_micros() as u64;
                                    metrics.last_keepalive_rtt_us.store(rtt_us, Ordering::Relaxed);
                                }
                            }
                            Ok(RtspMessage::Request { ref method, ref body, .. }) => {
                                let req_cseq = msg_res.as_ref().unwrap().cseq();
                                match method.as_str() {
                                    "SET_PARAMETER" => {
                                        let resp = format!("RTSP/1.0 200 OK\r\nCSeq: {}\r\n\r\n", req_cseq);
                                        let _ = write_rtsp(&mut writer, &resp).await;
                                        if body.contains("wfd_idr_request") {
                                            metrics.m13_idr_requests.fetch_add(1, Ordering::Relaxed);
                                            let _ = events_tx.send(RtspControlEvent::IdrRequested).await;
                                        }
                                    }
                                    "PAUSE" => {
                                        let resp = format!("RTSP/1.0 200 OK\r\nCSeq: {}\r\nSession: {}\r\n\r\n", req_cseq, session_id);
                                        let _ = write_rtsp(&mut writer, &resp).await;
                                        let _ = events_tx.send(RtspControlEvent::Paused).await;
                                    }
                                    "PLAY" => {
                                        let resp = format!("RTSP/1.0 200 OK\r\nCSeq: {}\r\nSession: {}\r\n\r\n", req_cseq, session_id);
                                        let _ = write_rtsp(&mut writer, &resp).await;
                                        let _ = events_tx.send(RtspControlEvent::Resumed).await;
                                    }
                                    "TEARDOWN" => {
                                        let resp = format!("RTSP/1.0 200 OK\r\nCSeq: {}\r\nSession: {}\r\n\r\n", req_cseq, session_id);
                                        let _ = write_rtsp(&mut writer, &resp).await;
                                        let _ = events_tx.send(RtspControlEvent::Teardown {
                                            reason: "Sink sent TEARDOWN".into(),
                                        }).await;
                                        break;
                                    }
                                    _ => {
                                        let resp = format!("RTSP/1.0 200 OK\r\nCSeq: {}\r\n\r\n", req_cseq);
                                        let _ = write_rtsp(&mut writer, &resp).await;
                                    }
                                }
                            }
                            Ok(_) => {}
                            Err(e) => {
                                let _ = events_tx.send(RtspControlEvent::Teardown {
                                    reason: format!("RTSP connection closed: {}", e),
                                }).await;
                                break;
                            }
                        }
                    }
                }
            }
        });

        Ok(ActiveRtspSession {
            negotiated,
            events_rx,
            teardown_tx,
        })
    }
}

fn parse_client_port(transport: &str) -> Option<u16> {
    for part in transport.split(';') {
        if let Some(val) = part.trim().strip_prefix("client_port=") {
            let first = val.split('-').next()?;
            return first.parse::<u16>().ok();
        }
    }
    None
}

/// Built-in WFD Sink RTSP Client (used by `corpeti-sink` simulator & automated end-to-end tests).
pub struct RtspSinkClient {
    reader: BufReader<tokio::net::tcp::OwnedReadHalf>,
    writer: tokio::net::tcp::OwnedWriteHalf,
    cseq: u32,
    pub session_id: String,
    pub presentation_url: String,
    pub negotiated_m4_body: String,
    /// Value of the MS-WFDPE latency SET_PARAMETER the source sent, if any.
    pub ms_latency_mode: Option<String>,
}

/// How the simulated sink treats MS-WFDPE `microsoft_latency_management_capability`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MockSinkLatency {
    /// Plain WFD sink: ignores the parameter (omits it from M3).
    #[default]
    Absent,
    /// Answers `supported` and accepts the SET_PARAMETER.
    Supported,
    /// Rejects any M3 that names the parameter with RTSP 451.
    RejectsParameter,
}

impl RtspSinkClient {
    /// Connects to a WFD Source RTSP server (e.g. `127.0.0.1:7236`) and completes the full M1–M7
    /// Sink side of the handshake, advertising `rtp_listen_port` and 1080p60 High Profile + LPCM/AAC.
    pub async fn connect_and_play(
        source_rtsp_addr: SocketAddr,
        rtp_listen_port: u16,
        video_caps: Option<WfdVideoFormat>,
    ) -> Result<Self> {
        Self::connect_and_play_with(source_rtsp_addr, rtp_listen_port, video_caps, MockSinkLatency::Absent).await
    }

    pub async fn connect_and_play_with(
        source_rtsp_addr: SocketAddr,
        rtp_listen_port: u16,
        video_caps: Option<WfdVideoFormat>,
        ms_latency: MockSinkLatency,
    ) -> Result<Self> {
        let stream = TcpStream::connect(source_rtsp_addr)
            .await
            .with_context(|| format!("Sink connect to Source RTSP {}", source_rtsp_addr))?;
        let _ = stream.set_nodelay(true);
        let (rh, mut writer) = stream.into_split();
        let mut reader = BufReader::new(rh);
        let mut cseq = 1u32;

        // M1: Wait for Source OPTIONS -> reply 200 OK
        let m1 = read_rtsp_message(&mut reader).await?;
        if let RtspMessage::Request { ref method, .. } = m1 {
            if method != "OPTIONS" {
                bail!("Sink expected M1 OPTIONS, got {}", method);
            }
            let resp = format!(
                "RTSP/1.0 200 OK\r\nCSeq: {}\r\nPublic: {}, GET_PARAMETER, SET_PARAMETER\r\n\r\n",
                m1.cseq(),
                WFD_REQUIRE_HEADER
            );
            write_rtsp(&mut writer, &resp).await?;
        }

        // M2: Sink -> Source OPTIONS
        let m2 = format!(
            "OPTIONS * RTSP/1.0\r\nCSeq: {}\r\nRequire: {}\r\n\r\n",
            cseq, WFD_REQUIRE_HEADER
        );
        cseq += 1;
        write_rtsp(&mut writer, &m2).await?;
        let _ = read_rtsp_message(&mut reader).await?;

        // M3: Wait for Source GET_PARAMETER -> reply with capabilities
        let mut m3 = read_rtsp_message(&mut reader).await?;
        let asks_latency = |m: &RtspMessage| {
            matches!(m, RtspMessage::Request { body, .. } if body.contains(MS_LATENCY_PARAM))
        };
        if ms_latency == MockSinkLatency::RejectsParameter && asks_latency(&m3) {
            let resp = format!("RTSP/1.0 451 Parameter Not Understood\r\nCSeq: {}\r\n\r\n", m3.cseq());
            write_rtsp(&mut writer, &resp).await?;
            m3 = read_rtsp_message(&mut reader).await?;
            if asks_latency(&m3) {
                bail!("Source repeated {} after a 451", MS_LATENCY_PARAM);
            }
        }
        let vf = video_caps.unwrap_or_else(WfdVideoFormat::modern_1080p60_sink);
        let mut m3_resp_body = format!(
            "wfd_video_formats: {}\r\n\
wfd_audio_codecs: {}\r\n\
wfd_client_rtp_ports: RTP/AVP/UDP;unicast {} 0 mode=play\r\n\
wfd_content_protection: none\r\n\
wfd_uibc_capability: none\r\n\
wfd_standby_resume_capability: supported\r\n",
            vf.to_wfd_string(),
            WfdAudioCap::modern_sink_string(),
            rtp_listen_port
        );
        if ms_latency == MockSinkLatency::Supported && asks_latency(&m3) {
            m3_resp_body.push_str(&format!("{MS_LATENCY_PARAM}: supported\r\n"));
        }
        let m3_resp = format!(
            "RTSP/1.0 200 OK\r\nCSeq: {}\r\nContent-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{}",
            m3.cseq(),
            m3_resp_body.len(),
            m3_resp_body
        );
        write_rtsp(&mut writer, &m3_resp).await?;

        // M4: Wait for Source SET_PARAMETER -> extract presentation URL -> reply 200 OK
        let m4 = read_rtsp_message(&mut reader).await?;
        let m4_cseq = m4.cseq();
        let m4_body = match m4 {
            RtspMessage::Request { body, .. } => body,
            other => bail!("Sink expected M4 SET_PARAMETER, got {:?}", other),
        };
        let mut pres_url = format!("rtsp://{}/wfd1.0/streamid=0", source_rtsp_addr.ip());
        for line in m4_body.lines() {
            if let Some(rest) = line.strip_prefix("wfd_presentation_URL:") {
                if let Some(u) = rest.split_whitespace().next() {
                    pres_url = u.to_string();
                }
            }
        }
        write_rtsp(&mut writer, &format!("RTSP/1.0 200 OK\r\nCSeq: {}\r\n\r\n", m4_cseq)).await?;

        // Optional MS-WFDPE latency SET_PARAMETER, then M5 trigger SETUP -> reply 200 OK
        let mut ms_latency_mode = None;
        loop {
            let msg = read_rtsp_message(&mut reader).await?;
            write_rtsp(&mut writer, &format!("RTSP/1.0 200 OK\r\nCSeq: {}\r\n\r\n", msg.cseq())).await?;
            let RtspMessage::Request { body, .. } = &msg else { continue };
            if let Some(v) = body.lines().find_map(|l| l.strip_prefix(MS_LATENCY_PARAM)) {
                if ms_latency != MockSinkLatency::Supported {
                    bail!("Source set {} on a sink that never advertised it", MS_LATENCY_PARAM);
                }
                ms_latency_mode = Some(v.trim_start_matches(':').trim().to_string());
                continue;
            }
            if body.contains("wfd_trigger_method") {
                break;
            }
        }

        // M6: Sink -> Source SETUP
        let m6 = format!(
            "SETUP {} RTSP/1.0\r\nCSeq: {}\r\nTransport: RTP/AVP/UDP;unicast;client_port={}\r\n\r\n",
            pres_url, cseq, rtp_listen_port
        );
        cseq += 1;
        write_rtsp(&mut writer, &m6).await?;
        let m6_resp = read_rtsp_message(&mut reader).await?;
        let session_id = m6_resp
            .header("session")
            .unwrap_or("12345678")
            .split(';')
            .next()
            .unwrap_or("12345678")
            .trim()
            .to_string();

        // M7: Sink -> Source PLAY
        let m7 = format!(
            "PLAY {} RTSP/1.0\r\nCSeq: {}\r\nSession: {}\r\n\r\n",
            pres_url, cseq, session_id
        );
        cseq += 1;
        write_rtsp(&mut writer, &m7).await?;
        let _ = read_rtsp_message(&mut reader).await?;

        Ok(Self {
            reader,
            writer,
            cseq,
            session_id,
            presentation_url: pres_url,
            negotiated_m4_body: m4_body,
            ms_latency_mode,
        })
    }

    /// Sends RTSP M13 (`wfd_idr_request`) to the Source to benchmark IDR recovery latency!
    pub async fn request_idr(&mut self) -> Result<()> {
        let body = "wfd_idr_request\r\n";
        let req = format!(
            "SET_PARAMETER rtsp://localhost/wfd1.0 RTSP/1.0\r\nCSeq: {}\r\nSession: {}\r\nContent-Type: text/parameters\r\nContent-Length: {}\r\n\r\n{}",
            self.cseq,
            self.session_id,
            body.len(),
            body
        );
        self.cseq += 1;
        write_rtsp(&mut self.writer, &req).await?;
        let _ = read_rtsp_message(&mut self.reader).await?;
        Ok(())
    }

    /// Responds to Source M16 keep-alives or handles M5 TEARDOWN trigger.
    pub async fn poll_once(&mut self, timeout: Duration) -> Result<bool> {
        match tokio::time::timeout(timeout, read_rtsp_message(&mut self.reader)).await {
            Ok(Ok(msg)) => {
                if let RtspMessage::Request { ref method, ref body, .. } = msg {
                    let resp = format!("RTSP/1.0 200 OK\r\nCSeq: {}\r\n\r\n", msg.cseq());
                    write_rtsp(&mut self.writer, &resp).await?;
                    if method == "SET_PARAMETER" && body.contains("TEARDOWN") {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Ok(true),
        }
    }

    /// Sends M8 TEARDOWN cleanly.
    pub async fn teardown(&mut self) -> Result<()> {
        let req = format!(
            "TEARDOWN {} RTSP/1.0\r\nCSeq: {}\r\nSession: {}\r\n\r\n",
            self.presentation_url, self.cseq, self.session_id
        );
        self.cseq += 1;
        let _ = write_rtsp(&mut self.writer, &req).await;
        Ok(())
    }
}

/// Helper to pick a reasonable local IP for talking to a given destination IP.
pub fn local_ip_for_target(target: IpAddr) -> Option<IpAddr> {
    let bind_addr = match target {
        IpAddr::V4(_) => "0.0.0.0:0",
        IpAddr::V6(_) => "[::]:0",
    };
    let sock = std::net::UdpSocket::bind(bind_addr).ok()?;
    sock.connect(SocketAddr::new(target, 7236)).ok()?;
    Some(sock.local_addr().ok()?.ip())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Full handshake against each kind of sink; returns what the source recorded and the sink saw.
    async fn handshake_with(
        source_mode: Option<&'static str>,
        sink: MockSinkLatency,
    ) -> (Option<&'static str>, Option<String>) {
        let mut server = RtspSourceServer::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        server.set_sink_latency_mode(source_mode);
        let addr = server.local_addr();
        let metrics = AtomicPipelineMetrics::new_shared(18_000);
        let srv = tokio::spawn(async move {
            server
                .accept_and_negotiate(1920, 1080, 60, AudioCodec::Lpcm48k, 19012, metrics, Duration::from_secs(5))
                .await
                .unwrap()
        });
        let sink = RtspSinkClient::connect_and_play_with(addr, 19010, None, sink).await.unwrap();
        let active = srv.await.unwrap();
        assert_eq!(active.negotiated.sink_rtp_addr.port(), 19010);
        (active.negotiated.sink_latency_mode, sink.ms_latency_mode)
    }

    #[tokio::test]
    async fn ms_latency_mode_is_requested_only_from_sinks_that_support_it() {
        assert_eq!(
            handshake_with(Some("low"), MockSinkLatency::Supported).await,
            (Some("low"), Some("low".to_string()))
        );
        assert_eq!(handshake_with(Some("low"), MockSinkLatency::Absent).await, (None, None));
        // A strict sink answering 451 must still connect, via a plain M3 retry.
        assert_eq!(handshake_with(Some("low"), MockSinkLatency::RejectsParameter).await, (None, None));
        // Disabled: the M3 never mentions the parameter, so even a strict sink is untouched.
        assert_eq!(handshake_with(None, MockSinkLatency::RejectsParameter).await, (None, None));
    }

    #[test]
    fn parses_latency_capability_answers() {
        assert!(sink_supports_latency_management("microsoft_latency_management_capability: supported\r\n"));
        assert!(sink_supports_latency_management("wfd_audio_codecs: none\r\nmicrosoft_latency_management_capability: normal"));
        assert!(!sink_supports_latency_management("microsoft_latency_management_capability: none"));
        assert!(!sink_supports_latency_management("wfd_video_formats: none"));
    }

    #[tokio::test]
    async fn full_m1_to_m7_and_m13_idr_handshake() {
        let server = RtspSourceServer::bind("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = server.local_addr();
        let metrics = AtomicPipelineMetrics::new_shared(18_000);

        let server_metrics = metrics.clone();
        let srv_task = tokio::spawn(async move {
            server
                .accept_and_negotiate(
                    1920,
                    1080,
                    60,
                    AudioCodec::Lpcm48k,
                    19002,
                    server_metrics,
                    Duration::from_secs(5),
                )
                .await
                .unwrap()
        });

        let mut sink = RtspSinkClient::connect_and_play(addr, 19000, None)
            .await
            .unwrap();
        let mut active = srv_task.await.unwrap();

        assert_eq!(active.negotiated.sink_rtp_addr.port(), 19000);
        assert_eq!(active.negotiated.video.width, 1920);
        assert_eq!(active.negotiated.video.height, 1080);
        assert_eq!(active.negotiated.video.fps, 60);
        assert_eq!(active.negotiated.audio.codec, AudioCodec::Lpcm48k);

        // Test M13 IDR Request!
        sink.request_idr().await.unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(2), active.events_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(ev, RtspControlEvent::IdrRequested));
        assert_eq!(metrics.m13_idr_requests.load(Ordering::Relaxed), 1);

        // Test M8 TEARDOWN
        sink.teardown().await.unwrap();
        let ev2 = tokio::time::timeout(Duration::from_secs(2), active.events_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(ev2, RtspControlEvent::Teardown { .. }));
    }
}
