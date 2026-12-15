//! Async CastV2 TLS transport channel (`port 8009`).
//!
//! Manages:
//! - TLS connection (accepting Chromecast's local self-signed/device certificate)
//! - Background reader/writer + automatic 5s `PING`/`PONG` keepalive heartbeats
//! - Virtual transport channels (`CONNECT` / `CLOSE`)
//! - Receiver namespace (`GET_STATUS`, `LAUNCH`, `STOP`, `SET_VOLUME`, `SET_MUTED`)
//! - Request/response correlation by `requestId` + unsolicited message broadcast

use crate::proto::{CastMessage, read_frame, write_frame};
use anyhow::{Context, Result, anyhow, bail};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use serde_json::{Value, json};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;
use tracing::debug;

pub const SENDER_ID: &str = "sender-0";
pub const RECEIVER_ID: &str = "receiver-0";

pub const NS_CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
pub const NS_HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
pub const NS_RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
pub const NS_MEDIA: &str = "urn:x-cast:com.google.cast.media";
pub const NS_WEBRTC: &str = "urn:x-cast:com.google.cast.webrtc";

/// Built-in Google Default Media Receiver app ID (plays URLs + WebVTT subtitles).
pub const APP_DEFAULT_MEDIA_RECEIVER: &str = "CC1AD845";
/// Built-in Chrome Mirroring / Cast Streaming receiver app ID (UDP RTP/RTCP).
pub const APP_CHROME_MIRRORING: &str = "0F5096E8";

/// Running application info returned by `RECEIVER_STATUS`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningApp {
    pub app_id: String,
    pub session_id: String,
    pub transport_id: String,
    pub display_name: String,
    pub namespaces: Vec<String>,
}

/// Device receiver status (`RECEIVER_STATUS`).
#[derive(Debug, Clone, Default)]
pub struct ReceiverStatus {
    pub volume_level: Option<f64>,
    pub muted: Option<bool>,
    pub apps: Vec<RunningApp>,
}

