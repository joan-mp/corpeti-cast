//! Pure-Rust HLS manifest inspection, highest-quality variant locking, and upstream HTTP/HTTPS fetcher.
//!
//! Used to "boost" third-party Chromecast streams (e.g. public TV apps like 3Cat/RTVE/IPTV)
//! where Chromecast's default ABR player gets stuck on a low-resolution rendition (480p) even
//! though 1080p is present in the same HLS master manifest.

use anyhow::{Context, Result, anyhow, bail};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

const MAX_REDIRECTS: usize = 5;
const FETCH_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

/// Fetched upstream HTTP/HTTPS response.
#[derive(Debug, Clone)]
pub struct FetchedResponse {
    pub bytes: Vec<u8>,
    pub content_type: Option<String>,
    pub final_url: String,
}

/// Result of rewriting an HLS master playlist to lock onto its highest-quality variant.
#[derive(Debug, Clone)]
pub struct HlsBoostPlan {
    pub master_playlist: String,
    pub upstream_base_url: String,
    pub chosen_width: Option<u32>,
    pub chosen_height: Option<u32>,
    pub chosen_bandwidth: u64,
    /// Absolute upstream URL of the chosen variant's media playlist.
    pub chosen_variant_url: String,
    pub variant_count: usize,
    pub lowest_height: Option<u32>,
}

/// Parses an HLS master playlist and rewrites it to keep ONLY the highest-resolution /
/// highest-bandwidth `#EXT-X-STREAM-INF` variant while preserving all `#EXT-X-MEDIA` audio
/// and subtitle tracks. Any absolute URIs are rewritten to `_abs/<hex>` so a same-origin
/// local HTTP proxy can serve them cleanly to Chromecast.
pub fn build_highest_quality_hls(master_url: &str, manifest: &str) -> Result<HlsBoostPlan> {
    let lines: Vec<&str> = manifest.lines().map(|l| l.trim_end_matches('\r')).collect();
    if !lines.iter().any(|l| l.starts_with("#EXTM3U")) {
        bail!("upstream content is not an HLS (#EXTM3U) playlist");
    }

    struct HlsVariant {
        sort_height: u32,
        bandwidth: u64,
        width: Option<u32>,
        height: Option<u32>,
        inf_line: String,
        uri: String,
        upstream_url: String,
    }

    let mut top_lines: Vec<String> = Vec::new();
    let mut media_lines: Vec<String> = Vec::new();
    let mut variants: Vec<HlsVariant> = Vec::new();

    let mut i = 0;
    while i < lines.len() {
        let ln = lines[i];
        if let Some(attrs) = ln.strip_prefix("#EXT-X-STREAM-INF:") {
            let bw = parse_u64_attr(attrs, "BANDWIDTH").unwrap_or(0);
            let (w, h) = parse_resolution_attr(attrs);
            // Next non-empty non-comment line is the variant URI
            let mut j = i + 1;
            while j < lines.len() && (lines[j].trim().is_empty() || lines[j].starts_with('#')) {
                j += 1;
            }
            if j < lines.len() {
                let raw_uri = lines[j].trim();
                let proxied_uri = to_proxy_uri(master_url, raw_uri);
                variants.push(HlsVariant {
                    sort_height: h.unwrap_or(0),
                    bandwidth: bw,
                    width: w,
                    height: h,
                    inf_line: ln.to_string(),
                    uri: proxied_uri,
                    upstream_url: resolve_relative_url(master_url, raw_uri),
                });
                i = j + 1;
                continue;
            }
        } else if ln.starts_with("#EXT-X-I-FRAME-STREAM-INF:") {
            // Skip trick-play I-frame playlists referencing dropped renditions
            i += 1;
            continue;
        } else if ln.starts_with("#EXT-X-MEDIA:") {
            media_lines.push(rewrite_uri_attribute(ln, master_url));
        } else if !ln.trim().is_empty() {
            top_lines.push(ln.to_string());
        }
        i += 1;
    }

    if variants.is_empty() {
        bail!("HLS playlist has no #EXT-X-STREAM-INF variants (not a multi-bitrate master playlist)");
    }

    let variant_count = variants.len();
    let lowest_height = variants.iter().filter_map(|v| v.height).min();
    variants.sort_by(|a, b| {
        b.sort_height
            .cmp(&a.sort_height)
            .then_with(|| b.bandwidth.cmp(&a.bandwidth))
    });
    let best = variants.remove(0);

    let mut out = String::new();
    for l in &top_lines {
        out.push_str(l);
        out.push('\n');
    }
    out.push_str(&best.inf_line);
    out.push('\n');
    out.push_str(&best.uri);
    out.push('\n');
    for l in &media_lines {
        out.push_str(l);
        out.push('\n');
    }

    Ok(HlsBoostPlan {
        master_playlist: out,
        upstream_base_url: master_url.to_string(),
        chosen_width: best.width,
        chosen_height: best.height,
        chosen_bandwidth: best.bandwidth,
        chosen_variant_url: best.upstream_url,
        variant_count,
        lowest_height,
    })
}

