//! UPnP MediaRenderer discovery (SSDP) and control (AVTransport / RenderingControl SOAP).

use crate::http::{self, Url};
use crate::xml;
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
use std::time::{Duration, Instant};
use tracing::debug;

const MEDIA_RENDERER: &str = "urn:schemas-upnp-org:device:MediaRenderer:1";
const AV_TRANSPORT: &str = "urn:schemas-upnp-org:service:AVTransport";
const RENDERING_CONTROL: &str = "urn:schemas-upnp-org:service:RenderingControl";
const CONNECTION_MANAGER: &str = "urn:schemas-upnp-org:service:ConnectionManager";
/// LG webOS answers `Play` only once the video has loaded (5.7 s measured on a NANO766QA).
const PLAY_TIMEOUT: Duration = Duration::from_secs(30);

/// Media casting protocol spoken by a discovered [`Renderer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RendererProtocol {
    #[default]
    Dlna,
    Chromecast,
}

impl std::fmt::Display for RendererProtocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Dlna => write!(f, "DLNA"),
            Self::Chromecast => write!(f, "Chromecast"),
        }
    }
}

/// A TV or speaker that plays media from a URL (DLNA/UPnP or Chromecast).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Renderer {
    /// `dlna:<UDN>` or `chromecast:<id>`.
    pub id: String,
    pub name: String,
    pub ip: IpAddr,
    pub location: String,
    pub av_transport_type: String,
    pub av_transport_url: String,
    pub rendering_control_type: Option<String>,
    pub rendering_control_url: Option<String>,
    /// MIME types the renderer says it plays (empty = it did not say).
    #[serde(default)]
    pub sink_mimes: Vec<String>,
    /// Protocol used to control this renderer (`dlna` or `chromecast`).
    #[serde(default)]
    pub protocol: RendererProtocol,
    /// Control port (for Chromecast: typically 8009; 0 for DLNA where `location` has the port).
    #[serde(default)]
    pub port: u16,
}

impl Renderer {
    /// Wraps a discovered Chromecast device as a unified media [`Renderer`].
    pub fn from_chromecast(dev: &corpeti_chromecast::ChromecastDevice) -> Self {
        Self {
            id: dev.id.clone(),
            name: dev.name.clone(),
            ip: dev.ip,
            location: format!("cast://{}:{}", dev.ip, dev.port),
            av_transport_type: String::new(),
            av_transport_url: String::new(),
            rendering_control_type: None,
            rendering_control_url: None,
            sink_mimes: dev.supported_media_mimes(),
            protocol: RendererProtocol::Chromecast,
            port: dev.port,
        }
    }

    pub fn is_chromecast(&self) -> bool {
        self.protocol == RendererProtocol::Chromecast || self.id.starts_with("chromecast:")
    }

    pub fn chromecast_port(&self) -> u16 {
        if self.port != 0 {
            self.port
        } else {
            corpeti_chromecast::DEFAULT_CHROMECAST_PORT
        }
    }

    fn plays(&self, kind: &str) -> bool {
        self.sink_mimes.is_empty() || self.sink_mimes.iter().any(|m| m.starts_with(kind))
    }

    /// Whether it lists this exact MIME type (true when it lists none).
    pub fn plays_type(&self, mime: &str) -> bool {
        self.sink_mimes.is_empty() || self.sink_mimes.iter().any(|m| m.eq_ignore_ascii_case(mime))
    }

    /// Whether it plays video (true when unknown).
    pub fn plays_video(&self) -> bool {
        self.plays("video/")
    }

    /// Whether it plays files of this MIME type's kind (video/audio/image; true when unknown).
    pub fn plays_kind_of(&self, mime: &str) -> bool {
        mime.split_once('/')
            .is_none_or(|(kind, _)| self.plays(&format!("{kind}/")))
    }
}

/// Playback state reported by the renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportState {
    Playing,
    Paused,
    Stopped,
    Transitioning,
    NoMedia,
    Unknown,
}

