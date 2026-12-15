//! CastV2 Default Media Receiver (`CC1AD845`) controller + SRT-to-WebVTT converter.
//!
//! Used by `corpeti-dlna`'s unified `MediaCaster` so local videos, music, photos,
//! and subtitles play on Chromecast, Google TV, Android TV, and Nest speakers
//! alongside DLNA/UPnP renderers.

use crate::channel::{APP_DEFAULT_MEDIA_RECEIVER, CastChannel, NS_MEDIA, RunningApp};
use anyhow::{Result, anyhow, bail};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::net::IpAddr;
use std::time::Duration;

/// Playback state reported by the Cast Default Media Receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastPlayerState {
    Playing,
    Paused,
    Buffering,
    Idle,
    Unknown,
}

impl CastPlayerState {
    fn parse(s: &str) -> Self {
        match s {
            "PLAYING" => Self::Playing,
            "PAUSED" => Self::Paused,
            "BUFFERING" | "LOADING" => Self::Buffering,
            "IDLE" => Self::Idle,
            _ => Self::Unknown,
        }
    }
}

/// Snapshot of current Chromecast media playback.
#[derive(Debug, Clone, Default)]
pub struct CastMediaStatus {
    pub state: Option<CastPlayerState>,
    pub position_secs: Option<u64>,
    pub duration_secs: Option<u64>,
    pub volume: Option<u8>,
}

/// Details about media currently playing on a Chromecast (even if launched by another app).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveCastMedia {
    pub app_id: String,
    pub display_name: String,
    pub transport_id: String,
    pub content_id: String,
    pub content_type: String,
    /// The HLS master playlist URL, wherever the sender put it: `contentId`, `contentUrl`,
    /// or inside a custom receiver's JSON source config (e.g. Bitmovin's `{"hls": ...}`).
    #[serde(default)]
    pub hls_url: Option<String>,
    pub stream_type: String,
    /// Media duration as reported by the receiver; `None` for live or not-yet-known.
    #[serde(default)]
    pub duration_secs: Option<f64>,
    pub title: String,
    pub poster_url: Option<String>,
    pub video_width: Option<u32>,
    pub video_height: Option<u32>,
    pub current_time: Option<f64>,
    pub player_state: String,
}

impl ActiveCastMedia {
    /// Returns true when an HTTP(S) HLS playlist was found for the active Chromecast item.
    pub fn is_hls(&self) -> bool {
        self.hls_url.is_some()
    }
}

fn is_http_url(s: &str) -> bool {
    let l = s.trim_start().to_ascii_lowercase();
    l.starts_with("http://") || l.starts_with("https://")
}