/// Rewrites any absolute HTTP(S) or root-relative segment/key URIs in a child `.m3u8`
/// playlist into same-origin `_abs/<hex>` paths relative to `proxy_prefix` (e.g. `/hls/<token>/`).
/// Clean relative paths (like `br3/seg_1.ts`) are preserved untouched so Chromecast resolves them
/// directly against `/hls/<token>/...`.
pub fn rewrite_child_playlist(upstream_url: &str, proxy_prefix: &str, manifest: &str) -> String {
    let mut out = String::with_capacity(manifest.len() + 64);
    for raw in manifest.lines() {
        let ln = raw.trim_end_matches('\r');
        if ln.is_empty() {
            continue;
        }
        if ln.starts_with('#') {
            if ln.contains("URI=\"") {
                out.push_str(&rewrite_uri_attribute_with_prefix(
                    ln,
                    upstream_url,
                    proxy_prefix,
                ));
            } else {
                out.push_str(ln);
            }
        } else if is_absolute_or_root_uri(ln) {
            let abs = resolve_relative_url(upstream_url, ln);
            out.push_str(proxy_prefix);
            out.push_str("_abs/");
            out.push_str(&hex_encode(abs.as_bytes()));
        } else {
            out.push_str(ln);
        }
        out.push('\n');
    }
    out
}

/// Maps an incoming proxy path suffix (after `/hls/<token>/`) back to its upstream HTTP(S) URL.
pub fn resolve_proxy_target(upstream_base_url: &str, rel_path: &str) -> Option<String> {
    let clean = rel_path.trim_start_matches('/');
    if clean.is_empty() {
        return None;
    }
    let resolved = if let Some(hex) = clean.strip_prefix("_abs/") {
        let bytes = hex_decode(hex)?;
        String::from_utf8(bytes).ok()?
    } else {
        if clean.contains("..") {
            return None;
        }
        resolve_relative_url(upstream_base_url, clean)
    };
    if resolved.starts_with("http://") || resolved.starts_with("https://") {
        Some(resolved)
    } else {
        None
    }
}

/// Resolves `rel` against `base` (RFC 3986 subset for HTTP/HTTPS URLs).
pub fn resolve_relative_url(base: &str, rel: &str) -> String {
    if rel.starts_with("http://") || rel.starts_with("https://") {
        return rel.to_string();
    }
    let scheme_end = base.find("://").map(|i| i + 3).unwrap_or(0);
    let scheme = if scheme_end > 0 {
        &base[..scheme_end - 3]
    } else {
        "https"
    };
    if rel.starts_with("//") {
        return format!("{scheme}:{rel}");
    }
    let after_scheme = &base[scheme_end..];
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .map(|i| scheme_end + i)
        .unwrap_or(base.len());
    let origin = &base[..authority_end];
    if rel.starts_with('/') {
        return format!("{origin}{rel}");
    }
    let path_part = &base[authority_end..];
    let path_no_q = path_part.split(['?', '#']).next().unwrap_or("");
    let dir = match path_no_q.rfind('/') {
        Some(pos) => &path_no_q[..=pos],
        None => "/",
    };
    format!("{origin}{dir}{rel}")
}

