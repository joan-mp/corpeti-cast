//! Cast media files to a TV over DLNA/UPnP, the way phone "cast" buttons do.
//!
//! Unlike Miracast, nothing is encoded here: the TV is told to play a URL and
//! fetches the file itself from [`MediaServer`], so it plays at the file's own
//! quality with the TV's player (and its remote control).

pub mod http;
pub mod renderer;
pub mod server;
pub mod xml;

pub use renderer::{MediaInfo, Position, Renderer, SubtitleInfo, TransportState, discover};
pub use server::{
    DEFAULT_MEDIA_PORT, MediaServer, MediaSource, Published, find_sidecar_subtitles, local_ip_for,
    mime_for_path,
};

use anyhow::{Result, anyhow};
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
struct Playing {
    renderer: Renderer,
    title: String,
    mime: String,
    subtitle: Option<String>,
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

    /// Serves `source` and tells `renderer` to play it.
    pub async fn play(&self, renderer: Renderer, source: MediaSource) -> Result<()> {
        let local_ip = local_ip_for(renderer.ip)?;
        self.server.clear();
        let media_title = source.title.clone();
        let mime = source.mime.clone();
        let size = source.size;
        let subtitle = source
            .subtitle
            .as_ref()
            .map(|s| (s.mime.clone(), s.extension().to_string(), s.title.clone()));
        let subtitle_name = subtitle.as_ref().map(|s| s.2.clone());
        let published = self.server.publish(Arc::new(source), local_ip);
        let url = published.url;
        info!(
            "Casting '{media_title}' ({mime}, {size} bytes{}) to {} via {url}",
            subtitle
                .as_ref()
                .map(|s| format!(", subtitles {}", s.2))
                .unwrap_or_default(),
            renderer.name
        );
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
        *self.current.lock() = Some(Playing {
            renderer,
            title: media_title,
            mime,
            subtitle: subtitle_name,
        });
        Ok(())
    }

    pub async fn pause(&self) -> Result<()> {
        self.playing()?.renderer.pause().await
    }

    pub async fn resume(&self) -> Result<()> {
        self.playing()?.renderer.play().await
    }

    /// Seeks; renderers that refuse to seek while paused (LG webOS) are resumed for
    /// the seek and paused again.
    pub async fn seek(&self, secs: u64) -> Result<()> {
        let r = self.playing()?.renderer;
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

    pub async fn set_volume(&self, volume: u8) -> Result<()> {
        self.playing()?.renderer.set_volume(volume).await
    }

    /// Stops playback on the TV and stops serving the file.
    pub async fn stop(&self) -> Result<()> {
        let playing = self.current.lock().take();
        self.server.clear();
        match playing {
            Some(p) => p.renderer.stop().await,
            None => Ok(()),
        }
    }

    pub async fn status(&self) -> MediaStatus {
        let Some(p) = self.current.lock().clone() else {
            return MediaStatus::default();
        };
        let mut st = MediaStatus {
            active: true,
            renderer_id: Some(p.renderer.id.clone()),
            renderer_name: Some(p.renderer.name.clone()),
            title: Some(p.title),
            mime: Some(p.mime),
            subtitle: p.subtitle,
            ..MediaStatus::default()
        };
        let (state, pos, vol) = tokio::join!(
            p.renderer.transport_state(),
            p.renderer.position(),
            p.renderer.volume()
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
        st
    }
}