/// Active CastV2 connection to a Chromecast receiver.
pub struct CastChannel {
    tx: mpsc::Sender<CastMessage>,
    incoming_tx: broadcast::Sender<CastMessage>,
    next_req_id: AtomicU32,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for CastChannel {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

impl CastChannel {
    /// Connects to a Chromecast receiver over TLS (`ip:port`, default port 8009)
    /// and establishes the `receiver-0` virtual connection.
    pub async fn connect(ip: IpAddr, port: u16) -> Result<Self> {
        let addr = SocketAddr::new(ip, port);
        let tcp = tokio::time::timeout(Duration::from_secs(6), TcpStream::connect(addr))
            .await
            .with_context(|| format!("timed out connecting to Chromecast at {addr}"))?
            .with_context(|| format!("cannot connect to Chromecast at {addr}"))?;
        let _ = tcp.set_nodelay(true);

        let tls_cfg = build_cast_tls_config()?;
        let connector = TlsConnector::from(Arc::new(tls_cfg));
        let server_name = ServerName::from(ip);
        let tls = tokio::time::timeout(Duration::from_secs(6), connector.connect(server_name, tcp))
            .await
            .with_context(|| format!("TLS handshake timed out with Chromecast at {addr}"))?
            .with_context(|| format!("TLS handshake failed with Chromecast at {addr}"))?;

        let ch = Self::from_stream(tls);
        ch.connect_destination(RECEIVER_ID).await?;
        Ok(ch)
    }

    /// Wraps any async bidirectional stream (TLS or in-memory duplex for testing).
    pub fn from_stream<S>(stream: S) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (mut reader, mut writer) = tokio::io::split(stream);
        let (tx, mut rx) = mpsc::channel::<CastMessage>(64);
        let (incoming_tx, _) = broadcast::channel::<CastMessage>(128);

        let write_task = tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if let Err(e) = write_frame(&mut writer, &msg).await {
                    debug!("CastV2 write loop ended: {e:#}");
                    break;
                }
            }
        });

        let read_tx = tx.clone();
        let read_in = incoming_tx.clone();
        let read_task = tokio::spawn(async move {
            loop {
                match read_frame(&mut reader).await {
                    Ok(msg) => {
                        if msg.namespace == NS_HEARTBEAT
                            && let Some(s) = msg.payload_str()
                            && s.contains("\"PING\"")
                        {
                            let pong = CastMessage::utf8(
                                SENDER_ID,
                                &msg.source_id,
                                NS_HEARTBEAT,
                                r#"{"type":"PONG"}"#,
                            );
                            let _ = read_tx.try_send(pong);
                            continue;
                        }
                        let _ = read_in.send(msg);
                    }
                    Err(e) => {
                        debug!("CastV2 read loop ended: {e:#}");
                        break;
                    }
                }
            }
        });

        let hb_tx = tx.clone();
        let heartbeat_task = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(5));
            interval.tick().await;
            loop {
                interval.tick().await;
                let ping = CastMessage::utf8(SENDER_ID, RECEIVER_ID, NS_HEARTBEAT, r#"{"type":"PING"}"#);
                if hb_tx.send(ping).await.is_err() {
                    break;
                }
            }
        });

        Self {
            tx,
            incoming_tx,
            next_req_id: AtomicU32::new(1),
            tasks: vec![write_task, read_task, heartbeat_task],
        }
    }

    pub fn next_request_id(&self) -> u32 {
        self.next_req_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Subscribes to all incoming CastV2 messages (excluding automatic PING heartbeats).
    pub fn subscribe(&self) -> broadcast::Receiver<CastMessage> {
        self.incoming_tx.subscribe()
    }

    /// Sends a JSON message on `namespace` to `destination_id`.
    pub async fn send_json(
        &self,
        destination_id: &str,
        namespace: &str,
        payload: &Value,
    ) -> Result<()> {
        let msg = CastMessage::utf8(SENDER_ID, destination_id, namespace, payload.to_string());
        self.tx
            .send(msg)
            .await
            .map_err(|_| anyhow!("CastV2 connection closed"))
    }

    /// Opens a CastV2 virtual transport connection to `destination_id`.
    pub async fn connect_destination(&self, destination_id: &str) -> Result<()> {
        self.send_json(
            destination_id,
            NS_CONNECTION,
            &json!({
                "type": "CONNECT",
                "origin": {},
                "senderInfo": {
                    "sdkType": 2,
                    "version": env!("CARGO_PKG_VERSION"),
                    "browserVersion": "CorpetiCast",
                    "platform": 4,
                    "connectionType": 1,
                }
            }),
        )
        .await
    }

    /// Closes a CastV2 virtual transport connection.
    pub async fn close_destination(&self, destination_id: &str) -> Result<()> {
        self.send_json(destination_id, NS_CONNECTION, &json!({ "type": "CLOSE" }))
            .await
    }

    /// Sends a request containing `"requestId"` and waits for the matching reply on the same namespace.
    pub async fn request(
        &self,
        destination_id: &str,
        namespace: &str,
        mut payload: Value,
        timeout: Duration,
    ) -> Result<Value> {
        let req_id = self.next_request_id();
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("requestId".into(), json!(req_id));
        }
        let mut sub = self.subscribe();
        self.send_json(destination_id, namespace, &payload).await?;

        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                bail!("timed out waiting for Chromecast response on {namespace}");
            }
            match tokio::time::timeout(rem, sub.recv()).await {
                Ok(Ok(msg)) => {
                    if msg.namespace != namespace {
                        continue;
                    }
                    let Some(text) = msg.payload_str() else {
                        continue;
                    };
                    let Ok(val) = serde_json::from_str::<Value>(text) else {
                        continue;
                    };
                    if val.get("requestId").and_then(Value::as_u64) == Some(req_id as u64) {
                        if let Some(err) = cast_error_message(&val) {
                            bail!("Chromecast rejected request: {err}");
                        }
                        return Ok(val);
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    bail!("Chromecast closed the connection");
                }
                Err(_) => bail!("timed out waiting for Chromecast response on {namespace}"),
            }
        }
    }

    /// Queries the Chromecast's current receiver status (running apps + volume).
    pub async fn receiver_status(&self) -> Result<ReceiverStatus> {
        let val = self
            .request(
                RECEIVER_ID,
                NS_RECEIVER,
                json!({ "type": "GET_STATUS" }),
                Duration::from_secs(5),
            )
            .await?;
        Ok(parse_receiver_status(&val))
    }

    /// Launches `app_id` (or reuses it if already running) and connects to its `transport_id`.
    pub async fn launch_app(&self, app_id: &str) -> Result<RunningApp> {
        if let Ok(st) = self.receiver_status().await
            && let Some(app) = st.apps.into_iter().find(|a| a.app_id == app_id)
        {
            self.connect_destination(&app.transport_id).await?;
            return Ok(app);
        }

        let val = self
            .request(
                RECEIVER_ID,
                NS_RECEIVER,
                json!({ "type": "LAUNCH", "appId": app_id }),
                Duration::from_secs(12),
            )
            .await?;
        let st = parse_receiver_status(&val);
        let app = st
            .apps
            .into_iter()
            .find(|a| a.app_id == app_id)
            .ok_or_else(|| anyhow!("Chromecast launched {app_id} but reported no active session"))?;
        self.connect_destination(&app.transport_id).await?;
        Ok(app)
    }

    /// Stops a running receiver application by `session_id`.
    pub async fn stop_app(&self, session_id: &str) -> Result<()> {
        let _ = self
            .request(
                RECEIVER_ID,
                NS_RECEIVER,
                json!({ "type": "STOP", "sessionId": session_id }),
                Duration::from_secs(5),
            )
            .await?;
        Ok(())
    }

    /// Sets device volume (`0.0..=1.0`).
    pub async fn set_volume(&self, level: f64) -> Result<()> {
        let level = level.clamp(0.0, 1.0);
        let _ = self
            .request(
                RECEIVER_ID,
                NS_RECEIVER,
                json!({ "type": "SET_VOLUME", "volume": { "level": level } }),
                Duration::from_secs(5),
            )
            .await?;
        Ok(())
    }

    /// Sets mute state.
    pub async fn set_muted(&self, muted: bool) -> Result<()> {
        let _ = self
            .request(
                RECEIVER_ID,
                NS_RECEIVER,
                json!({ "type": "SET_VOLUME", "volume": { "muted": muted } }),
                Duration::from_secs(5),
            )
            .await?;
        Ok(())
    }
}

