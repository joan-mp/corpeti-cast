//! HTTP server the renderer streams the media from.
//!
//! Only files published here are reachable, each under an unguessable token path;
//! URL paths are never mapped onto the filesystem. HEAD, `Range` (206/416) and the
//! DLNA transfer headers are supported because TVs probe, seek and open several
//! connections at once.

use crate::renderer::DLNA_FEATURES;
use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::fs::File;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

/// Default TCP port of the media server (open it in the firewall for the LAN).
pub const DEFAULT_MEDIA_PORT: u16 = 7280;
const CHUNK: usize = 256 * 1024;

enum MediaData {
    File(File),
    Bytes(Arc<Vec<u8>>),
}

/// A readable media file (opened by path on Linux, a file descriptor from Android,
/// or an in-memory buffer such as an SRT-to-WebVTT converted subtitle).
pub struct MediaSource {
    data: MediaData,
    pub size: u64,
    pub mime: String,
    pub title: String,
    /// External subtitle file served and announced alongside the media.
    pub subtitle: Option<Arc<MediaSource>>,
}

impl MediaSource {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        let title = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Video".into());
        let mime = mime_for_path(path)
            .filter(|m| !is_subtitle_mime(m))
            .with_context(|| {
                format!(
                    "{} is not a known video, audio or image type",
                    path.display()
                )
            })?;
        Self::from_file(file, mime.to_string(), title)
    }

    /// Opens an external subtitle file (`.srt`, `.vtt`, `.ass`, ...).
    pub fn open_subtitle(path: &Path) -> Result<Self> {
        let file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        let mime = mime_for_path(path)
            .filter(|m| is_subtitle_mime(m))
            .with_context(|| format!("{} is not a known subtitle type", path.display()))?;
        let title = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        Self::from_file(file, mime.to_string(), title)
    }

    /// Attaches an external subtitle file.
    pub fn with_subtitle(mut self, subtitle: Option<MediaSource>) -> Self {
        self.subtitle = subtitle.map(Arc::new);
        self
    }

    /// Wraps an open file; it must be a regular file so it can be read at any offset.
    pub fn from_file(file: File, mime: String, title: String) -> Result<Self> {
        let meta = file.metadata()?;
        if !meta.is_file() {
            bail!("not a regular file (streams and pipes cannot be seeked)");
        }
        Ok(Self {
            data: MediaData::File(file),
            size: meta.len(),
            mime,
            title,
            subtitle: None,
        })
    }

    /// Wraps in-memory bytes (for example, an `.srt` subtitle converted to WebVTT for Chromecast).
    pub fn from_bytes(bytes: Vec<u8>, mime: String, title: String) -> Self {
        let size = bytes.len() as u64;
        Self {
            data: MediaData::Bytes(Arc::new(bytes)),
            size,
            mime,
            title,
            subtitle: None,
        }
    }

    /// Reads the full contents of a small source (such as a subtitle file).
    pub fn read_all(&self) -> std::io::Result<Vec<u8>> {
        let mut out = vec![0u8; self.size as usize];
        let mut off = 0usize;
        while off < out.len() {
            let n = self.read_at(&mut out[off..], off as u64)?;
            if n == 0 {
                out.truncate(off);
                break;
            }
            off += n;
        }
        Ok(out)
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        match &self.data {
            MediaData::File(file) => {
                #[cfg(unix)]
                {
                    std::os::unix::fs::FileExt::read_at(file, buf, offset)
                }
                #[cfg(windows)]
                {
                    std::os::windows::fs::FileExt::seek_read(file, buf, offset)
                }
            }
            MediaData::Bytes(bytes) => {
                let start = (offset as usize).min(bytes.len());
                let avail = &bytes[start..];
                let n = avail.len().min(buf.len());
                buf[..n].copy_from_slice(&avail[..n]);
                Ok(n)
            }
        }
    }

    pub fn extension(&self) -> &'static str {
        EXTENSIONS
            .iter()
            .find(|(_, m)| *m == self.mime)
            .map_or("bin", |(e, _)| e)
    }
}