/// Finds the HLS playlist URL in a Cast `media` object. The Default Media Receiver and most
/// apps put the URL in `contentId` or `contentUrl`; custom receivers (Bitmovin, Shaka/CAF
/// apps...) often put a JSON source config in `contentId` or `customData` instead.
pub(crate) fn find_hls_url(media: &Value) -> Option<String> {
    let ct = media
        .get("contentType")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let hls_type = ct.contains("mpegurl") || ct.contains("hls");
    for key in ["contentUrl", "contentId"] {
        if let Some(u) = media.get(key).and_then(Value::as_str).map(str::trim)
            && is_http_url(u)
            && (hls_type || u.to_ascii_lowercase().contains(".m3u8"))
        {
            return Some(u.to_string());
        }
    }
    let embedded = media
        .get("contentId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| s.starts_with('{') || s.starts_with('['))
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    embedded
        .iter()
        .chain(media.get("customData"))
        .find_map(|v| hls_in_json(v, 0))
}

/// Looks for an HLS URL in a JSON source config: an `hls` key (a URL string, or an object
/// with `url`/`src`) wins; otherwise the first HTTP(S) string that mentions `.m3u8`.
fn hls_in_json(v: &Value, depth: usize) -> Option<String> {
    if depth > 6 {
        return None;
    }
    if let Some(h) = v.get("hls") {
        let direct = h.as_str().or_else(|| {
            h.get("url")
                .or_else(|| h.get("src"))
                .and_then(Value::as_str)
        });
        if let Some(u) = direct.map(str::trim).filter(|u| is_http_url(u)) {
            return Some(u.to_string());
        }
    }
    match v {
        Value::String(s) if is_http_url(s) && s.to_ascii_lowercase().contains(".m3u8") => {
            Some(s.trim().to_string())
        }
        Value::Array(a) => a.iter().find_map(|x| hls_in_json(x, depth + 1)),
        Value::Object(o) => o.values().find_map(|x| hls_in_json(x, depth + 1)),
        _ => None,
    }
}

/// The title a sender gave the media, if any: Cast metadata first, then a `title` in a
/// custom receiver's JSON source config.
fn find_title(media: &Value) -> Option<String> {
    let from_meta = media
        .get("metadata")
        .and_then(|m| m.get("title"))
        .and_then(Value::as_str);
    let from_source = || {
        media
            .get("contentId")
            .and_then(Value::as_str)
            .and_then(|s| serde_json::from_str::<Value>(s.trim()).ok())
            .and_then(|v| v.get("title").and_then(Value::as_str).map(str::to_string))
    };
    from_meta
        .map(str::to_string)
        .or_else(from_source)
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
}

/// The poster image a sender gave the media: Cast metadata first, then a `poster` in a
/// custom receiver's JSON source config.
fn find_poster(media: &Value) -> Option<String> {
    media
        .get("metadata")
        .and_then(|m| m.get("images"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|img| img.get("url"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            media
                .get("contentId")
                .and_then(Value::as_str)
                .and_then(|s| serde_json::from_str::<Value>(s.trim()).ok())
                .and_then(|v| v.get("poster").and_then(Value::as_str).map(str::to_string))
        })
        .filter(|u| is_http_url(u))
}

/// Connects to a Chromecast and inspects whatever media is currently playing on it
/// (for example, a live TV stream launched from a phone app like 3Cat or RTVE).
pub async fn inspect_active_media(ip: IpAddr, port: u16) -> Result<Option<ActiveCastMedia>> {
    let channel = CastChannel::connect(ip, port).await?;
    let recv = channel.receiver_status().await?;
    let Some(app) = recv
        .apps
        .into_iter()
        .find(|a| !a.transport_id.is_empty() && a.namespaces.iter().any(|n| n == NS_MEDIA))
    else {
        return Ok(None);
    };
    channel.connect_destination(&app.transport_id).await?;
    let resp = channel
        .request(
            &app.transport_id,
            NS_MEDIA,
            json!({ "type": "GET_STATUS" }),
            Duration::from_secs(6),
        )
        .await?;
    let Some(first) = resp
        .get("status")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
    else {
        return Ok(None);
    };
    let Some(media) = first.get("media") else {
        return Ok(None);
    };
    let content_id = media
        .get("contentId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if content_id.is_empty() {
        return Ok(None);
    }
    let content_type = media
        .get("contentType")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let stream_type = media
        .get("streamType")
        .and_then(Value::as_str)
        .unwrap_or("BUFFERED")
        .to_string();
    let title = find_title(media).unwrap_or_else(|| app.display_name.clone());
    let poster_url = find_poster(media);
    let hls_url = find_hls_url(media);
    let duration_secs = media
        .get("duration")
        .and_then(Value::as_f64)
        .filter(|d| *d > 0.0);
    let video_width = first
        .get("videoInfo")
        .and_then(|v| v.get("width"))
        .and_then(Value::as_u64)
        .map(|n| n as u32);
    let video_height = first
        .get("videoInfo")
        .and_then(|v| v.get("height"))
        .and_then(Value::as_u64)
        .map(|n| n as u32);
    let current_time = first.get("currentTime").and_then(Value::as_f64);
    let player_state = first
        .get("playerState")
        .and_then(Value::as_str)
        .unwrap_or("UNKNOWN")
        .to_string();

    Ok(Some(ActiveCastMedia {
        app_id: app.app_id,
        display_name: app.display_name,
        transport_id: app.transport_id,
        content_id,
        content_type,
        hls_url,
        stream_type,
        duration_secs,
        title,
        poster_url,
        video_width,
        video_height,
        current_time,
        player_state,
    }))
}

/// Parameters for loading a media URL onto Chromecast's Default Media Receiver.
#[derive(Debug, Clone)]
pub struct CastMediaLoad {
    pub url: String,
    pub mime: String,
    pub title: String,
    /// Optional WebVTT subtitle URL (must be served with `Access-Control-Allow-Origin: *`).
    pub subtitle_vtt_url: Option<String>,
    pub subtitle_name: Option<String>,
}

/// Persistent CastV2 session attached to the Default Media Receiver (`CC1AD845`).
pub struct ChromecastMediaClient {
    channel: CastChannel,
    app: RunningApp,
    media_session_id: Mutex<Option<i64>>,
}

impl ChromecastMediaClient {
    /// Connects to a Chromecast over TLS and launches (or joins) `CC1AD845`.
    pub async fn connect(ip: IpAddr, port: u16) -> Result<Self> {
        let channel = CastChannel::connect(ip, port).await?;
        Self::from_channel(channel).await
    }

    /// Launches (or joins) `CC1AD845` on an already-connected `CastChannel`.
    pub async fn from_channel(channel: CastChannel) -> Result<Self> {
        let app = channel.launch_app(APP_DEFAULT_MEDIA_RECEIVER).await?;
        Ok(Self {
            channel,
            app,
            media_session_id: Mutex::new(None),
        })
    }

    /// Loads `media` on the Chromecast and begins playback immediately.
    pub async fn load(&self, media: &CastMediaLoad) -> Result<()> {
        let metadata_type = if media.mime.starts_with("audio/") {
            3 // MusicTrackMediaMetadata
        } else if media.mime.starts_with("image/") {
            4 // PhotoMediaMetadata
        } else {
            0 // GenericMediaMetadata
        };

        let mut media_obj = json!({
            "contentId": media.url,
            "contentType": media.mime,
            "streamType": "BUFFERED",
            "metadata": {
                "metadataType": metadata_type,
                "title": media.title,
            },
        });

        let mut payload = json!({
            "type": "LOAD",
            "autoplay": true,
            "currentTime": 0,
        });

        if let Some(sub_url) = &media.subtitle_vtt_url {
            let sub_name = media.subtitle_name.as_deref().unwrap_or("Subtitles");
            media_obj["tracks"] = json!([{
                "trackId": 1,
                "type": "TEXT",
                "trackContentId": sub_url,
                "trackContentType": "text/vtt",
                "name": sub_name,
                "subtype": "SUBTITLES",
            }]);
            media_obj["textTrackStyle"] = json!({
                "backgroundColor": "#00000080",
                "foregroundColor": "#FFFFFFFF",
                "edgeType": "DROP_SHADOW",
                "edgeColor": "#000000FF",
                "fontScale": 1.0,
            });
            payload["activeTrackIds"] = json!([1]);
        }
        payload["media"] = media_obj;

        let resp = self
            .channel
            .request(
                &self.app.transport_id,
                NS_MEDIA,
                payload,
                Duration::from_secs(15),
            )
            .await?;
        if resp.get("type").and_then(Value::as_str) == Some("LOAD_FAILED") {
            bail!("Chromecast failed to load media: {resp}");
        }
        self.record_media_session(&resp);
        Ok(())
    }

    /// Loads a LIVE or BUFFERED stream URL (such as a boosted HLS master playlist) onto `CC1AD845`.
    pub async fn load_stream(
        &self,
        url: &str,
        mime: &str,
        stream_type: &str,
        title: &str,
        poster_url: Option<&str>,
        start_time: Option<f64>,
    ) -> Result<()> {
        let mut metadata = json!({
            "metadataType": 1,
            "title": title,
        });
        if let Some(poster) = poster_url {
            metadata["images"] = json!([{ "url": poster }]);
        }
        let mut payload = json!({
            "type": "LOAD",
            "autoplay": true,
            "media": {
                "contentId": url,
                "contentType": mime,
                "streamType": stream_type,
                "metadata": metadata,
            },
        });
        if stream_type != "LIVE"
            && let Some(t) = start_time
            && t > 1.0
        {
            payload["currentTime"] = json!(t);
        }
        let resp = self
            .channel
            .request(
                &self.app.transport_id,
                NS_MEDIA,
                payload,
                Duration::from_secs(15),
            )
            .await?;
        if resp.get("type").and_then(Value::as_str) == Some("LOAD_FAILED") {
            bail!("Chromecast failed to load boosted stream: {resp}");
        }
        self.record_media_session(&resp);
        Ok(())
    }

    pub async fn play(&self) -> Result<()> {
        let id = self.ensure_media_session().await?;
        let resp = self
            .channel
            .request(
                &self.app.transport_id,
                NS_MEDIA,
                json!({ "type": "PLAY", "mediaSessionId": id }),
                Duration::from_secs(6),
            )
            .await?;
        self.record_media_session(&resp);
        Ok(())
    }

    pub async fn pause(&self) -> Result<()> {
        let id = self.ensure_media_session().await?;
        let resp = self
            .channel
            .request(
                &self.app.transport_id,
                NS_MEDIA,
                json!({ "type": "PAUSE", "mediaSessionId": id }),
                Duration::from_secs(6),
            )
            .await?;
        self.record_media_session(&resp);
        Ok(())
    }

    pub async fn seek(&self, secs: u64) -> Result<()> {
        let id = self.ensure_media_session().await?;
        let resp = self
            .channel
            .request(
                &self.app.transport_id,
                NS_MEDIA,
                json!({
                    "type": "SEEK",
                    "mediaSessionId": id,
                    "currentTime": secs as f64,
                }),
                Duration::from_secs(6),
            )
            .await?;
        self.record_media_session(&resp);
        Ok(())
    }

    pub async fn set_volume(&self, volume: u8) -> Result<()> {
        let level = (volume.min(100) as f64) / 100.0;
        self.channel.set_volume(level).await
    }

    /// Stops media playback and exits the Default Media Receiver session on the TV.
    pub async fn stop(&self) -> Result<()> {
        let session = *self.media_session_id.lock();
        if let Some(id) = session {
            let _ = self
                .channel
                .request(
                    &self.app.transport_id,
                    NS_MEDIA,
                    json!({ "type": "STOP", "mediaSessionId": id }),
                    Duration::from_secs(4),
                )
                .await;
        }
        let _ = self.channel.stop_app(&self.app.session_id).await;
        Ok(())
    }

    pub async fn status(&self) -> Result<CastMediaStatus> {
        let (media_res, recv_res) = tokio::join!(
            self.channel.request(
                &self.app.transport_id,
                NS_MEDIA,
                json!({ "type": "GET_STATUS" }),
                Duration::from_secs(5),
            ),
            self.channel.receiver_status(),
        );
        let media_val = media_res?;
        self.record_media_session(&media_val);

        let mut out = parse_media_status(&media_val);
        if let Ok(recv) = recv_res {
            out.volume = recv
                .volume_level
                .map(|l| (l.clamp(0.0, 1.0) * 100.0).round() as u8);
        }
        Ok(out)
    }

    async fn ensure_media_session(&self) -> Result<i64> {
        let existing = *self.media_session_id.lock();
        if let Some(id) = existing {
            return Ok(id);
        }
        let val = self
            .channel
            .request(
                &self.app.transport_id,
                NS_MEDIA,
                json!({ "type": "GET_STATUS" }),
                Duration::from_secs(5),
            )
            .await?;
        self.record_media_session(&val);
        (*self.media_session_id.lock())
            .ok_or_else(|| anyhow!("no active media session on Chromecast"))
    }

    fn record_media_session(&self, val: &Value) {
        if let Some(id) = val
            .get("status")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|s| s.get("mediaSessionId"))
            .and_then(Value::as_i64)
        {
            *self.media_session_id.lock() = Some(id);
        }
    }
}

fn parse_media_status(val: &Value) -> CastMediaStatus {
    let Some(first) = val
        .get("status")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
    else {
        return CastMediaStatus {
            state: Some(CastPlayerState::Idle),
            ..Default::default()
        };
    };
    let state = first
        .get("playerState")
        .and_then(Value::as_str)
        .map(CastPlayerState::parse);
    let position_secs = first
        .get("currentTime")
        .and_then(Value::as_f64)
        .filter(|t| *t >= 0.0)
        .map(|t| t as u64);
    let duration_secs = first
        .get("media")
        .and_then(|m| m.get("duration"))
        .and_then(Value::as_f64)
        .filter(|d| *d > 0.0)
        .map(|d| d as u64);
    CastMediaStatus {
        state,
        position_secs,
        duration_secs,
        volume: None,
    }
}

/// Converts SubRip (`.srt`) bytes to WebVTT (`text/vtt`) for Chromecast's Default Media Receiver.
///
/// Handles UTF-8 BOM, CRLF line endings, and Windows-1252 / Latin-1 legacy subtitles cleanly.
pub fn srt_to_vtt(srt_bytes: &[u8]) -> Vec<u8> {
    let raw_bytes = srt_bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(srt_bytes);
    let text = match std::str::from_utf8(raw_bytes) {
        Ok(s) => s.to_string(),
        Err(_) => {
            // Legacy Western subtitles are typically Windows-1252 / ISO-8859-1.
            raw_bytes.iter().map(|&b| windows_1252_char(b)).collect()
        }
    };

    let mut out = String::with_capacity(text.len() + 16);
    out.push_str("WEBVTT\n\n");
    for line in text.replace("\r\n", "\n").replace('\r', "\n").lines() {
        let trimmed = line.trim();
        if trimmed.contains("-->") {
            // Convert `HH:MM:SS,mmm --> HH:MM:SS,mmm` to `HH:MM:SS.mmm --> HH:MM:SS.mmm`
            let mut parts = trimmed.splitn(2, "-->");
            if let (Some(left), Some(right)) = (parts.next(), parts.next()) {
                out.push_str(&left.trim().replace(',', "."));
                out.push_str(" --> ");
                // Right side may carry optional cue settings after the timestamp.
                let right = right.trim();
                let mut r_split = right.splitn(2, ' ');
                if let Some(ts) = r_split.next() {
                    out.push_str(&ts.replace(',', "."));
                    if let Some(rest) = r_split.next() {
                        out.push(' ');
                        out.push_str(rest);
                    }
                }
                out.push('\n');
                continue;
            }
        }
        out.push_str(line);
        out.push('\n');
    }
    out.into_bytes()
}

fn windows_1252_char(b: u8) -> char {
    match b {
        0x80 => '\u{20AC}',
        0x82 => '\u{201A}',
        0x83 => '\u{0192}',
        0x84 => '\u{201E}',
        0x85 => '\u{2026}',
        0x86 => '\u{2020}',
        0x87 => '\u{2021}',
        0x88 => '\u{02C6}',
        0x89 => '\u{2030}',
        0x8A => '\u{0160}',
        0x8B => '\u{2039}',
        0x8C => '\u{0152}',
        0x8E => '\u{017D}',
        0x91 => '\u{2018}',
        0x92 => '\u{2019}',
        0x93 => '\u{201C}',
        0x94 => '\u{201D}',
        0x95 => '\u{2022}',
        0x96 => '\u{2013}',
        0x97 => '\u{2014}',
        0x98 => '\u{02DC}',
        0x99 => '\u{2122}',
        0x9A => '\u{0161}',
        0x9B => '\u{203A}',
        0x9C => '\u{0153}',
        0x9E => '\u{017E}',
        0x9F => '\u{0178}',
        other => other as char,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channel::{NS_CONNECTION, NS_RECEIVER, RECEIVER_ID, SENDER_ID};
    use crate::proto::{CastMessage, read_frame, write_frame};

    #[test]
    fn finds_hls_url_in_plain_content_id() {
        let m = json!({ "contentId": "https://cdn.example.com/live/master.m3u8", "contentType": "" });
        assert_eq!(find_hls_url(&m).as_deref(), Some("https://cdn.example.com/live/master.m3u8"));
        let m = json!({ "contentId": "https://cdn.example.com/live/playlist", "contentType": "application/x-mpegURL" });
        assert_eq!(find_hls_url(&m).as_deref(), Some("https://cdn.example.com/live/playlist"));
        let m = json!({ "contentId": "asset-42", "contentUrl": "https://cdn.example.com/a.m3u8?t=1" });
        assert_eq!(find_hls_url(&m).as_deref(), Some("https://cdn.example.com/a.m3u8?t=1"));
    }

    #[test]
    fn finds_hls_url_in_bitmovin_source_config() {
        // What 3Cat's Bitmovin receiver reports: the source config as a JSON string.
        let m = json!({
            "contentId": "{\"subtitleTracks\":[],\"poster\":\"https://img.example.com/p.jpg\",\"progressive\":[],\"options\":{\"startOffset\":-20},\"hls\":\"https://live.example.com/super3-hls/master.m3u8\"}",
            "contentType": "application/json",
            "duration": null,
            "metadata": { "images": [], "metadataType": 0 },
        });
        assert_eq!(
            find_hls_url(&m).as_deref(),
            Some("https://live.example.com/super3-hls/master.m3u8")
        );
        assert_eq!(find_poster(&m).as_deref(), Some("https://img.example.com/p.jpg"));
        assert_eq!(find_title(&m), None);
    }

    #[test]
    fn finds_hls_url_in_custom_data_and_skips_dash_only() {
        let m = json!({
            "contentId": "abc",
            "contentType": "video/mp4",
            "customData": { "sources": [{ "src": "https://x.example.com/v.m3u8", "type": "hls" }] },
        });
        assert_eq!(find_hls_url(&m).as_deref(), Some("https://x.example.com/v.m3u8"));
        let m = json!({
            "contentId": "{\"dash\":\"https://x.example.com/v.mpd\"}",
            "contentType": "application/json",
        });
        assert_eq!(find_hls_url(&m), None);
    }

    #[test]
    fn converts_srt_to_webvtt() {
        let srt = b"\xEF\xBB\xBF1\r\n00:00:01,500 --> 00:00:04,250\r\nHello, world!\r\nSecond line\r\n\r\n2\r\n00:01:02,000 --> 00:01:05,100\r\nBye\r\n";
        let vtt = String::from_utf8(srt_to_vtt(srt)).unwrap();
        assert!(vtt.starts_with("WEBVTT\n\n"));
        assert!(vtt.contains("00:00:01.500 --> 00:00:04.250\nHello, world!\n"));
        assert!(vtt.contains("00:01:02.000 --> 00:01:05.100\nBye\n"));

        // Legacy Windows-1252 subtitle
        let latin = b"1\n00:00:01,000 --> 00:00:02,000\nAdi\xf3s\n";
        let vtt_latin = String::from_utf8(srt_to_vtt(latin)).unwrap();
        assert!(vtt_latin.contains("Adiós"));
    }

    #[tokio::test]
    async fn full_media_playback_lifecycle_against_mock_chromecast() {
        let (client_stream, mut server_stream) = tokio::io::duplex(16 * 1024);
        let server = tokio::spawn(async move {
            let mut state = "PLAYING";
            let mut pos = 0.0f64;
            let mut vol = 0.65f64;
            while let Ok(msg) = read_frame(&mut server_stream).await {
                let v: Value = serde_json::from_str(msg.payload_str().unwrap()).unwrap();
                let req_id = v.get("requestId").and_then(Value::as_u64).unwrap_or(0);
                match (msg.namespace.as_str(), v["type"].as_str()) {
                    (NS_CONNECTION, Some("CONNECT")) => {}
                    (NS_RECEIVER, Some("GET_STATUS")) => {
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
                                        "volume": { "level": vol, "muted": false },
                                        "applications": [{
                                            "appId": APP_DEFAULT_MEDIA_RECEIVER,
                                            "sessionId": "s-1",
                                            "transportId": "t-1",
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
                    (NS_RECEIVER, Some("SET_VOLUME")) => {
                        vol = v["volume"]["level"].as_f64().unwrap();
                        write_frame(
                            &mut server_stream,
                            &CastMessage::utf8(
                                RECEIVER_ID,
                                SENDER_ID,
                                NS_RECEIVER,
                                json!({
                                    "type": "RECEIVER_STATUS",
                                    "requestId": req_id,
                                    "status": { "volume": { "level": vol, "muted": false } }
                                })
                                .to_string(),
                            ),
                        )
                        .await
                        .unwrap();
                    }
                    (NS_RECEIVER, Some("STOP")) => {
                        write_frame(
                            &mut server_stream,
                            &CastMessage::utf8(
                                RECEIVER_ID,
                                SENDER_ID,
                                NS_RECEIVER,
                                json!({ "type": "RECEIVER_STATUS", "requestId": req_id, "status": {} })
                                    .to_string(),
                            ),
                        )
                        .await
                        .unwrap();
                        break;
                    }
                    (NS_MEDIA, Some("LOAD")) => {
                        assert_eq!(v["media"]["tracks"][0]["trackContentType"], "text/vtt");
                        assert_eq!(v["activeTrackIds"], json!([1]));
                        state = "PLAYING";
                        pos = 12.0;
                        write_frame(
                            &mut server_stream,
                            &CastMessage::utf8(
                                "t-1",
                                SENDER_ID,
                                NS_MEDIA,
                                json!({
                                    "type": "MEDIA_STATUS",
                                    "requestId": req_id,
                                    "status": [{
                                        "mediaSessionId": 7,
                                        "playerState": state,
                                        "currentTime": pos,
                                        "media": { "duration": 3600.0 }
                                    }]
                                })
                                .to_string(),
                            ),
                        )
                        .await
                        .unwrap();
                    }
                    (NS_MEDIA, Some("PAUSE")) => {
                        state = "PAUSED";
                        write_frame(
                            &mut server_stream,
                            &CastMessage::utf8(
                                "t-1",
                                SENDER_ID,
                                NS_MEDIA,
                                json!({
                                    "type": "MEDIA_STATUS",
                                    "requestId": req_id,
                                    "status": [{ "mediaSessionId": 7, "playerState": state, "currentTime": pos }]
                                })
                                .to_string(),
                            ),
                        )
                        .await
                        .unwrap();
                    }
                    (NS_MEDIA, Some("SEEK")) => {
                        pos = v["currentTime"].as_f64().unwrap();
                        write_frame(
                            &mut server_stream,
                            &CastMessage::utf8(
                                "t-1",
                                SENDER_ID,
                                NS_MEDIA,
                                json!({
                                    "type": "MEDIA_STATUS",
                                    "requestId": req_id,
                                    "status": [{ "mediaSessionId": 7, "playerState": state, "currentTime": pos }]
                                })
                                .to_string(),
                            ),
                        )
                        .await
                        .unwrap();
                    }
                    (NS_MEDIA, Some("GET_STATUS")) | (NS_MEDIA, Some("STOP")) => {
                        write_frame(
                            &mut server_stream,
                            &CastMessage::utf8(
                                "t-1",
                                SENDER_ID,
                                NS_MEDIA,
                                json!({
                                    "type": "MEDIA_STATUS",
                                    "requestId": req_id,
                                    "status": [{
                                        "mediaSessionId": 7,
                                        "playerState": state,
                                        "currentTime": pos,
                                        "media": { "duration": 3600.0 }
                                    }]
                                })
                                .to_string(),
                            ),
                        )
                        .await
                        .unwrap();
                    }
                    _ => {}
                }
            }
        });

        let ch = CastChannel::from_stream(client_stream);
        let client = ChromecastMediaClient::from_channel(ch).await.unwrap();
        client
            .load(&CastMediaLoad {
                url: "http://192.168.1.10:7280/m/abc.mp4".into(),
                mime: "video/mp4".into(),
                title: "Test Film".into(),
                subtitle_vtt_url: Some("http://192.168.1.10:7280/m/abc.vtt".into()),
                subtitle_name: Some("English".into()),
            })
            .await
            .unwrap();

        client.pause().await.unwrap();
        client.seek(125).await.unwrap();
        client.set_volume(80).await.unwrap();

        let st = client.status().await.unwrap();
        assert_eq!(st.state, Some(CastPlayerState::Paused));
        assert_eq!(st.position_secs, Some(125));
        assert_eq!(st.duration_secs, Some(3600));
        assert_eq!(st.volume, Some(80));

        client.stop().await.unwrap();
        server.await.unwrap();
    }
}
