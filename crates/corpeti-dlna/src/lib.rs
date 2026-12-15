//! Cast media files to a TV over DLNA/UPnP, the way phone "cast" buttons do.
//!
//! Unlike Miracast, nothing is encoded here: the TV is told to play a URL and
//! fetches the file itself from [`MediaServer`], so it plays at the file's own
//! quality with the TV's player (and its remote control).

pub mod http;
pub mod renderer;
pub mod server;
pub mod xml;

pub use renderer::{
    MediaInfo, Position, Renderer, RendererProtocol, SubtitleInfo, TransportState, discover,
};
pub use server::{
    DEFAULT_MEDIA_PORT, MediaServer, MediaSource, Published, find_sidecar_subtitles, local_ip_for,
    mime_for_path,
};

use anyhow::{Result, anyhow, bail};
use corpeti_chromecast::{
    ActiveCastMedia, CastMediaLoad, CastPlayerState, ChromecastMediaClient, HlsBoostPlan,
    build_highest_quality_hls, fetch_url,
    inspect_active_media, srt_to_vtt,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tracing::{info, warn};

/// What the caster is playing, for UIs (serialized over IPC and JNI).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaStatus {
    pub active: bool,
    pub renderer_id: Option<String>,
    pub renderer_name: Option<String>,
    pub title: Option<String>,
    pub mime: Option<String>,
    pub state: Option<TransportState>,
    pub position_secs: Option<u64>,
    pub duration_secs: Option<u64>,
    pub volume: Option<u8>,
    /// Set when the renderer stopped answering.
    pub error: Option<String>,
    /// File name of the external subtitle sent with the media.
    #[serde(default)]
    pub subtitle: Option<String>,
    /// Percent done while the file is being prepared (converted) before playing.
    #[serde(default)]
    pub prepare_progress: Option<u8>,
}

#[derive(Clone)]
enum ActiveBackend {
    Dlna(Renderer),
    Chromecast {
        renderer: Renderer,
        client: Arc<ChromecastMediaClient>,
    },
}

#[derive(Clone)]
struct Playing {
    backend: ActiveBackend,
    title: String,
    mime: String,
    subtitle: Option<String>,
}

impl Playing {
    fn renderer(&self) -> &Renderer {
        match &self.backend {
            ActiveBackend::Dlna(r) | ActiveBackend::Chromecast { renderer: r, .. } => r,
        }
    }
}

fn map_cast_state(s: CastPlayerState) -> TransportState {
    match s {
        CastPlayerState::Playing => TransportState::Playing,
        CastPlayerState::Paused => TransportState::Paused,
        CastPlayerState::Buffering => TransportState::Transitioning,
        CastPlayerState::Idle => TransportState::Stopped,
        CastPlayerState::Unknown => TransportState::Unknown,
    }
}

/// Summary returned when boosting an active Chromecast HLS stream to its highest quality.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoostedCastInfo {
    pub renderer_name: String,
    pub title: String,
    pub stream_type: String,
    pub before_resolution: Option<String>,
    pub target_resolution: String,
    pub bandwidth_kbps: u64,
    pub variant_count: usize,
}

/// A Chromecast that another app is casting a boostable stream to.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BoostableStream {
    pub renderer_id: String,
    pub renderer_name: String,
    /// What the sender called it, when it said.
    pub title: Option<String>,
    /// What the Chromecast is decoding now, when it says.
    pub current_resolution: Option<String>,
    /// The best quality the stream offers.
    pub best_resolution: String,
}

const HLS_MIME: &str = "application/x-mpegurl";
const BOOST_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

/// What a boost works from: the stream on the Chromecast and its best-quality plan.
struct BoostCandidate {
    active: ActiveCastMedia,
    plan: HlsBoostPlan,
    local_ip: std::net::IpAddr,
}

