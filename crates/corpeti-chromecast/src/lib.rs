//! Pure-Rust Google Cast (CastV2) crate:
//! - LAN discovery via mDNS (`_googlecast._tcp.local`)
//! - CastV2 TLS/Protobuf transport (`CastChannel`, port 8009)
//! - Default Media Receiver (`CC1AD845`) playback + SRT→WebVTT subtitles
//! - Cast Streaming (`0F5096E8`) ultra-low-latency H.264 + Opus AES-128-CTR RTP/RTCP screen mirroring

pub mod channel;
pub mod discovery;
pub mod hls;
pub mod media;
pub mod proto;
pub mod streaming;

pub use channel::{
    APP_CHROME_MIRRORING, APP_DEFAULT_MEDIA_RECEIVER, CastChannel, NS_CONNECTION, NS_HEARTBEAT,
    NS_MEDIA, NS_RECEIVER, NS_WEBRTC, ReceiverStatus, RunningApp, parse_receiver_status,
};
pub use discovery::{
    CAP_AUDIO_OUT, CAP_MULTIZONE_GROUP, CAP_VIDEO_OUT, ChromecastDevice, DEFAULT_CHROMECAST_PORT,
    discover, parse_googlecast_packet,
};
pub use hls::{
    FetchedResponse, HlsBoostPlan, build_highest_quality_hls, fetch_url, resolve_proxy_target,
    resolve_relative_url, rewrite_child_playlist,
};
pub use media::{
    ActiveCastMedia, CastMediaLoad, CastMediaStatus, CastPlayerState, ChromecastMediaClient,
    inspect_active_media, srt_to_vtt,
};
pub use streaming::{
    CastStreamingConfig, CastStreamingSender, FeedbackSummary, FrameCrypto,
    NegotiatedCastStreaming, NegotiatedStream, RtpPacketizer, negotiate_offer_answer,
    negotiate_streaming,
};