const EXTENSIONS: &[(&str, &str)] = &[
    ("mp4", "video/mp4"),
    ("m4v", "video/mp4"),
    ("mkv", "video/x-matroska"),
    ("webm", "video/webm"),
    ("avi", "video/x-msvideo"),
    ("mov", "video/quicktime"),
    ("ts", "video/mp2t"),
    ("m2ts", "video/mp2t"),
    ("mts", "video/mp2t"),
    ("mpg", "video/mpeg"),
    ("mpeg", "video/mpeg"),
    ("wmv", "video/x-ms-wmv"),
    ("flv", "video/x-flv"),
    ("3gp", "video/3gpp"),
    ("mp3", "audio/mpeg"),
    ("m4a", "audio/mp4"),
    ("aac", "audio/aac"),
    ("flac", "audio/flac"),
    ("ogg", "audio/ogg"),
    ("opus", "audio/ogg"),
    ("wav", "audio/wav"),
    ("srt", "text/srt"),
    ("vtt", "text/vtt"),
    ("ass", "text/x-ssa"),
    ("ssa", "text/x-ssa"),
    ("smi", "smi/caption"),
    ("jpg", "image/jpeg"),
    ("jpeg", "image/jpeg"),
    ("png", "image/png"),
];

fn is_subtitle_mime(mime: &str) -> bool {
    mime.starts_with("text/") || mime == "smi/caption"
}

/// Subtitle files next to `video` that belong to it: same name, optionally with a
/// language or label before the extension (`Movie.srt`, `Movie.en.srt`,
/// `Movie.English.forced.ass`). Exact-name matches come first.
pub fn find_sidecar_subtitles(video: &Path) -> Vec<std::path::PathBuf> {
    let (Some(dir), Some(stem)) = (video.parent(), video.file_stem().and_then(|s| s.to_str()))
    else {
        return Vec::new();
    };
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(bool, std::path::PathBuf)> = read
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && mime_for_path(p).is_some_and(is_subtitle_mime))
        .filter_map(|p| {
            let sub_stem = p.file_stem()?.to_str()?.to_string();
            let exact = sub_stem == stem;
            (exact || sub_stem.starts_with(&format!("{stem}."))).then_some((exact, p))
        })
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    found.into_iter().map(|(_, p)| p).collect()
}

/// MIME type for a media file, by extension.
pub fn mime_for_path(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    EXTENSIONS.iter().find(|(e, _)| *e == ext).map(|(_, m)| *m)
}

/// Local address on the route to `peer`: the one the renderer can reach us at.
pub fn local_ip_for(peer: IpAddr) -> Result<IpAddr> {
    let bind: SocketAddr = if peer.is_ipv4() {
        "0.0.0.0:0".parse()?
    } else {
        "[::]:0".parse()?
    };
    let sock = std::net::UdpSocket::bind(bind)?;
    sock.connect(SocketAddr::new(peer, 1900))
        .with_context(|| format!("no route to {peer}"))?;
    Ok(sock.local_addr()?.ip())
}

struct Entry {
    source: Arc<MediaSource>,
    /// Sent as `CaptionInfo.sec` with the media (Samsung-style subtitle announcement).
    caption_url: Option<String>,
}

type Entries = Arc<Mutex<HashMap<String, Arc<Entry>>>>;

struct HlsProxyRoute {
    master_playlist: Arc<Vec<u8>>,
    upstream_base_url: String,
}

type HlsRoutes = Arc<Mutex<HashMap<String, Arc<HlsProxyRoute>>>>;

/// URLs of a published media file and its subtitle.
#[derive(Debug, Clone)]
pub struct Published {
    pub url: String,
    pub subtitle_url: Option<String>,
}

pub struct MediaServer {
    port: u16,
    entries: Entries,
    hls_routes: HlsRoutes,
    task: JoinHandle<()>,
}