/// Checks that `renderer` is a Chromecast another app is casting an HLS stream to, with
/// more than one quality to choose from, and plans the best one. Errors say why not.
async fn prepare_boost(renderer: &Renderer) -> Result<BoostCandidate> {
    if !renderer.is_chromecast() {
        bail!("'{}' is not a Chromecast device", renderer.name);
    }
    let active = inspect_active_media(renderer.ip, renderer.chromecast_port())
        .await?
        .ok_or_else(|| anyhow!("Nothing is currently playing on '{}'", renderer.name))?;
    let Some(hls_url) = active.hls_url.clone() else {
        bail!(
            "'{}' is playing '{}' ({}), but no HLS (.m3u8) stream URL was found in it; \
             only HLS streams can be boosted",
            renderer.name,
            active.title,
            if active.content_type.is_empty() {
                "unknown type"
            } else {
                &active.content_type
            }
        );
    };
    let local_ip = local_ip_for(renderer.ip)?;
    if hls_url.starts_with(&format!("http://{local_ip}:")) {
        bail!("'{}' is already playing the boosted stream", renderer.name);
    }

    let fetched = fetch_url(&hls_url).await?;
    let manifest_text = String::from_utf8(fetched.bytes)
        .map_err(|_| anyhow!("HLS master playlist is not valid UTF-8"))?;
    let plan = build_highest_quality_hls(&fetched.final_url, &manifest_text)?;
    if plan.variant_count < 2 {
        // Also what an already-boosted stream (ours or another device's) looks like.
        bail!(
            "'{}' is already playing the only quality this stream offers{}",
            renderer.name,
            match (plan.chosen_width, plan.chosen_height) {
                (Some(w), Some(h)) => format!(" ({w}x{h})"),
                _ => String::new(),
            }
        );
    }
    Ok(BoostCandidate {
        active,
        plan,
        local_ip,
    })
}

/// The sender's title, unless it is only the receiver's player engine
/// ("Bitmovin Player v8 - Stable"), which means nothing on the TV or in the app.
fn friendly_title(active: &ActiveCastMedia) -> Option<String> {
    let generic = active.title == active.display_name
        && active.display_name.to_ascii_lowercase().contains("player");
    (!generic && !active.title.is_empty()).then(|| active.title.clone())
}

fn plan_resolution(plan: &HlsBoostPlan) -> String {
    match (plan.chosen_width, plan.chosen_height) {
        (Some(w), Some(h)) => format!("{w}x{h}"),
        _ => format!("{} kbps", plan.chosen_bandwidth / 1000),
    }
}

/// One media server plus the renderer it is currently playing on.
pub struct MediaCaster {
    server: MediaServer,
    current: Mutex<Option<Playing>>,
}

impl MediaCaster {
    /// Binds the media server on `port`, or on a free port if that one is taken
    /// (a firewall may then block the TV).
    pub async fn new(port: u16) -> Result<Self> {
        let server = match MediaServer::bind(port).await {
            Ok(s) => s,
            Err(e) if port != 0 => {
                warn!("{e:#}; using a random port, which a firewall may block");
                MediaServer::bind(0).await?
            }
            Err(e) => return Err(e),
        };
        Ok(Self {
            server,
            current: Mutex::new(None),
        })
    }

    pub fn port(&self) -> u16 {
        self.server.port()
    }

    fn playing(&self) -> Result<Playing> {
        self.current
            .lock()
            .clone()
            .ok_or_else(|| anyhow!("nothing is playing"))
    }

    /// Serves `source` and tells `renderer` (DLNA or Chromecast) to play it.
    pub async fn play(&self, renderer: Renderer, mut source: MediaSource) -> Result<()> {
        let local_ip = local_ip_for(renderer.ip)?;
        self.server.clear();
        let media_title = source.title.clone();
        let mime = source.mime.clone();
        let size = source.size;
        let is_chromecast = renderer.is_chromecast();

        // Chromecast's Default Media Receiver natively renders WebVTT (text/vtt).
        // Transparently convert `.srt` subtitles to WebVTT in-memory so zero ffmpeg is needed.
        if is_chromecast
            && let Some(sub) = source.subtitle.as_ref()
            && sub.mime == "text/srt"
            && let Ok(raw) = sub.read_all()
        {
            let vtt = srt_to_vtt(&raw);
            source.subtitle = Some(Arc::new(MediaSource::from_bytes(
                vtt,
                "text/vtt".into(),
                sub.title.clone(),
            )));
        }

        let subtitle = source
            .subtitle
            .as_ref()
            .map(|s| (s.mime.clone(), s.extension().to_string(), s.title.clone()));
        let subtitle_name = subtitle.as_ref().map(|s| s.2.clone());
        let published = self.server.publish(Arc::new(source), local_ip);
        let url = published.url;
        info!(
            "Casting '{media_title}' ({mime}, {size} bytes{}) to {} ({}) via {url}",
            subtitle
                .as_ref()
                .map(|s| format!(", subtitles {}", s.2))
                .unwrap_or_default(),
            renderer.name,
            renderer.protocol,
        );

        let backend = if is_chromecast {
            let client = match ChromecastMediaClient::connect(renderer.ip, renderer.chromecast_port()).await {
                Ok(c) => Arc::new(c),
                Err(e) => {
                    self.server.clear();
                    return Err(e);
                }
            };
            let vtt_url = published
                .subtitle_url
                .filter(|_| subtitle.as_ref().is_some_and(|(m, _, _)| m == "text/vtt"));
            let load = CastMediaLoad {
                url,
                mime: mime.clone(),
                title: media_title.clone(),
                subtitle_vtt_url: vtt_url,
                subtitle_name: subtitle_name.clone(),
            };
            if let Err(e) = client.load(&load).await {
                self.server.clear();
                return Err(e);
            }
            ActiveBackend::Chromecast { renderer, client }
        } else {
            let media = MediaInfo {
                url,
                title: media_title.clone(),
                mime: mime.clone(),
                size: Some(size),
                subtitle: published
                    .subtitle_url
                    .zip(subtitle)
                    .map(|(url, (mime, format, _))| SubtitleInfo { url, mime, format }),
            };
            if let Err(e) = renderer.load_and_play(&media).await {
                self.server.clear();
                return Err(e);
            }
            ActiveBackend::Dlna(renderer)
        };

        *self.current.lock() = Some(Playing {
            backend,
            title: media_title,
            mime,
            subtitle: subtitle_name,
        });
        Ok(())
    }