fn cast_error_message(val: &Value) -> Option<String> {
    let ty = val.get("type").and_then(Value::as_str)?;
    match ty {
        "LOAD_FAILED" | "LOAD_CANCELLED" | "INVALID_REQUEST" | "LAUNCH_ERROR" => {
            let reason = val
                .get("reason")
                .or_else(|| val.get("detailedErrorCode"))
                .map(|v| v.to_string())
                .unwrap_or_default();
            Some(if reason.is_empty() {
                ty.to_string()
            } else {
                format!("{ty} ({reason})")
            })
        }
        _ => None,
    }
}

pub fn parse_receiver_status(val: &Value) -> ReceiverStatus {
    let status = val.get("status").unwrap_or(val);
    let vol = status.get("volume");
    let volume_level = vol.and_then(|v| v.get("level")).and_then(Value::as_f64);
    let muted = vol.and_then(|v| v.get("muted")).and_then(Value::as_bool);
    let apps = status
        .get("applications")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|a| {
            let app_id = a.get("appId")?.as_str()?.to_string();
            let session_id = a.get("sessionId")?.as_str()?.to_string();
            let transport_id = a
                .get("transportId")
                .and_then(Value::as_str)
                .unwrap_or(&session_id)
                .to_string();
            let display_name = a
                .get("displayName")
                .and_then(Value::as_str)
                .unwrap_or(&app_id)
                .to_string();
            let namespaces = a
                .get("namespaces")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|n| n.get("name").and_then(Value::as_str).map(str::to_string))
                .collect();
            Some(RunningApp {
                app_id,
                session_id,
                transport_id,
                display_name,
                namespaces,
            })
        })
        .collect();
    ReceiverStatus {
        volume_level,
        muted,
        apps,
    }
}