impl Drop for MediaServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MediaServer {
    /// Listens on all interfaces at `port` (0 = any free port).
    pub async fn bind(port: u16) -> Result<Self> {
        let listener = TcpListener::bind(("0.0.0.0", port))
            .await
            .with_context(|| format!("media server cannot listen on TCP port {port}"))?;
        let port = listener.local_addr()?.port();
        let entries: Entries = Arc::default();
        let hls_routes: HlsRoutes = Arc::default();
        let task = tokio::spawn(accept_loop(listener, entries.clone(), hls_routes.clone()));
        info!("Media server listening on TCP port {port}");
        Ok(Self {
            port,
            entries,
            hls_routes,
            task,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Makes `source` reachable and returns its URL as seen from `local_ip`.
    pub fn publish(&self, source: Arc<MediaSource>, local_ip: IpAddr) -> Published {
        let token = uuid::Uuid::new_v4().simple().to_string();
        let host = match local_ip {
            IpAddr::V6(v6) => format!("[{v6}]"),
            v4 => v4.to_string(),
        };
        let url_for = |name: &str| format!("http://{host}:{}/m/{name}", self.port);
        let mut entries = self.entries.lock();
        // Same token and base name: some TVs look for the subtitle next to the video URL.
        let subtitle_url = source.subtitle.as_ref().map(|sub| {
            let name = format!("{token}.{}", sub.extension());
            entries.insert(
                name.clone(),
                Arc::new(Entry {
                    source: sub.clone(),
                    caption_url: None,
                }),
            );
            url_for(&name)
        });
        let name = format!("{token}.{}", source.extension());
        let url = url_for(&name);
        entries.insert(
            name,
            Arc::new(Entry {
                source,
                caption_url: subtitle_url.clone(),
            }),
        );
        Published { url, subtitle_url }
    }

    /// Publishes a same-origin HLS quality-boost proxy route (`/hls/<token>/master.m3u8`)
    /// that serves `master_playlist` and transparently proxies child playlists and segments
    /// from `upstream_base_url`.
    pub fn publish_hls_proxy(
        &self,
        master_playlist: Vec<u8>,
        upstream_base_url: String,
        local_ip: IpAddr,
    ) -> String {
        let token = uuid::Uuid::new_v4().simple().to_string();
        let host = match local_ip {
            IpAddr::V6(v6) => format!("[{v6}]"),
            v4 => v4.to_string(),
        };
        self.hls_routes.lock().insert(
            token.clone(),
            Arc::new(HlsProxyRoute {
                master_playlist: Arc::new(master_playlist),
                upstream_base_url,
            }),
        );
        format!("http://{host}:{}/hls/{token}/master.m3u8", self.port)
    }

    /// Stops serving everything published so far.
    pub fn clear(&self) {
        self.entries.lock().clear();
        self.hls_routes.lock().clear();
    }
}

async fn accept_loop(listener: TcpListener, entries: Entries, hls_routes: HlsRoutes) {
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                let entries = entries.clone();
                let hls_routes = hls_routes.clone();
                tokio::spawn(async move {
                    if let Err(e) = serve(stream, &entries, &hls_routes).await {
                        debug!("media client {peer}: {e:#}");
                    }
                });
            }
            Err(e) => {
                warn!("media server accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ByteRange {
    Full,
    Partial(u64, u64),
    Unsatisfiable,
}

/// Parses a single-range `Range` header (`bytes=a-b`, `bytes=a-`, `bytes=-n`).
/// Anything else, including multiple ranges, gets the whole file.
pub fn parse_range(header: Option<&str>, size: u64) -> ByteRange {
    let Some(spec) = header.and_then(|h| h.trim().strip_prefix("bytes=")) else {
        return ByteRange::Full;
    };
    if spec.contains(',') {
        return ByteRange::Full;
    }
    let Some((a, b)) = spec.split_once('-') else {
        return ByteRange::Full;
    };
    let (a, b) = (a.trim(), b.trim());
    let range = match (a.parse::<u64>(), b.parse::<u64>()) {
        (Ok(start), Ok(end)) if start <= end => Some((start, end.min(size.saturating_sub(1)))),
        (Ok(start), Err(_)) if b.is_empty() => Some((start, size.saturating_sub(1))),
        (Err(_), Ok(n)) if a.is_empty() && n > 0 => {
            Some((size.saturating_sub(n), size.saturating_sub(1)))
        }
        _ => return ByteRange::Full,
    };
    match range {
        Some((start, end)) if start < size && start <= end => ByteRange::Partial(start, end),
        _ => ByteRange::Unsatisfiable,
    }
}

/// Reads one request head; bytes after it (a pipelined request) stay in `buf`.
async fn read_head(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Result<Option<String>> {
    let mut tmp = [0u8; 1024];
    loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).into_owned();
            buf.drain(..end + 4);
            return Ok(Some(head));
        }
        if buf.len() > 16 * 1024 {
            bail!("request header too large");
        }
        let n = tokio::time::timeout(Duration::from_secs(15), stream.read(&mut tmp)).await??;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

async fn serve(mut stream: TcpStream, entries: &Entries, hls_routes: &HlsRoutes) -> Result<()> {
    let _ = stream.set_nodelay(true);
    // Keep-alive: TVs probe with HEAD and range GETs on one connection.
    let mut pending = Vec::new();
    while let Some(head) = read_head(&mut stream, &mut pending).await? {
        let mut lines = head.split("\r\n");
        let request_line = lines.next().unwrap_or_default();
        let mut parts = request_line.split_whitespace();
        let (method, target) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        let mut range = None;
        let mut close = request_line.ends_with("HTTP/1.0");
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("range") {
                    range = Some(v.trim().to_string());
                } else if k.trim().eq_ignore_ascii_case("connection") {
                    close = v.trim().eq_ignore_ascii_case("close");
                }
            }
        }
        if method.eq_ignore_ascii_case("OPTIONS") {
            let resp = concat!(
                "HTTP/1.1 204 No Content\r\n",
                "Access-Control-Allow-Origin: *\r\n",
                "Access-Control-Allow-Methods: GET, HEAD, OPTIONS\r\n",
                "Access-Control-Allow-Headers: Range, Content-Type\r\n",
                "Access-Control-Expose-Headers: Content-Length, Content-Range\r\n",
                "Content-Length: 0\r\n",
                "Connection: keep-alive\r\n\r\n",
            );
            stream.write_all(resp.as_bytes()).await?;
            if close {
                break;
            }
            continue;
        }
        if let Some(rest) = target.strip_prefix("/hls/") {
            serve_hls_proxy(&mut stream, method, rest, hls_routes, close).await?;
            if close {
                break;
            }
            continue;
        }
        let source = target
            .split('?')
            .next()
            .and_then(|p| p.strip_prefix("/m/"))
            .and_then(|name| entries.lock().get(name).cloned());
        let caption_url = source.as_ref().and_then(|e| e.caption_url.clone());
        let source = source.map(|e| e.source.clone());
        let is_head = method.eq_ignore_ascii_case("HEAD");
        let Some(source) = source.filter(|_| is_head || method.eq_ignore_ascii_case("GET")) else {
            let status = if source_exists(target, entries) {
                "405 Method Not Allowed"
            } else {
                "404 Not Found"
            };
            stream
                .write_all(
                    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .as_bytes(),
                )
                .await?;
            return Ok(());
        };
        debug!("media request: {method} {target} range={range:?}");
        let size = source.size;
        let (status, start, len, content_range) = match parse_range(range.as_deref(), size) {
            ByteRange::Full => ("200 OK", 0, size, None),
            ByteRange::Partial(s, e) => (
                "206 Partial Content",
                s,
                e - s + 1,
                Some(format!("bytes {s}-{e}/{size}")),
            ),
            ByteRange::Unsatisfiable => {
                let resp = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{size}\r\nContent-Length: 0\r\n\r\n"
                );
                stream.write_all(resp.as_bytes()).await?;
                if close {
                    break;
                }
                continue;
            }
        };
        // Subtitles are small documents fetched whole ("Interactive"), media is streamed.
        let transfer = if is_subtitle_mime(&source.mime) {
            "Interactive"
        } else {
            "Streaming"
        };
        let mut head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {}\r\nContent-Length: {len}\r\nAccept-Ranges: bytes\r\n\
             Access-Control-Allow-Origin: *\r\n\
             Access-Control-Expose-Headers: Content-Length, Content-Range\r\n\
             transferMode.dlna.org: {transfer}\r\ncontentFeatures.dlna.org: {DLNA_FEATURES}\r\n\
             Server: corpeti-cast/{} UPnP/1.0 DLNADOC/1.50\r\n",
            source.mime,
            env!("CARGO_PKG_VERSION")
        );
        if let Some(url) = &caption_url {
            head.push_str(&format!("CaptionInfo.sec: {url}\r\n"));
        }
        if let Some(cr) = content_range {
            head.push_str(&format!("Content-Range: {cr}\r\n"));
        }
        head.push_str(if close {
            "Connection: close\r\n\r\n"
        } else {
            "Connection: keep-alive\r\n\r\n"
        });
        stream.write_all(head.as_bytes()).await?;
        if !is_head {
            send_body(&mut stream, &source, start, len).await?;
        }
        if close {
            break;
        }
    }
    Ok(())
}