    /// The Chromecasts among `renderers` that another app is casting a boostable stream to:
    /// HLS with more than one quality, not boosted yet. Checked in parallel; a Chromecast
    /// that does not answer in time is left out.
    pub async fn boostable_streams(&self, renderers: &[Renderer]) -> Vec<BoostableStream> {
        let boosted_ip = self.current.lock().as_ref().and_then(|p| match &p.backend {
            ActiveBackend::Chromecast { renderer, .. } if p.mime == HLS_MIME => Some(renderer.ip),
            _ => None,
        });
        let mut set = tokio::task::JoinSet::new();
        for r in renderers
            .iter()
            .filter(|r| r.is_chromecast() && r.plays_video() && Some(r.ip) != boosted_ip)
            .cloned()
        {
            set.spawn(async move {
                let c = tokio::time::timeout(BOOST_PROBE_TIMEOUT, prepare_boost(&r))
                    .await
                    .ok()?
                    .ok()?;
                let current_resolution = match (c.active.video_width, c.active.video_height) {
                    (Some(w), Some(h)) if w > 0 && h > 0 => Some(format!("{w}x{h}")),
                    _ => None,
                };
                Some(BoostableStream {
                    renderer_id: r.id.clone(),
                    renderer_name: r.name.clone(),
                    title: friendly_title(&c.active),
                    current_resolution,
                    best_resolution: plan_resolution(&c.plan),
                })
            });
        }
        let mut out = Vec::new();
        while let Some(res) = set.join_next().await {
            if let Ok(Some(b)) = res {
                out.push(b);
            }
        }
        out.sort_by(|a, b| a.renderer_name.cmp(&b.renderer_name));
        out
    }

    /// Inspects whatever HLS stream is currently playing on a Chromecast (e.g. from 3Cat,
    /// RTVE Play, or any live TV/IPTV app), locks its master playlist to the highest resolution
    /// variant (typically 1080p) via our same-origin LAN proxy, and reloads it on `CC1AD845`.
    pub async fn boost_chromecast(&self, renderer: Renderer) -> Result<BoostedCastInfo> {
        let BoostCandidate {
            active,
            plan,
            local_ip,
        } = prepare_boost(&renderer).await?;
        let port = renderer.chromecast_port();

        // Custom receivers (Bitmovin...) often report live channels as BUFFERED with no
        // duration; a media playlist without #EXT-X-ENDLIST is live.
        let stream_type = if active.stream_type == "LIVE" || active.duration_secs.is_some() {
            active.stream_type.clone()
        } else {
            match fetch_url(&plan.chosen_variant_url).await {
                Ok(v) => {
                    let text = String::from_utf8_lossy(&v.bytes);
                    if text.contains("#EXTM3U") && !text.contains("#EXT-X-ENDLIST") {
                        "LIVE".to_string()
                    } else {
                        active.stream_type.clone()
                    }
                }
                Err(e) => {
                    warn!("Could not read HLS variant playlist to detect live: {e:#}");
                    active.stream_type.clone()
                }
            }
        };

        let mut active = active;
        active.title = friendly_title(&active).unwrap_or_else(|| {
            if stream_type == "LIVE" { "Live stream" } else { "Stream" }.into()
        });

        let target_resolution = plan_resolution(&plan);
        self.server.clear();
        let proxy_url = self.server.publish_hls_proxy(
            plan.master_playlist.into_bytes(),
            plan.upstream_base_url,
            local_ip,
        );

        let before_resolution = match (active.video_width, active.video_height) {
            (Some(w), Some(h)) if w > 0 && h > 0 => Some(format!("{w}x{h}")),
            _ => None,
        };
        let bandwidth_kbps = plan.chosen_bandwidth / 1000;

        info!(
            "Boosting Chromecast '{}' ('{}'): {:?} -> {} ({} kbps) via {}",
            renderer.name, active.title, before_resolution, target_resolution, bandwidth_kbps, proxy_url
        );

        let client = Arc::new(ChromecastMediaClient::connect(renderer.ip, port).await?);
        if let Err(e) = client
            .load_stream(
                &proxy_url,
                HLS_MIME,
                &stream_type,
                &active.title,
                active.poster_url.as_deref(),
                active.current_time,
            )
            .await
        {
            self.server.clear();
            return Err(e);
        }

        let renderer_name = renderer.name.clone();
        *self.current.lock() = Some(Playing {
            backend: ActiveBackend::Chromecast { renderer, client },
            title: format!("{} ({})", active.title, target_resolution),
            mime: HLS_MIME.into(),
            subtitle: None,
        });

        Ok(BoostedCastInfo {
            renderer_name,
            title: active.title,
            stream_type,
            before_resolution,
            target_resolution,
            bandwidth_kbps,
            variant_count: plan.variant_count,
        })
    }