/// Chromecast devices present self-signed device certificates on LAN port 8009.
/// Like `pychromecast`, `rust_cast`, and `gnome-network-displays`, we accept the
/// receiver's TLS certificate without public CA validation.
#[derive(Debug)]
struct AcceptChromecastCert;

impl ServerCertVerifier for AcceptChromecastCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::RSA_PKCS1_SHA512,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::ED25519,
        ]
    }
}

#[allow(deprecated)]
fn build_cast_tls_config() -> Result<ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("configuring rustls protocol versions")?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptChromecastCert))
        .with_no_client_auth();
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn launch_app_and_heartbeat_pong_over_mock_stream() {
        let (client_stream, mut server_stream) = tokio::io::duplex(8192);
        let server = tokio::spawn(async move {
            // 1. Send a PING to the client and expect PONG back.
            write_frame(
                &mut server_stream,
                &CastMessage::utf8(RECEIVER_ID, SENDER_ID, NS_HEARTBEAT, r#"{"type":"PING"}"#),
            )
            .await
            .unwrap();

            let mut saw_pong = false;
            loop {
                let msg = read_frame(&mut server_stream).await.unwrap();
                let v: Value = serde_json::from_str(msg.payload_str().unwrap()).unwrap();
                match (msg.namespace.as_str(), v["type"].as_str()) {
                    (NS_HEARTBEAT, Some("PONG")) => saw_pong = true,
                    (NS_RECEIVER, Some("GET_STATUS")) => {
                        let req_id = v["requestId"].as_u64().unwrap();
                        write_frame(
                            &mut server_stream,
                            &CastMessage::utf8(
                                RECEIVER_ID,
                                SENDER_ID,
                                NS_RECEIVER,
                                json!({
                                    "type": "RECEIVER_STATUS",
                                    "requestId": req_id,
                                    "status": { "volume": { "level": 0.5, "muted": false }, "applications": [] }
                                })
                                .to_string(),
                            ),
                        )
                        .await
                        .unwrap();
                    }
                    (NS_RECEIVER, Some("LAUNCH")) => {
                        let req_id = v["requestId"].as_u64().unwrap();
                        let app_id = v["appId"].as_str().unwrap();
                        write_frame(
                            &mut server_stream,
                            &CastMessage::utf8(
                                RECEIVER_ID,
                                SENDER_ID,
                                NS_RECEIVER,
                                json!({
                                    "type": "RECEIVER_STATUS",
                                    "requestId": req_id,
                                    "status": {
                                        "applications": [{
                                            "appId": app_id,
                                            "sessionId": "sess-1",
                                            "transportId": "web-42",
                                            "displayName": "Default Media Receiver",
                                            "namespaces": [{"name": NS_MEDIA}]
                                        }]
                                    }
                                })
                                .to_string(),
                            ),
                        )
                        .await
                        .unwrap();
                    }
                    (NS_CONNECTION, Some("CONNECT")) if msg.destination_id == "web-42" => {
                        assert!(saw_pong, "client should have replied PONG to server PING");
                        break;
                    }
                    _ => {}
                }
            }
        });

        let ch = CastChannel::from_stream(client_stream);
        let app = ch.launch_app(APP_DEFAULT_MEDIA_RECEIVER).await.unwrap();
        assert_eq!(app.session_id, "sess-1");
        assert_eq!(app.transport_id, "web-42");
        server.await.unwrap();
    }
}