/// Fetches an HTTP or HTTPS URL using pure Rust (`tokio-rustls` + `webpki-roots`).
pub async fn fetch_url(url: &str) -> Result<FetchedResponse> {
    let mut current = url.to_string();
    for _ in 0..=MAX_REDIRECTS {
        let parsed = parse_http_url(&current)?;
        let resp = tokio::time::timeout(FETCH_TIMEOUT, fetch_once(&parsed))
            .await
            .map_err(|_| anyhow!("HTTP fetch timed out for {current}"))??;
        if matches!(resp.status, 301 | 302 | 303 | 307 | 308)
            && let Some(loc) = resp.location
        {
            current = resolve_relative_url(&current, &loc);
            continue;
        }
        if !(200..300).contains(&resp.status) {
            bail!("HTTP {} fetching {current}", resp.status);
        }
        return Ok(FetchedResponse {
            bytes: resp.body,
            content_type: resp.content_type,
            final_url: current,
        });
    }
    bail!("too many HTTP redirects fetching {url}")
}

struct ParsedUrl {
    https: bool,
    host: String,
    port: u16,
    path_and_query: String,
}

fn parse_http_url(url: &str) -> Result<ParsedUrl> {
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        bail!("unsupported URL scheme: {url}");
    };
    let (authority, path_and_query) = match rest.find('/') {
        Some(idx) => (&rest[..idx], rest[idx..].to_string()),
        None => (rest, "/".to_string()),
    };
    let (host, port) = if let Some(h) = authority.strip_prefix('[') {
        let end = h.find(']').ok_or_else(|| anyhow!("invalid IPv6 host in {url}"))?;
        let host_part = h[..end].to_string();
        let port = h[end + 1..]
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(if https { 443 } else { 80 });
        (host_part, port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        let port = p
            .parse::<u16>()
            .with_context(|| format!("invalid port in {url}"))?;
        (h.to_string(), port)
    } else {
        (authority.to_string(), if https { 443 } else { 80 })
    };
    if host.is_empty() {
        bail!("missing host in URL: {url}");
    }
    Ok(ParsedUrl {
        https,
        host,
        port,
        path_and_query,
    })
}

struct RawHttpResponse {
    status: u16,
    content_type: Option<String>,
    location: Option<String>,
    body: Vec<u8>,
}

#[allow(deprecated)]
fn tls_client_config() -> Arc<ClientConfig> {
    static CFG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    CFG.get_or_init(|| {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let roots = RootCertStore {
            roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
        };
        Arc::new(
            ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("rustls safe TLS versions")
                .with_root_certificates(roots)
                .with_no_client_auth(),
        )
    })
    .clone()
}

async fn fetch_once(u: &ParsedUrl) -> Result<RawHttpResponse> {
    let tcp = TcpStream::connect((u.host.as_str(), u.port))
        .await
        .with_context(|| format!("connect {}:{}", u.host, u.port))?;
    if u.https {
        let server_name = ServerName::try_from(u.host.clone())
            .map_err(|_| anyhow!("invalid TLS server name '{}'", u.host))?;
        let connector = TlsConnector::from(tls_client_config());
        let tls = connector
            .connect(server_name, tcp)
            .await
            .with_context(|| format!("TLS handshake with {}", u.host))?;
        exchange_http(tls, u).await
    } else {
        exchange_http(tcp, u).await
    }
}