impl TransportState {
    fn parse(s: &str) -> Self {
        match s {
            "PLAYING" => Self::Playing,
            "PAUSED_PLAYBACK" | "PAUSED_RECORDING" => Self::Paused,
            "STOPPED" => Self::Stopped,
            "TRANSITIONING" | "LG_TRANSITIONING" => Self::Transitioning,
            "NO_MEDIA_PRESENT" => Self::NoMedia,
            _ => Self::Unknown,
        }
    }
}

/// Searches the LAN for DLNA/UPnP MediaRenderers and Chromecast receivers in parallel.
pub async fn discover(duration: Duration) -> Result<Vec<Renderer>> {
    let duration = duration.clamp(Duration::from_millis(500), Duration::from_secs(10));
    let (dlna_res, cast_res) = tokio::join!(discover_dlna(duration), corpeti_chromecast::discover(duration));

    let mut out: Vec<Renderer> = Vec::new();
    match dlna_res {
        Ok(list) => out.extend(list),
        Err(e) => debug!("DLNA SSDP discovery error: {e:#}"),
    }
    match cast_res {
        Ok(list) => {
            for dev in list {
                let r = Renderer::from_chromecast(&dev);
                if !out.iter().any(|o| o.id == r.id) {
                    out.push(r);
                }
            }
        }
        Err(e) => debug!("Chromecast mDNS discovery error: {e:#}"),
    }
    out.sort_by_key(|a| a.name.to_lowercase());
    Ok(out)
}

async fn discover_dlna(duration: Duration) -> Result<Vec<Renderer>> {
    let locations = tokio::task::spawn_blocking(move || ssdp_search(duration))
        .await
        .context("SSDP task panicked")??;
    let mut out: Vec<Renderer> = Vec::new();
    let fetches = locations.into_iter().map(|loc| async move {
        let r = describe(&loc).await;
        if let Err(e) = &r {
            debug!("ignoring UPnP device at {loc}: {e:#}");
        }
        r.ok().flatten()
    });
    for r in futures_join_all(fetches).await.into_iter().flatten() {
        if !out.iter().any(|o| o.id == r.id) {
            out.push(r);
        }
    }
    Ok(out)
}

async fn futures_join_all<F: std::future::Future + Send + 'static>(
    futs: impl IntoIterator<Item = F>,
) -> Vec<F::Output>
where
    F::Output: Send + 'static,
{
    let handles: Vec<_> = futs.into_iter().map(tokio::spawn).collect();
    let mut out = Vec::with_capacity(handles.len());
    for h in handles {
        if let Ok(v) = h.await {
            out.push(v);
        }
    }
    out
}

fn ssdp_search(duration: Duration) -> Result<Vec<String>> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = sock.set_multicast_ttl_v4(4);
    sock.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into())?;
    let sock: std::net::UdpSocket = sock.into();
    sock.set_read_timeout(Some(Duration::from_millis(150)))?;
    let dest = SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 1900);
    let mx = duration.as_secs().clamp(1, 5);
    let msg = format!(
        "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: {mx}\r\nST: {MEDIA_RENDERER}\r\n\r\n"
    );
    let deadline = Instant::now() + duration;
    let mut next_send = Instant::now();
    let mut sent = 0;
    let mut seen = HashSet::new();
    let mut buf = [0u8; 2048];
    while Instant::now() < deadline {
        if sent < 3 && Instant::now() >= next_send {
            let _ = sock.send_to(msg.as_bytes(), dest);
            sent += 1;
            next_send = Instant::now() + Duration::from_millis(300);
        }
        if let Ok((n, _)) = sock.recv_from(&mut buf)
            && let Some(loc) = parse_ssdp_location(&buf[..n])
        {
            seen.insert(loc);
        }
    }
    Ok(seen.into_iter().collect())
}