    pub async fn pause(&self) -> Result<()> {
        match self.playing()?.backend {
            ActiveBackend::Dlna(r) => r.pause().await,
            ActiveBackend::Chromecast { client, .. } => client.pause().await,
        }
    }

    pub async fn resume(&self) -> Result<()> {
        match self.playing()?.backend {
            ActiveBackend::Dlna(r) => r.play().await,
            ActiveBackend::Chromecast { client, .. } => client.play().await,
        }
    }

    /// Seeks; DLNA renderers that refuse to seek while paused (LG webOS) are resumed for
    /// the seek and paused again.
    pub async fn seek(&self, secs: u64) -> Result<()> {
        match self.playing()?.backend {
            ActiveBackend::Chromecast { client, .. } => client.seek(secs).await,
            ActiveBackend::Dlna(r) => {
                if r.transport_state().await.ok() != Some(TransportState::Paused) {
                    return r.seek(secs).await;
                }
                if r.seek(secs).await.is_ok() {
                    return Ok(());
                }
                r.play().await?;
                let res = r.seek(secs).await;
                r.pause().await?;
                res
            }
        }
    }

    pub async fn set_volume(&self, volume: u8) -> Result<()> {
        match self.playing()?.backend {
            ActiveBackend::Dlna(r) => r.set_volume(volume).await,
            ActiveBackend::Chromecast { client, .. } => client.set_volume(volume).await,
        }
    }

    /// Stops playback on the TV and stops serving the file.
    pub async fn stop(&self) -> Result<()> {
        let playing = self.current.lock().take();
        self.server.clear();
        match playing.map(|p| p.backend) {
            Some(ActiveBackend::Dlna(r)) => r.stop().await,
            Some(ActiveBackend::Chromecast { client, .. }) => client.stop().await,
            None => Ok(()),
        }
    }

    pub async fn status(&self) -> MediaStatus {
        let Some(p) = self.current.lock().clone() else {
            return MediaStatus::default();
        };
        let r = p.renderer();
        let mut st = MediaStatus {
            active: true,
            renderer_id: Some(r.id.clone()),
            renderer_name: Some(r.name.clone()),
            title: Some(p.title.clone()),
            mime: Some(p.mime.clone()),
            subtitle: p.subtitle.clone(),
            ..MediaStatus::default()
        };
        match &p.backend {
            ActiveBackend::Dlna(r) => {
                let (state, pos, vol) = tokio::join!(
                    r.transport_state(),
                    r.position(),
                    r.volume()
                );
                match state {
                    Ok(s) => st.state = Some(s),
                    Err(e) => st.error = Some(format!("{e:#}")),
                }
                if let Ok(pos) = pos {
                    st.position_secs = pos.position_secs;
                    st.duration_secs = pos.duration_secs;
                }
                st.volume = vol.ok();
            }
            ActiveBackend::Chromecast { client, .. } => match client.status().await {
                Ok(cs) => {
                    st.state = cs.state.map(map_cast_state);
                    st.position_secs = cs.position_secs;
                    st.duration_secs = cs.duration_secs;
                    st.volume = cs.volume;
                }
                Err(e) => st.error = Some(format!("{e:#}")),
            },
        }
        st
    }
}