async fn exchange_http<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    u: &ParsedUrl,
) -> Result<RawHttpResponse> {
    let default_port = if u.https { 443 } else { 80 };
    let host_hdr = if u.port == default_port {
        u.host.clone()
    } else {
        format!("{}:{}", u.host, u.port)
    };
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: {}\r\nAccept: */*\r\nConnection: close\r\n\r\n",
        u.path_and_query, host_hdr, USER_AGENT
    );
    stream.write_all(req.as_bytes()).await?;
    stream.flush().await?;

    let mut raw = Vec::with_capacity(8192);
    let mut chunk = [0u8; 16384];
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        if raw.len() + n > MAX_RESPONSE_BYTES {
            bail!("upstream HTTP response exceeds {MAX_RESPONSE_BYTES} bytes");
        }
        raw.extend_from_slice(&chunk[..n]);
    }

    let hdr_end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow!("malformed HTTP response (missing header terminator)"))?;
    let head_str = String::from_utf8_lossy(&raw[..hdr_end]);
    let mut lines = head_str.lines();
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| anyhow!("malformed HTTP status line: {status_line}"))?;

    let mut content_type = None;
    let mut location = None;
    let mut chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim().to_ascii_lowercase();
            let v = v.trim();
            match k.as_str() {
                "content-type" => content_type = Some(v.to_string()),
                "location" => location = Some(v.to_string()),
                "transfer-encoding" if v.to_ascii_lowercase().contains("chunked") => {
                    chunked = true;
                }
                _ => {}
            }
        }
    }

    let body_raw = &raw[hdr_end + 4..];
    let body = if chunked {
        decode_chunked(body_raw)?
    } else {
        body_raw.to_vec()
    };

    Ok(RawHttpResponse {
        status,
        content_type,
        location,
        body,
    })
}

fn decode_chunked(mut data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(pos) = data.windows(2).position(|w| w == b"\r\n") {
        let size_str = std::str::from_utf8(&data[..pos])
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_str, 16)
            .with_context(|| format!("invalid chunked size '{size_str}'"))?;
        data = &data[pos + 2..];
        if size == 0 {
            break;
        }
        if data.len() < size {
            bail!("truncated HTTP chunked body");
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size..];
        if data.starts_with(b"\r\n") {
            data = &data[2..];
        }
    }
    Ok(out)
}

fn is_absolute_or_root_uri(uri: &str) -> bool {
    uri.starts_with("http://")
        || uri.starts_with("https://")
        || uri.starts_with("//")
        || uri.starts_with('/')
}

fn to_proxy_uri(base_url: &str, raw_uri: &str) -> String {
    if is_absolute_or_root_uri(raw_uri) {
        let abs = resolve_relative_url(base_url, raw_uri);
        format!("_abs/{}", hex_encode(abs.as_bytes()))
    } else {
        raw_uri.to_string()
    }
}

fn rewrite_uri_attribute(line: &str, base_url: &str) -> String {
    rewrite_uri_attribute_with_prefix(line, base_url, "")
}

fn rewrite_uri_attribute_with_prefix(line: &str, base_url: &str, proxy_prefix: &str) -> String {
    let Some(start_attr) = line.find("URI=\"") else {
        return line.to_string();
    };
    let val_start = start_attr + 5;
    let Some(rel_end) = line[val_start..].find('"') else {
        return line.to_string();
    };
    let val_end = val_start + rel_end;
    let raw_uri = &line[val_start..val_end];
    let replacement = if is_absolute_or_root_uri(raw_uri) {
        let abs = resolve_relative_url(base_url, raw_uri);
        format!("{proxy_prefix}_abs/{}", hex_encode(abs.as_bytes()))
    } else {
        raw_uri.to_string()
    };
    format!("{}{}{}", &line[..val_start], replacement, &line[val_end..])
}

fn parse_u64_attr(attrs: &str, key: &str) -> Option<u64> {
    for part in split_hls_attrs(attrs) {
        if let Some((k, v)) = part.split_once('=')
            && k.trim().eq_ignore_ascii_case(key)
        {
            return v.trim().trim_matches('"').parse::<u64>().ok();
        }
    }
    None
}

fn parse_resolution_attr(attrs: &str) -> (Option<u32>, Option<u32>) {
    for part in split_hls_attrs(attrs) {
        if let Some((k, v)) = part.split_once('=')
            && k.trim().eq_ignore_ascii_case("RESOLUTION")
            && let Some((w, h)) = v.trim().split_once(['x', 'X'])
            && let (Ok(w), Ok(h)) = (w.parse::<u32>(), h.parse::<u32>())
        {
            return (Some(w), Some(h));
        }
    }
    (None, None)
}

fn split_hls_attrs(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut in_quotes = false;
    let mut start = 0;
    for (i, b) in s.bytes().enumerate() {
        match b {
            b'"' => in_quotes = !in_quotes,
            b',' if !in_quotes => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0F) as usize] as char);
    }
    s
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let b = s.as_bytes();
    for i in (0..b.len()).step_by(2) {
        let hi = hex_nibble(b[i])?;
        let lo = hex_nibble(b[i + 1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_3CAT_MASTER: &str = "\
#EXTM3U
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-STREAM-INF:PROGRAM-ID=1,BANDWIDTH=1728000,CODECS=\"avc1.4d001f,mp4a.40.2\",RESOLUTION=854x480,AUDIO=\"audio\",SUBTITLES=\"subs\",FRAME-RATE=25.000
bitrate_1.m3u8
#EXT-X-STREAM-INF:PROGRAM-ID=1,BANDWIDTH=2128000,CODECS=\"avc1.4d001f,mp4a.40.2\",RESOLUTION=1280x720,AUDIO=\"audio\",SUBTITLES=\"subs\",FRAME-RATE=25.000
bitrate_2.m3u8
#EXT-X-STREAM-INF:PROGRAM-ID=1,BANDWIDTH=4128000,CODECS=\"avc1.4d0029,mp4a.40.2\",RESOLUTION=1920x1080,AUDIO=\"audio\",SUBTITLES=\"subs\",FRAME-RATE=25.000
bitrate_3.m3u8
#EXT-X-MEDIA:TYPE=AUDIO,CHANNELS=\"2\",GROUP-ID=\"audio\",NAME=\"Català\",DEFAULT=YES,AUTOSELECT=YES,LANGUAGE=\"ca\",URI=\"bitrate_7.m3u8\"
#EXT-X-MEDIA:TYPE=AUDIO,CHANNELS=\"2\",GROUP-ID=\"audio\",NAME=\"Versió Original\",DEFAULT=NO,AUTOSELECT=YES,LANGUAGE=\"qaa\",URI=\"bitrate_8.m3u8\"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"Català\",DEFAULT=NO,FORCED=NO,LANGUAGE=\"ca\",URI=\"bitrate_9.m3u8\"
";

    #[test]
    fn picks_1080p_and_preserves_audio_and_subtitles() {
        let url = "https://directes-tv-cat.3catdirectes.cat/live-content/super3-hls/master.m3u8";
        let plan = build_highest_quality_hls(url, SAMPLE_3CAT_MASTER).unwrap();
        assert_eq!(plan.chosen_width, Some(1920));
        assert_eq!(plan.chosen_height, Some(1080));
        assert_eq!(plan.chosen_bandwidth, 4_128_000);
        assert_eq!(plan.variant_count, 3);
        assert_eq!(plan.lowest_height, Some(480));
        assert!(plan.master_playlist.contains("bitrate_3.m3u8"));
        assert!(!plan.master_playlist.contains("bitrate_1.m3u8"));
        assert!(!plan.master_playlist.contains("bitrate_2.m3u8"));
        assert!(plan.master_playlist.contains("bitrate_7.m3u8"));
        assert!(plan.master_playlist.contains("bitrate_8.m3u8"));
        assert!(plan.master_playlist.contains("bitrate_9.m3u8"));
    }

    #[test]
    fn rewrites_cross_host_absolute_uris_and_roundtrips_proxy_target() {
        let manifest = "\
#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=640x360
https://cdn-a.example.com/low.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080
https://cdn-b.example.com/hd/high.m3u8?k=1
";
        let plan = build_highest_quality_hls("https://origin.example.com/live/m.m3u8", manifest).unwrap();
        let uri_line = plan
            .master_playlist
            .lines()
            .find(|l| l.starts_with("_abs/"))
            .expect("expected _abs/ proxy URI");
        assert_eq!(
            resolve_proxy_target(&plan.upstream_base_url, uri_line).as_deref(),
            Some("https://cdn-b.example.com/hd/high.m3u8?k=1")
        );
        assert_eq!(
            resolve_proxy_target(&plan.upstream_base_url, "br3/seg.ts").as_deref(),
            Some("https://origin.example.com/live/br3/seg.ts")
        );
    }

    #[test]
    fn decodes_http_chunked_encoding() {
        let encoded = b"5\r\nHello\r\n7\r\n, world\r\n0\r\n\r\n";
        assert_eq!(decode_chunked(encoded).unwrap(), b"Hello, world");
    }
}