/// LOCATION of an SSDP search response or NOTIFY for a MediaRenderer.
pub fn parse_ssdp_location(pkt: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(pkt).ok()?;
    let mut location = None;
    let mut is_renderer = false;
    for line in text.split("\r\n") {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        if k.eq_ignore_ascii_case("location") {
            location = Some(v.to_string());
        } else if (k.eq_ignore_ascii_case("st") || k.eq_ignore_ascii_case("nt"))
            && v.starts_with("urn:schemas-upnp-org:device:MediaRenderer:")
        {
            is_renderer = true;
        }
    }
    location.filter(|l| is_renderer && l.starts_with("http://"))
}

/// Fetches a device description; `None` if it is not a renderer with AVTransport.
pub async fn describe(location: &str) -> Result<Option<Renderer>> {
    let resp = http::request("GET", location, &[], &[], http::TIMEOUT).await?;
    if resp.status != 200 {
        bail!("HTTP {} for {location}", resp.status);
    }
    let Some((mut renderer, cm)) = parse_description(location, &resp.body)? else {
        return Ok(None);
    };
    if let Some((st, url)) = cm {
        match soap_call(&url, &st, "GetProtocolInfo", &[], http::TIMEOUT).await {
            Ok(body) => {
                renderer.sink_mimes = sink_mimes(&xml::text(&body, "Sink").unwrap_or_default())
            }
            Err(e) => debug!("{}: no protocol info: {e:#}", renderer.name),
        }
    }
    Ok(Some(renderer))
}