async fn serve_hls_proxy(
    stream: &mut TcpStream,
    method: &str,
    rest: &str,
    hls_routes: &HlsRoutes,
    close: bool,
) -> Result<()> {
    let is_head = method.eq_ignore_ascii_case("HEAD");
    if !is_head && !method.eq_ignore_ascii_case("GET") {
        stream
            .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await?;
        return Ok(());
    }
    let Some((token, subpath)) = rest.split_once('/') else {
        stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await?;
        return Ok(());
    };
    let Some(route) = hls_routes.lock().get(token).cloned() else {
        stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await?;
        return Ok(());
    };

    let (body, content_type): (Vec<u8>, String) = if subpath == "master.m3u8" {
        (
            route.master_playlist.as_ref().clone(),
            "application/vnd.apple.mpegurl".into(),
        )
    } else {
        let Some(upstream) =
            corpeti_chromecast::resolve_proxy_target(&route.upstream_base_url, subpath)
        else {
            stream
                .write_all(
                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await?;
            return Ok(());
        };
        let fetched = match corpeti_chromecast::fetch_url(&upstream).await {
            Ok(f) => f,
            Err(e) => {
                warn!("HLS proxy upstream error for {upstream}: {e:#}");
                stream
                    .write_all(
                        b"HTTP/1.1 502 Bad Gateway\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await?;
                return Ok(());
            }
        };
        let lower_path = subpath
            .split('?')
            .next()
            .unwrap_or(subpath)
            .to_ascii_lowercase();
        let is_playlist = lower_path.ends_with(".m3u8")
            || fetched
                .content_type
                .as_deref()
                .is_some_and(|ct| ct.to_ascii_lowercase().contains("mpegurl"));
        if is_playlist {
            let text = String::from_utf8_lossy(&fetched.bytes);
            let rewritten = corpeti_chromecast::rewrite_child_playlist(
                &fetched.final_url,
                &format!("/hls/{token}/"),
                &text,
            );
            (rewritten.into_bytes(), "application/vnd.apple.mpegurl".into())
        } else if lower_path.ends_with(".vtt") || lower_path.ends_with(".webvtt") {
            (fetched.bytes, "text/vtt".into())
        } else if lower_path.ends_with(".ts") {
            (fetched.bytes, "video/mp2t".into())
        } else if lower_path.ends_with(".m4s") || lower_path.ends_with(".mp4") {
            (fetched.bytes, "video/mp4".into())
        } else {
            (
                fetched.bytes,
                fetched
                    .content_type
                    .unwrap_or_else(|| "application/octet-stream".into()),
            )
        }
    };

    let conn_hdr = if close { "close" } else { "keep-alive" };
    let head = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-cache\r\n\
         Access-Control-Allow-Origin: *\r\n\
         Access-Control-Allow-Methods: GET, HEAD, OPTIONS\r\n\
         Access-Control-Allow-Headers: *\r\n\
         Connection: {conn_hdr}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    if !is_head {
        stream.write_all(&body).await?;
    }
    Ok(())
}

fn source_exists(target: &str, entries: &Entries) -> bool {
    target
        .strip_prefix("/m/")
        .is_some_and(|name| entries.lock().contains_key(name))
}

async fn send_body(
    stream: &mut TcpStream,
    source: &Arc<MediaSource>,
    start: u64,
    len: u64,
) -> Result<()> {
    let mut offset = start;
    let end = start + len;
    while offset < end {
        let want = CHUNK.min((end - offset) as usize);
        let src = source.clone();
        let chunk = tokio::task::spawn_blocking(move || {
            let mut buf = vec![0u8; want];
            let n = src.read_at(&mut buf, offset)?;
            buf.truncate(n);
            Ok::<_, std::io::Error>(buf)
        })
        .await??;
        if chunk.is_empty() {
            bail!("file shrank while serving");
        }
        stream.write_all(&chunk).await?;
        offset += chunk.len() as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn ranges() {
        assert_eq!(parse_range(None, 100), ByteRange::Full);
        assert_eq!(
            parse_range(Some("bytes=0-"), 100),
            ByteRange::Partial(0, 99)
        );
        assert_eq!(
            parse_range(Some("bytes=10-19"), 100),
            ByteRange::Partial(10, 19)
        );
        assert_eq!(
            parse_range(Some("bytes=90-500"), 100),
            ByteRange::Partial(90, 99)
        );
        assert_eq!(
            parse_range(Some("bytes=-10"), 100),
            ByteRange::Partial(90, 99)
        );
        assert_eq!(
            parse_range(Some("bytes=-500"), 100),
            ByteRange::Partial(0, 99)
        );
        assert_eq!(
            parse_range(Some("bytes=100-"), 100),
            ByteRange::Unsatisfiable
        );
        assert_eq!(parse_range(Some("bytes=0-1,5-6"), 100), ByteRange::Full);
        assert_eq!(parse_range(Some("bytes=5-2"), 100), ByteRange::Full);
        assert_eq!(parse_range(Some("items=0-1"), 100), ByteRange::Full);
    }

    #[test]
    fn mime_types() {
        assert_eq!(
            mime_for_path(Path::new("/x/Movie.MKV")),
            Some("video/x-matroska")
        );
        assert_eq!(mime_for_path(Path::new("a.mp4")), Some("video/mp4"));
        assert_eq!(mime_for_path(Path::new("notes.txt")), None);
    }

    async fn raw(port: u16, req: &str) -> (String, Vec<u8>) {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).await.unwrap();
        let end = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        (
            String::from_utf8_lossy(&out[..end]).into_owned(),
            out[end + 4..].to_vec(),
        )
    }

    #[tokio::test]
    async fn serves_only_published_files_with_ranges() {
        let dir =
            std::env::temp_dir().join(format!("corpeti-dlna-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("clip.mp4");
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&data)
            .unwrap();

        let server = MediaServer::bind(0).await.unwrap();
        let url = server
            .publish(
                Arc::new(MediaSource::open(&path).unwrap()),
                "127.0.0.1".parse().unwrap(),
            )
            .url;
        let path_part = url
            .split_once(&format!(":{}", server.port()))
            .unwrap()
            .1
            .to_string();
        assert!(path_part.starts_with("/m/") && path_part.ends_with(".mp4"));

        let (h, body) = raw(
            server.port(),
            &format!("HEAD {path_part} HTTP/1.1\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(h.starts_with("HTTP/1.1 200"), "{h}");
        assert!(
            h.contains("Content-Length: 300000")
                && h.contains("Accept-Ranges: bytes")
                && h.contains("video/mp4")
        );
        assert!(
            h.contains("transferMode.dlna.org: Streaming")
                && h.contains("contentFeatures.dlna.org: DLNA.ORG_OP=01")
        );
        assert!(body.is_empty());

        let (h, body) = raw(
            server.port(),
            &format!("GET {path_part} HTTP/1.1\r\nRange: bytes=1000-\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(
            h.starts_with("HTTP/1.1 206") && h.contains("Content-Range: bytes 1000-299999/300000"),
            "{h}"
        );
        assert_eq!(body, &data[1000..]);

        let (h, body) = raw(
            server.port(),
            &format!("GET {path_part} HTTP/1.1\r\nRange: bytes=-5\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(h.contains("Content-Length: 5"));
        assert_eq!(body, &data[data.len() - 5..]);

        let (h, _) = raw(
            server.port(),
            &format!(
                "GET {path_part} HTTP/1.1\r\nRange: bytes=400000-\r\nConnection: close\r\n\r\n"
            ),
        )
        .await;
        assert!(
            h.starts_with("HTTP/1.1 416") && h.contains("bytes */300000"),
            "{h}"
        );

        // Keep-alive: two requests on one connection.
        let (h, body) = raw(
            server.port(),
            &format!("HEAD {path_part} HTTP/1.1\r\n\r\nGET {path_part} HTTP/1.1\r\nRange: bytes=0-9\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(h.starts_with("HTTP/1.1 200"));
        let rest = String::from_utf8_lossy(&body);
        assert!(
            rest.starts_with("HTTP/1.1 206") && rest.contains("Content-Range: bytes 0-9/300000"),
            "{rest}"
        );

        // Nothing but published tokens is reachable.
        for bad in [
            "/m/clip.mp4",
            "/../../etc/passwd",
            &format!("/{}", path.display()),
        ] {
            let (h, _) = raw(
                server.port(),
                &format!("GET {bad} HTTP/1.1\r\nConnection: close\r\n\r\n"),
            )
            .await;
            assert!(h.starts_with("HTTP/1.1 404"), "{bad}: {h}");
        }
        server.clear();
        let (h, _) = raw(
            server.port(),
            &format!("GET {path_part} HTTP/1.1\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(h.starts_with("HTTP/1.1 404"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sidecar_subtitles_belong_to_their_video() {
        let dir =
            std::env::temp_dir().join(format!("corpeti-subs-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        for f in [
            "Film.mkv",
            "Film.srt",
            "Film.en.srt",
            "Film.es.forced.ass",
            "Film 2.srt",
            "Filmography.srt",
            "Film.txt",
            "Film.sub",
            "Other.srt",
        ] {
            std::fs::write(dir.join(f), b"x").unwrap();
        }
        let names: Vec<String> = find_sidecar_subtitles(&dir.join("Film.mkv"))
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["Film.srt", "Film.en.srt", "Film.es.forced.ass"]);
        assert!(
            MediaSource::open(&dir.join("Film.srt")).is_err(),
            "a subtitle is not playable media"
        );
        assert!(MediaSource::open_subtitle(&dir.join("Film.mkv")).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn subtitles_are_served_next_to_the_video() {
        let dir =
            std::env::temp_dir().join(format!("corpeti-subsrv-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("v.mp4"), vec![7u8; 1000]).unwrap();
        std::fs::write(
            dir.join("v.srt"),
            b"1\n00:00:01,000 --> 00:00:02,000\nHello\n",
        )
        .unwrap();
        let src = MediaSource::open(&dir.join("v.mp4"))
            .unwrap()
            .with_subtitle(Some(
                MediaSource::open_subtitle(&dir.join("v.srt")).unwrap(),
            ));
        let server = MediaServer::bind(0).await.unwrap();
        let p = server.publish(Arc::new(src), "127.0.0.1".parse().unwrap());
        let sub_url = p.subtitle_url.clone().unwrap();
        assert_eq!(
            p.url.trim_end_matches(".mp4"),
            sub_url.trim_end_matches(".srt"),
            "same base name"
        );
        let path = |u: &str| {
            u.split_once(&format!(":{}", server.port()))
                .unwrap()
                .1
                .to_string()
        };
        let (h, _) = raw(
            server.port(),
            &format!(
                "HEAD {} HTTP/1.1\r\nConnection: close\r\n\r\n",
                path(&p.url)
            ),
        )
        .await;
        assert!(h.contains(&format!("CaptionInfo.sec: {sub_url}")), "{h}");
        let (h, body) = raw(
            server.port(),
            &format!(
                "GET {} HTTP/1.1\r\nConnection: close\r\n\r\n",
                path(&sub_url)
            ),
        )
        .await;
        assert!(
            h.contains("Content-Type: text/srt")
                && h.contains("transferMode.dlna.org: Interactive"),
            "{h}"
        );
        assert!(body.ends_with(b"Hello\n"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn local_ip_on_loopback() {
        assert_eq!(
            local_ip_for("127.0.0.1".parse().unwrap()).unwrap(),
            "127.0.0.1".parse::<IpAddr>().unwrap()
        );
    }

    #[tokio::test]
    async fn cors_and_in_memory_vtt_subtitles_work_for_chromecast() {
        let server = MediaServer::bind(0).await.unwrap();
        let sub = MediaSource::from_bytes(
            b"WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHi\n".to_vec(),
            "text/vtt".into(),
            "clip.vtt".into(),
        );
        let p = server.publish(Arc::new(sub), "127.0.0.1".parse().unwrap());
        let path_part = p
            .url
            .split_once(&format!(":{}", server.port()))
            .unwrap()
            .1
            .to_string();
        assert!(path_part.ends_with(".vtt"));

        let (h, _) = raw(
            server.port(),
            &format!("OPTIONS {path_part} HTTP/1.1\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(h.starts_with("HTTP/1.1 204"), "{h}");
        assert!(h.contains("Access-Control-Allow-Origin: *"), "{h}");

        let (h, body) = raw(
            server.port(),
            &format!("GET {path_part} HTTP/1.1\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(h.starts_with("HTTP/1.1 200"), "{h}");
        assert!(h.contains("Access-Control-Allow-Origin: *"), "{h}");
        assert!(h.contains("Content-Type: text/vtt"), "{h}");
        assert!(body.starts_with(b"WEBVTT"));
    }
}