/// MIME types from a ConnectionManager `Sink` protocolInfo list (`http-get:*:<mime>:<flags>,...`).
pub fn sink_mimes(sink: &str) -> Vec<String> {
    let mut out: Vec<String> = sink
        .split(',')
        .filter_map(|p| {
            let mut f = p.trim().splitn(4, ':');
            (f.next()? == "http-get").then_some(())?;
            f.next()?;
            let mime = f.next()?.split(';').next()?.trim().to_ascii_lowercase();
            (!mime.is_empty() && mime != "*").then_some(mime)
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Drops " - "-separated parts of a name that are only the device's own IP address or
/// UDN (`192.168.0.198 - Sonos Arc - RINCON_38420BEF20BE01400` -> `Sonos Arc`). Every
/// other part is kept, so ordinary names are never shortened.
fn display_name(raw: &str, ip: IpAddr, udn: &str) -> String {
    let udn = udn.trim_start_matches("uuid:");
    let ip = ip.to_string();
    let parts: Vec<&str> = raw.split(" - ").map(str::trim).collect();
    let kept: Vec<&str> = parts
        .iter()
        .copied()
        .filter(|p| *p != ip && !p.eq_ignore_ascii_case(udn))
        .collect();
    if kept.is_empty() {
        raw.trim().to_string()
    } else {
        kept.join(" - ")
    }
}

type ServiceRef = (String, String);

/// Parses a device description into a renderer plus its ConnectionManager, if it has
/// AVTransport. Services are taken from the device that holds AVTransport (Sonos also
/// embeds a MediaServer with its own ConnectionManager).
pub fn parse_description(
    location: &str,
    body: &str,
) -> Result<Option<(Renderer, Option<ServiceRef>)>> {
    let base = Url::parse(
        &xml::text(body, "URLBase")
            .filter(|b| b.starts_with("http://"))
            .unwrap_or_else(|| location.to_string()),
    )?;
    let loc = Url::parse(location)?;
    let ip: IpAddr = loc
        .host
        .parse()
        .with_context(|| format!("renderer host {} is not an IP", loc.host))?;
    let services = |list: &str| -> Vec<ServiceRef> {
        xml::blocks(list, "service")
            .into_iter()
            .filter_map(|svc| {
                Some((
                    xml::text(svc, "serviceType")?,
                    base.join(&xml::text(svc, "controlURL")?),
                ))
            })
            .collect()
    };
    let Some(list) = xml::blocks(body, "serviceList")
        .into_iter()
        .map(services)
        .find(|l| l.iter().any(|(st, _)| st.starts_with(AV_TRANSPORT)))
    else {
        return Ok(None);
    };
    let find = |prefix: &str| list.iter().find(|(st, _)| st.starts_with(prefix)).cloned();
    let (av_type, av_url) = find(AV_TRANSPORT).expect("checked above");
    let rc = find(RENDERING_CONTROL);
    let cm = find(CONNECTION_MANAGER);
    let udn = xml::text(body, "UDN").unwrap_or_else(|| location.to_string());
    let name = xml::text(body, "friendlyName")
        .map(|n| display_name(&n, ip, &udn))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| format!("Media renderer ({ip})"));
    Ok(Some((
        Renderer {
            id: format!("dlna:{}", udn.trim_start_matches("uuid:")),
            name,
            ip,
            location: location.to_string(),
            av_transport_type: av_type,
            av_transport_url: av_url,
            rendering_control_type: rc.as_ref().map(|r| r.0.clone()),
            rendering_control_url: rc.map(|r| r.1),
            sink_mimes: Vec::new(),
            protocol: RendererProtocol::Dlna,
            port: 0,
        },
        cm,
    )))
}

/// What is being played, for the renderer's metadata.
#[derive(Debug, Clone)]
pub struct MediaInfo {
    pub url: String,
    pub title: String,
    pub mime: String,
    pub size: Option<u64>,
    pub subtitle: Option<SubtitleInfo>,
}

/// An external subtitle file the renderer can fetch.
#[derive(Debug, Clone)]
pub struct SubtitleInfo {
    pub url: String,
    pub mime: String,
    /// File extension (`srt`, `vtt`, `ass`, ...).
    pub format: String,
}

/// DLNA flags: streaming transfer, byte seek (OP=01), DLNA 1.5.
pub const DLNA_FEATURES: &str =
    "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000";

/// DIDL-Lite item describing `media` (unescaped; [`soap_call`] escapes it again as an argument).
pub fn didl_lite(media: &MediaInfo) -> String {
    let class = match media.mime.split('/').next() {
        Some("audio") => "object.item.audioItem.musicTrack",
        Some("image") => "object.item.imageItem.photo",
        _ => "object.item.videoItem",
    };
    let size = media
        .size
        .map(|s| format!(" size=\"{s}\""))
        .unwrap_or_default();
    // External subtitles: there is no single DLNA standard, so announce them every way
    // renderers are known to look for them: a second <res>, Samsung's sec:CaptionInfo(Ex)
    // and PacketVideo's pv:subtitleFileUri (as attributes of the media <res> and elements).
    let (res_attrs, subs) = match &media.subtitle {
        None => (String::new(), String::new()),
        Some(sub) => {
            let url = xml::escape(&sub.url);
            let fmt = xml::escape(&sub.format);
            let upper = fmt.to_ascii_uppercase();
            (
                format!(r#" pv:subtitleFileUri="{url}" pv:subtitleFileType="{upper}""#),
                format!(
                    concat!(
                        r#"<res protocolInfo="http-get:*:{mime}:*">{url}</res>"#,
                        r#"<sec:CaptionInfoEx sec:type="{fmt}">{url}</sec:CaptionInfoEx>"#,
                        r#"<sec:CaptionInfo sec:type="{fmt}">{url}</sec:CaptionInfo>"#,
                        r#"<pv:subtitleFileUri>{url}</pv:subtitleFileUri><pv:subtitleFileType>{upper}</pv:subtitleFileType>"#
                    ),
                    mime = xml::escape(&sub.mime),
                    url = url,
                    fmt = fmt,
                    upper = upper,
                ),
            )
        }
    };
    format!(
        concat!(
            r#"<DIDL-Lite xmlns="urn:schemas-upnp-org:metadata-1-0/DIDL-Lite/" xmlns:dc="http://purl.org/dc/elements/1.1/" "#,
            r#"xmlns:upnp="urn:schemas-upnp-org:metadata-1-0/upnp/" xmlns:dlna="urn:schemas-dlna-org:metadata-1-0/" "#,
            r#"xmlns:sec="http://www.sec.co.kr/" xmlns:pv="http://www.pv.com/pvns/">"#,
            r#"<item id="corpeti-0" parentID="-1" restricted="1"><dc:title>{title}</dc:title><upnp:class>{class}</upnp:class>"#,
            r#"<res protocolInfo="http-get:*:{mime}:{features}"{size}{res_attrs}>{url}</res>{subs}</item></DIDL-Lite>"#
        ),
        title = xml::escape(&media.title),
        class = class,
        mime = xml::escape(&media.mime),
        features = DLNA_FEATURES,
        size = size,
        res_attrs = res_attrs,
        url = xml::escape(&media.url),
        subs = subs,
    )
}

pub fn soap_envelope(service_type: &str, action: &str, args: &[(&str, &str)]) -> String {
    let mut body = String::new();
    for (k, v) in args {
        body.push_str(&format!("<{k}>{}</{k}>", xml::escape(v)));
    }
    format!(
        concat!(
            r#"<?xml version="1.0" encoding="utf-8"?>"#,
            r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/">"#,
            r#"<s:Body><u:{action} xmlns:u="{st}">{body}</u:{action}></s:Body></s:Envelope>"#
        ),
        action = action,
        st = service_type,
        body = body
    )
}

async fn soap_call(
    url: &str,
    service_type: &str,
    action: &str,
    args: &[(&str, &str)],
    timeout: Duration,
) -> Result<String> {
    let envelope = soap_envelope(service_type, action, args);
    let soap_action = format!("\"{service_type}#{action}\"");
    let resp = http::request(
        "POST",
        url,
        &[
            ("Content-Type", "text/xml; charset=\"utf-8\""),
            ("SOAPACTION", &soap_action),
        ],
        envelope.as_bytes(),
        timeout,
    )
    .await
    .with_context(|| format!("{action} request failed"))?;
    if resp.status != 200 {
        let code = xml::text(&resp.body, "errorCode").unwrap_or_default();
        let desc = xml::text(&resp.body, "errorDescription").unwrap_or_default();
        bail!(
            "TV rejected {action} (HTTP {}, UPnP error {code} {desc})",
            resp.status
        );
    }
    Ok(resp.body)
}

/// Formats seconds as the `H:MM:SS` UPnP time format.
pub fn format_time(secs: u64) -> String {
    format!("{}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
}

/// Parses `H:MM:SS[.fff]` (and `NOT_IMPLEMENTED`/empty as `None`).
pub fn parse_time(s: &str) -> Option<u64> {
    let s = s.split('.').next()?.trim();
    let mut parts = s.split(':').map(|p| p.parse::<u64>().ok());
    let (h, m, sec) = (parts.next()??, parts.next()??, parts.next()??);
    if parts.next().is_some() {
        return None;
    }
    Some(h * 3600 + m * 60 + sec)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Position {
    pub position_secs: Option<u64>,
    pub duration_secs: Option<u64>,
}

impl Renderer {
    async fn av(&self, action: &str, args: &[(&str, &str)]) -> Result<String> {
        self.av_within(http::TIMEOUT, action, args).await
    }

    async fn av_within(
        &self,
        timeout: Duration,
        action: &str,
        args: &[(&str, &str)],
    ) -> Result<String> {
        let mut all = vec![("InstanceID", "0")];
        all.extend_from_slice(args);
        soap_call(
            &self.av_transport_url,
            &self.av_transport_type,
            action,
            &all,
            timeout,
        )
        .await
    }

    async fn rc(&self, action: &str, args: &[(&str, &str)]) -> Result<String> {
        let (Some(url), Some(st)) = (&self.rendering_control_url, &self.rendering_control_type)
        else {
            bail!("{} has no volume control", self.name);
        };
        let mut all = vec![("InstanceID", "0"), ("Channel", "Master")];
        all.extend_from_slice(args);
        soap_call(url, st, action, &all, http::TIMEOUT).await
    }

    /// Loads `media` and starts playback.
    pub async fn load_and_play(&self, media: &MediaInfo) -> Result<()> {
        // A renderer still playing something else may refuse a new URI.
        let _ = self.av("Stop", &[]).await;
        let meta = didl_lite(media);
        self.av(
            "SetAVTransportURI",
            &[("CurrentURI", &media.url), ("CurrentURIMetaData", &meta)],
        )
        .await?;
        self.play().await
    }

    pub async fn play(&self) -> Result<()> {
        self.av_within(PLAY_TIMEOUT, "Play", &[("Speed", "1")])
            .await
            .map(drop)
    }

    pub async fn pause(&self) -> Result<()> {
        self.av("Pause", &[]).await.map(drop)
    }

    pub async fn stop(&self) -> Result<()> {
        self.av("Stop", &[]).await.map(drop)
    }

    pub async fn seek(&self, secs: u64) -> Result<()> {
        self.av(
            "Seek",
            &[("Unit", "REL_TIME"), ("Target", &format_time(secs))],
        )
        .await
        .map(drop)
    }

    pub async fn transport_state(&self) -> Result<TransportState> {
        let body = self.av("GetTransportInfo", &[]).await?;
        Ok(xml::text(&body, "CurrentTransportState")
            .map_or(TransportState::Unknown, |s| TransportState::parse(&s)))
    }

    pub async fn position(&self) -> Result<Position> {
        let body = self.av("GetPositionInfo", &[]).await?;
        Ok(Position {
            position_secs: xml::text(&body, "RelTime").as_deref().and_then(parse_time),
            duration_secs: xml::text(&body, "TrackDuration")
                .as_deref()
                .and_then(parse_time)
                .filter(|&d| d > 0),
        })
    }

    pub async fn volume(&self) -> Result<u8> {
        let body = self.rc("GetVolume", &[]).await?;
        xml::text(&body, "CurrentVolume")
            .and_then(|v| v.parse::<u32>().ok())
            .map(|v| v.min(100) as u8)
            .ok_or_else(|| anyhow!("no CurrentVolume in reply"))
    }

    pub async fn set_volume(&self, volume: u8) -> Result<()> {
        self.rc(
            "SetVolume",
            &[("DesiredVolume", &volume.min(100).to_string())],
        )
        .await
        .map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LG_DESC: &str = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0" xmlns:dlna="urn:schemas-dlna-org:device-1-0">
<specVersion><major>1</major><minor>0</minor></specVersion>
<device><deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType>
<friendlyName>[LG] webOS TV OLED65GX6LA</friendlyName><UDN>uuid:3745bd51-9bcf-f735-fc5c-ad805dd75449</UDN>
<serviceList>
<service><serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType><controlURL>/RenderingControl/3745bd51/control.xml</controlURL></service>
<service><serviceType>urn:schemas-upnp-org:service:ConnectionManager:1</serviceType><controlURL>/ConnectionManager/control.xml</controlURL></service>
<service><serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType><controlURL>AVTransport/control.xml</controlURL></service>
</serviceList></device></root>"#;

    #[test]
    fn parses_a_renderer_description() {
        let (r, cm) =
            parse_description("http://192.168.0.210:1527/desc/MediaRenderer.xml", LG_DESC)
                .unwrap()
                .unwrap();
        assert_eq!(
            cm.unwrap().1,
            "http://192.168.0.210:1527/ConnectionManager/control.xml"
        );
        assert_eq!(r.id, "dlna:3745bd51-9bcf-f735-fc5c-ad805dd75449");
        assert_eq!(r.name, "[LG] webOS TV OLED65GX6LA");
        assert_eq!(r.ip, "192.168.0.210".parse::<IpAddr>().unwrap());
        assert_eq!(
            r.av_transport_type,
            "urn:schemas-upnp-org:service:AVTransport:1"
        );
        assert_eq!(
            r.av_transport_url,
            "http://192.168.0.210:1527/desc/AVTransport/control.xml"
        );
        assert_eq!(
            r.rendering_control_url.as_deref(),
            Some("http://192.168.0.210:1527/RenderingControl/3745bd51/control.xml")
        );
        let no_av = LG_DESC.replace("AVTransport:1", "Other:1");
        assert!(
            parse_description("http://192.168.0.210:1527/d.xml", &no_av)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn embedded_renderer_uses_its_own_services_and_a_clean_name() {
        let sonos = r#"<root><URLBase>http://192.168.0.198:1400/</URLBase><device>
<deviceType>urn:schemas-upnp-org:device:ZonePlayer:1</deviceType>
<friendlyName>192.168.0.198 - Sonos Arc - RINCON_38420BEF20BE01400</friendlyName><UDN>uuid:RINCON_38420BEF20BE01400</UDN>
<serviceList><service><serviceType>urn:schemas-upnp-org:service:AlarmClock:1</serviceType><controlURL>/AlarmClock/Control</controlURL></service></serviceList>
<deviceList>
<device><deviceType>urn:schemas-upnp-org:device:MediaServer:1</deviceType><serviceList>
<service><serviceType>urn:schemas-upnp-org:service:ConnectionManager:1</serviceType><controlURL>/MediaServer/ConnectionManager/Control</controlURL></service>
</serviceList></device>
<device><deviceType>urn:schemas-upnp-org:device:MediaRenderer:1</deviceType><serviceList>
<service><serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType><controlURL>/MediaRenderer/RenderingControl/Control</controlURL></service>
<service><serviceType>urn:schemas-upnp-org:service:ConnectionManager:1</serviceType><controlURL>/MediaRenderer/ConnectionManager/Control</controlURL></service>
<service><serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType><controlURL>/MediaRenderer/AVTransport/Control</controlURL></service>
</serviceList></device></deviceList></device></root>"#;
        let (r, cm) = parse_description(
            "http://192.168.0.198:1400/xml/device_description.xml",
            sonos,
        )
        .unwrap()
        .unwrap();
        assert_eq!(r.name, "Sonos Arc");
        assert_eq!(
            r.av_transport_url,
            "http://192.168.0.198:1400/MediaRenderer/AVTransport/Control"
        );
        assert_eq!(
            cm.unwrap().1,
            "http://192.168.0.198:1400/MediaRenderer/ConnectionManager/Control"
        );
        let ip: IpAddr = "10.0.0.1".parse().unwrap();
        for keep in [
            "Living Room - SAMSUNG_TV_2020",
            "Living Room TV - 2nd",
            "10.0.0.1",
        ] {
            assert_eq!(display_name(keep, ip, "uuid:1234"), keep);
        }
        assert_eq!(
            display_name("10.0.0.1 - Kitchen - ABCD", ip, "uuid:abcd"),
            "Kitchen"
        );
    }

    #[test]
    fn sink_protocols_give_what_a_renderer_plays() {
        let mimes = sink_mimes(
            "http-get:*:video/mp4:DLNA.ORG_PN=AVC_MP4_HP_HD_AAC,http-get:*:audio/L16;rate=44100;channels=2:*,\
             http-get:*:audio/mpeg:*,rtsp-rtp-udp:*:video/x:*,http-get:*:VIDEO/MP4:*,http-get:*:*:*",
        );
        assert_eq!(mimes, ["audio/l16", "audio/mpeg", "video/mp4"]);
        let mut r = parse_description("http://192.168.0.210:1527/d.xml", LG_DESC)
            .unwrap()
            .unwrap()
            .0;
        assert!(r.plays_video() && r.plays_kind_of("image/png"));
        r.sink_mimes = vec!["audio/flac".into(), "audio/mpeg".into()];
        assert!(!r.plays_video() && r.plays_kind_of("audio/ogg") && !r.plays_kind_of("video/mp4"));
    }

    #[test]
    fn ssdp_location_only_for_renderers() {
        let pkt = b"HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=1800\r\nLocation: http://192.168.0.210:1527/\r\nST: urn:schemas-upnp-org:device:MediaRenderer:1\r\n\r\n";
        assert_eq!(
            parse_ssdp_location(pkt).as_deref(),
            Some("http://192.168.0.210:1527/")
        );
        let other = b"HTTP/1.1 200 OK\r\nLOCATION: http://192.168.0.210:1000/\r\nST: upnp:rootdevice\r\n\r\n";
        assert_eq!(parse_ssdp_location(other), None);
    }

    #[test]
    fn metadata_is_escaped_once_in_didl_and_again_in_soap() {
        let media = MediaInfo {
            url: "http://192.168.0.5:7280/m/abc.mkv?x=1&y=2".into(),
            title: "Tom & Jerry <S01>".into(),
            mime: "video/x-matroska".into(),
            size: Some(1234),
            subtitle: None,
        };
        let didl = didl_lite(&media);
        assert!(didl.contains("<dc:title>Tom &amp; Jerry &lt;S01&gt;</dc:title>"));
        assert!(didl.contains(r#"protocolInfo="http-get:*:video/x-matroska:DLNA.ORG_OP=01;"#));
        assert!(
            didl.contains(r#"size="1234">http://192.168.0.5:7280/m/abc.mkv?x=1&amp;y=2</res>"#)
        );
        assert!(didl.contains("object.item.videoItem"));
        let env = soap_envelope(
            "urn:schemas-upnp-org:service:AVTransport:1",
            "SetAVTransportURI",
            &[("CurrentURIMetaData", &didl)],
        );
        assert!(
            env.contains(
                "&lt;dc:title&gt;Tom &amp;amp; Jerry &amp;lt;S01&amp;gt;&lt;/dc:title&gt;"
            )
        );
        // The renderer unescapes the argument once and gets the DIDL document back.
        assert_eq!(xml::text(&env, "CurrentURIMetaData").unwrap(), didl);
    }

    #[test]
    fn subtitles_are_announced_every_known_way() {
        let media = MediaInfo {
            url: "http://h:1/m/t.mkv".into(),
            title: "Film".into(),
            mime: "video/x-matroska".into(),
            size: None,
            subtitle: Some(SubtitleInfo {
                url: "http://h:1/m/t.srt".into(),
                mime: "text/srt".into(),
                format: "srt".into(),
            }),
        };
        let didl = didl_lite(&media);
        for part in [
            r#"pv:subtitleFileUri="http://h:1/m/t.srt" pv:subtitleFileType="SRT">http://h:1/m/t.mkv</res>"#,
            r#"<res protocolInfo="http-get:*:text/srt:*">http://h:1/m/t.srt</res>"#,
            r#"<sec:CaptionInfoEx sec:type="srt">http://h:1/m/t.srt</sec:CaptionInfoEx>"#,
            "<pv:subtitleFileUri>http://h:1/m/t.srt</pv:subtitleFileUri>",
            r#"xmlns:sec="http://www.sec.co.kr/" xmlns:pv="http://www.pv.com/pvns/""#,
        ] {
            assert!(didl.contains(part), "missing {part}");
        }
        // The media <res> comes first: renderers play the first resource they support.
        assert!(didl.find("t.mkv</res>").unwrap() < didl.find("t.srt</res>").unwrap());
    }

    #[test]
    fn upnp_times() {
        assert_eq!(format_time(3725), "1:02:05");
        assert_eq!(parse_time("1:02:05"), Some(3725));
        assert_eq!(parse_time("00:00:07.500"), Some(7));
        assert_eq!(parse_time("NOT_IMPLEMENTED"), None);
        assert_eq!(parse_time(""), None);
    }

    #[test]
    fn lg_loading_state_is_transitioning() {
        assert_eq!(
            TransportState::parse("LG_TRANSITIONING"),
            TransportState::Transitioning
        );
    }

    /// webOS answers Play only once the video has loaded, which can take over 5 s.
    #[tokio::test]
    async fn play_waits_for_a_tv_that_answers_after_loading() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut tv, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = tv.read(&mut buf).await.unwrap();
            tokio::time::sleep(Duration::from_secs(6)).await;
            tv.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
        });
        let (mut renderer, _) = parse_description(&format!("{base}/"), LG_DESC)
            .unwrap()
            .unwrap();
        renderer.av_transport_url = format!("{base}/control.xml");
        renderer.play().await.unwrap();
    }
}
