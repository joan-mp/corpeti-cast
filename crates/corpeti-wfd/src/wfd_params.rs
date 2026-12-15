//! Wi-Fi Display (Miracast WFD R1/R2) parameter parsing, encoding, and optimal capability negotiation.
//!
//! Strictly follows Wi-Fi Display Technical Specification v2.1 Tables 34–37 and §6.1.3:
//! - Preserves each M3 H.264 profile entry's own `(profile, level, cea, vesa, hh)` bitmaps without
//!   merging across disjoint profiles.
//! - Rejects missing, malformed, or mutually unsupported video capabilities (never invents a mode).
//! - Emits a single valid `(profile, level, mode)` combination with `native = 00` in M4.

use anyhow::{anyhow, bail, Result};
use corpeti_core::AudioCodec;
use std::fmt;

/// Standard WFD CEA / VESA / HH resolution bit indices (Wi-Fi Display 2.1 Tables 34–36).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WfdVideoMode {
    pub table: VideoTable,
    pub bit_index: u8,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub interlaced: bool,
}

impl WfdVideoMode {
    /// Minimum H.264 level bit required by this progressive resolution/framerate:
    /// - bit 0 (0x01) = Level 3.1 (<= 720p30, 108,000 MB/s)
    /// - bit 1 (0x02) = Level 3.2 (<= 720p60, 216,000 MB/s)
    /// - bit 2 (0x04) = Level 4.0 (<= 1080p30 / 1920x1200p30, 245,760 MB/s)
    /// - bit 3 (0x08) = Level 4.1 (<= 1080p30, 245,760 MB/s)
    /// - bit 4 (0x10) = Level 4.2 (<= 1080p60 / 1080p50, 522,240 MB/s)
    pub fn min_level_bit(self) -> u8 {
        let mbs_w = self.width.div_ceil(16);
        let mbs_h = self.height.div_ceil(16);
        let mbs_per_frame = mbs_w * mbs_h;
        let mbs_per_sec = mbs_per_frame * self.fps;
        if mbs_per_sec > 245_760 || mbs_per_frame > 8_192 {
            0x10 // Level 4.2
        } else if mbs_per_sec > 216_000 || mbs_per_frame > 5_120 {
            0x04 // Level 4.0
        } else if mbs_per_sec > 108_000 || mbs_per_frame > 3_600 {
            0x02 // Level 3.2
        } else {
            0x01 // Level 3.1
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoTable {
    Cea,
    Vesa,
    Hh,
}

/// Progressive WFD CEA & VESA modes per Wi-Fi Display Technical Specification v2.1 Tables 34–35,
/// ordered by visual quality & 16:9 TV compatibility.
pub const STANDARD_VIDEO_MODES: &[WfdVideoMode] = &[
    // CEA 1080p modes (Table 34: bit 8 = 60Hz, 13 = 50Hz, 7 = 30Hz, 12 = 25Hz, 16 = 24Hz)
    WfdVideoMode { table: VideoTable::Cea, bit_index: 8, width: 1920, height: 1080, fps: 60, interlaced: false },
    WfdVideoMode { table: VideoTable::Cea, bit_index: 13, width: 1920, height: 1080, fps: 50, interlaced: false },
    WfdVideoMode { table: VideoTable::Cea, bit_index: 7, width: 1920, height: 1080, fps: 30, interlaced: false },
    WfdVideoMode { table: VideoTable::Cea, bit_index: 12, width: 1920, height: 1080, fps: 25, interlaced: false },
    WfdVideoMode { table: VideoTable::Cea, bit_index: 16, width: 1920, height: 1080, fps: 24, interlaced: false },
    // VESA 1920x1200p30 (Table 35: bit 28; no WFD bit exists for 1920x1200p60)
    WfdVideoMode { table: VideoTable::Vesa, bit_index: 28, width: 1920, height: 1200, fps: 30, interlaced: false },
    // VESA 60Hz widescreen modes (Table 35: bit 21 = 1600x900, 19 = 1440x900, 13 = 1366x768)
    WfdVideoMode { table: VideoTable::Vesa, bit_index: 21, width: 1600, height: 900, fps: 60, interlaced: false },
    WfdVideoMode { table: VideoTable::Vesa, bit_index: 19, width: 1440, height: 900, fps: 60, interlaced: false },
    WfdVideoMode { table: VideoTable::Vesa, bit_index: 13, width: 1366, height: 768, fps: 60, interlaced: false },
    // CEA 720p modes (Table 34: bit 6 = 60Hz, 11 = 50Hz, 5 = 30Hz, 10 = 25Hz, 15 = 24Hz)
    WfdVideoMode { table: VideoTable::Cea, bit_index: 6, width: 1280, height: 720, fps: 60, interlaced: false },
    WfdVideoMode { table: VideoTable::Cea, bit_index: 11, width: 1280, height: 720, fps: 50, interlaced: false },
    WfdVideoMode { table: VideoTable::Cea, bit_index: 5, width: 1280, height: 720, fps: 30, interlaced: false },
    WfdVideoMode { table: VideoTable::Cea, bit_index: 10, width: 1280, height: 720, fps: 25, interlaced: false },
    // CEA 480p fallback (Table 34: bit 1 = 720x480p60, bit 0 = 640x480p60)
    WfdVideoMode { table: VideoTable::Cea, bit_index: 1, width: 720, height: 480, fps: 60, interlaced: false },
    WfdVideoMode { table: VideoTable::Cea, bit_index: 0, width: 640, height: 480, fps: 60, interlaced: false },
];

/// A single H.264 codec profile entry from `wfd_video_formats`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WfdVideoProfile {
    pub profile_bitmap: u8, // bit 0 = CBP (0x01), bit 1 = CHP (0x02)
    pub level_bitmap: u8,   // bit 0 = 3.1, bit 1 = 3.2, bit 2 = 4.0, bit 3 = 4.1, bit 4 = 4.2
    pub cea_bitmap: u32,
    pub vesa_bitmap: u32,
    pub hh_bitmap: u32,
    pub latency: u8,
    pub min_slice_size: u16,
    pub slice_enc_params: u16,
    pub frame_rate_control: u8,
}

impl WfdVideoProfile {
    pub fn supports_mode(&self, mode: WfdVideoMode) -> bool {
        let mask = 1u32 << mode.bit_index;
        let bit_set = match mode.table {
            VideoTable::Cea => (self.cea_bitmap & mask) != 0,
            VideoTable::Vesa => (self.vesa_bitmap & mask) != 0,
            VideoTable::Hh => (self.hh_bitmap & mask) != 0,
        };
        if !bit_set {
            return false;
        }
        self.best_level_for(mode).is_some()
    }

    /// Returns `(level_bit, level_str)` if this profile advertises an H.264 level capable of `mode`.
    /// Note: WFD Sinks advertise either a single highest level bit (e.g. `0x10` for L4.2 on LG webOS)
    /// or a cumulative bitmask (e.g. `0x1F`). Any bit >= `mode.min_level_bit()` satisfies the mode.
    pub fn best_level_for(&self, mode: WfdVideoMode) -> Option<(u8, &'static str)> {
        let min_bit = mode.min_level_bit();
        const LEVELS: &[(u8, &str)] = &[
            (0x10, "4.2"),
            (0x08, "4.1"),
            (0x04, "4.0"),
            (0x02, "3.2"),
            (0x01, "3.1"),
        ];
        // Pick the highest level advertised by this profile that satisfies `min_bit`
        for &(bit, name) in LEVELS {
            if (self.level_bitmap & bit) != 0 && bit >= min_bit {
                return Some((bit, name));
            }
        }
        None
    }

    /// Returns `(profile_bit, gstreamer_profile_name)` preferring CHP (High) over CBP (Constrained Baseline).
    pub fn best_profile(&self) -> Option<(u8, &'static str)> {
        if (self.profile_bitmap & 0x02) != 0 {
            Some((0x02, "high"))
        } else if (self.profile_bitmap & 0x01) != 0 {
            Some((0x01, "constrained-baseline"))
        } else {
            None
        }
    }

    fn to_entry_string(&self) -> String {
        format!(
            "{:02x} {:02x} {:08x} {:08x} {:08x} {:02x} {:04x} {:04x} {:02x} none none",
            self.profile_bitmap,
            self.level_bitmap,
            self.cea_bitmap,
            self.vesa_bitmap,
            self.hh_bitmap,
            self.latency,
            self.min_slice_size,
            self.slice_enc_params,
            self.frame_rate_control,
        )
    }
}

/// Parsed `wfd_video_formats` capability string from M3 response (or formatted M4 selection).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WfdVideoFormat {
    pub native: u8,
    pub preferred_display_mode: u8,
    pub profiles: Vec<WfdVideoProfile>,
}

impl WfdVideoFormat {
    /// Decodes the sink's advertised `native` byte (Table 33: bits 7..3 = bit index, bits 2..0 = table)
    /// into its matching `WfdVideoMode` (e.g. `0x40` -> CEA bit 8 = `1920x1080@60Hz` on LG OLED TVs!).
    pub fn native_mode(&self) -> Option<WfdVideoMode> {
        let tbl = match self.native & 0x07 {
            0 => VideoTable::Cea,
            1 => VideoTable::Vesa,
            2 => VideoTable::Hh,
            _ => return None,
        };
        let bit_idx = self.native >> 3;
        STANDARD_VIDEO_MODES
            .iter()
            .copied()
            .find(|m| m.table == tbl && m.bit_index == bit_idx)
    }

    /// Advertised sink capability string for a modern 1080p60 High-Profile TV (used by `corpeti-sink`).
    /// Properly advertises CEA bit 8 (`0x0000_0100` = 1080p60), bit 7 (`1080p30`), bit 6 (`720p60`), etc.
    pub fn modern_1080p60_sink() -> Self {
        Self {
            native: 0x40, // CEA bit index 8 (1080p60) << 3 | 0
            preferred_display_mode: 0x00,
            profiles: vec![WfdVideoProfile {
                profile_bitmap: 0x03, // CBP + CHP (High Profile)
                level_bitmap: 0x1F,   // Levels 3.1 through 4.2
                cea_bitmap: (1 << 8)
                    | (1 << 7)
                    | (1 << 6)
                    | (1 << 5)
                    | (1 << 1)
                    | (1 << 0),
                vesa_bitmap: (1 << 28) | (1 << 21) | (1 << 19) | (1 << 13),
                hh_bitmap: 0x0000_0000,
                latency: 0x00,
                min_slice_size: 0x0000,
                slice_enc_params: 0x0000,
                frame_rate_control: 0x11,
            }],
        }
    }

    /// Parses WFD `wfd_video_formats` line value, keeping EVERY comma-separated H.264 codec profile
    /// intact (never merging bitmaps across profiles).
    /// Format:
    /// `<native> <pref> <profile> <level> <cea> <vesa> <hh> <latency> <min-slice> <slice-enc> <frc> <max-hres> <max-vres>[, <profile> <level> ...]`
    pub fn parse(val: &str) -> Result<Self> {
        let trimmed = val.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
            bail!("wfd_video_formats is empty or 'none'");
        }
        let mut entries = trimmed.split(',');
        let first_str = entries
            .next()
            .ok_or_else(|| anyhow!("missing first wfd_video_formats entry"))?
            .trim();
        let parts: Vec<&str> = first_str.split_whitespace().collect();
        if parts.len() < 11 {
            bail!(
                "malformed wfd_video_formats first entry (expected >=11 fields, got {}): '{}'",
                parts.len(),
                first_str
            );
        }
        let native = u8::from_str_radix(parts[0], 16)
            .map_err(|_| anyhow!("invalid hex native byte '{}'", parts[0]))?;
        let preferred_display_mode = u8::from_str_radix(parts[1], 16)
            .map_err(|_| anyhow!("invalid hex preferred_display_mode '{}'", parts[1]))?;

        let first_profile = parse_profile_fields(&parts[2..])?;
        let mut profiles = vec![first_profile];

        for extra in entries {
            let extra_trimmed = extra.trim();
            if extra_trimmed.is_empty() {
                continue;
            }
            let ep: Vec<&str> = extra_trimmed.split_whitespace().collect();
            if ep.len() < 9 {
                bail!(
                    "malformed additional wfd_video_formats profile (expected >=9 fields, got {}): '{}'",
                    ep.len(),
                    extra_trimmed
                );
            }
            profiles.push(parse_profile_fields(&ep)?);
        }

        Ok(Self {
            native,
            preferred_display_mode,
            profiles,
        })
    }

    pub fn to_wfd_string(&self) -> String {
        let mut out = format!("{:02x} {:02x}", self.native, self.preferred_display_mode);
        for (idx, p) in self.profiles.iter().enumerate() {
            if idx == 0 {
                out.push(' ');
            } else {
                out.push_str(", ");
            }
            out.push_str(&p.to_entry_string());
        }
        out
    }

    pub fn supports_mode(&self, mode: WfdVideoMode) -> bool {
        self.profiles
            .iter()
            .any(|p| p.best_profile().is_some() && p.supports_mode(mode))
    }
}

fn parse_profile_fields(f: &[&str]) -> Result<WfdVideoProfile> {
    if f.len() < 9 {
        bail!("wfd_video_formats profile needs at least 9 fields, got {}", f.len());
    }
    Ok(WfdVideoProfile {
        profile_bitmap: u8::from_str_radix(f[0], 16)
            .map_err(|_| anyhow!("invalid hex profile '{}'", f[0]))?,
        level_bitmap: u8::from_str_radix(f[1], 16)
            .map_err(|_| anyhow!("invalid hex level '{}'", f[1]))?,
        cea_bitmap: u32::from_str_radix(f[2], 16)
            .map_err(|_| anyhow!("invalid hex cea_bitmap '{}'", f[2]))?,
        vesa_bitmap: u32::from_str_radix(f[3], 16)
            .map_err(|_| anyhow!("invalid hex vesa_bitmap '{}'", f[3]))?,
        hh_bitmap: u32::from_str_radix(f[4], 16)
            .map_err(|_| anyhow!("invalid hex hh_bitmap '{}'", f[4]))?,
        latency: u8::from_str_radix(f[5], 16)
            .map_err(|_| anyhow!("invalid hex latency '{}'", f[5]))?,
        min_slice_size: u16::from_str_radix(f[6], 16)
            .map_err(|_| anyhow!("invalid hex min_slice_size '{}'", f[6]))?,
        slice_enc_params: u16::from_str_radix(f[7], 16)
            .map_err(|_| anyhow!("invalid hex slice_enc_params '{}'", f[7]))?,
        frame_rate_control: u8::from_str_radix(f[8], 16)
            .map_err(|_| anyhow!("invalid hex frc '{}'", f[8]))?,
    })
}

/// Selected video parameters negotiated for M4 `SET_PARAMETER`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedVideo {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub profile: &'static str, // "high" or "constrained-baseline"
    pub level: &'static str,   // "4.2", "4.1", "4.0", "3.2", "3.1"
    pub wfd_format_string: String,
    /// Non-`None` when the sink did not advertise the exact requested `(W, H, fps)` and a fallback was chosen.
    pub fallback_reason: Option<String>,
}

impl fmt::Display for NegotiatedVideo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}x{}@{}Hz (H.264 {} L{})",
            self.width, self.height, self.fps, self.profile, self.level
        )?;
        if let Some(ref reason) = self.fallback_reason {
            write!(f, " [{}]", reason)?;
        }
        Ok(())
    }
}

/// Parsed audio capability entries from `wfd_audio_codecs`.
#[derive(Debug, Clone, Default)]
pub struct WfdAudioCap {
    pub lpcm_44100_2ch: bool,
    pub lpcm_48000_2ch: bool,
    pub aac_48000_2ch: bool,
}

impl WfdAudioCap {
    pub fn parse(val: &str) -> Self {
        let mut cap = Self::default();
        for entry in val.split(',') {
            let parts: Vec<&str> = entry.split_whitespace().collect();
            if parts.len() < 2 {
                continue;
            }
            let modes = u32::from_str_radix(parts[1], 16).unwrap_or(0);
            match parts[0].to_ascii_uppercase().as_str() {
                "LPCM" => {
                    cap.lpcm_44100_2ch = (modes & 0x01) != 0;
                    cap.lpcm_48000_2ch = (modes & 0x02) != 0;
                }
                "AAC" => {
                    cap.aac_48000_2ch = (modes & 0x01) != 0;
                }
                _ => {}
            }
        }
        cap
    }

    pub fn modern_sink_string() -> &'static str {
        "LPCM 00000003 00, AAC 00000001 00"
    }
}

/// Selected audio parameters negotiated for M4 `SET_PARAMETER`.
#[derive(Debug, Clone, Copy)]
pub struct NegotiatedAudio {
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub channels: u8,
    pub wfd_audio_string: &'static str,
}

impl fmt::Display for NegotiatedAudio {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.codec {
            AudioCodec::Lpcm48k => write!(f, "LPCM 48kHz 16-bit 2ch (0ms)"),
            AudioCodec::AacLc48k => write!(f, "AAC-LC 48kHz 2ch"),
            AudioCodec::Opus48k => write!(f, "Opus 48kHz 2ch"),
        }
    }
}

/// Aggregated capabilities returned by a Sink in RTSP M3.
#[derive(Debug, Clone)]
pub struct WfdSinkCapabilities {
    pub video: WfdVideoFormat,
    pub audio: WfdAudioCap,
    pub rtp_port0: u16,
    pub rtp_port1: u16,
    pub standby_resume_supported: bool,
}

impl Default for WfdSinkCapabilities {
    fn default() -> Self {
        Self {
            video: WfdVideoFormat::modern_1080p60_sink(),
            audio: WfdAudioCap {
                lpcm_44100_2ch: true,
                lpcm_48000_2ch: true,
                aac_48000_2ch: true,
            },
            rtp_port0: 1028,
            rtp_port1: 0,
            standby_resume_supported: true,
        }
    }
}

impl WfdSinkCapabilities {
    /// Parses M3 `GET_PARAMETER` response body lines into structured capabilities.
    /// Rejects missing or malformed `wfd_video_formats` (never silently invents 1080p60!).
    pub fn parse_m3_body(body: &str) -> Result<Self> {
        let mut video: Option<WfdVideoFormat> = None;
        let mut audio = WfdAudioCap::default();
        let mut rtp_port0: u16 = 1028;
        let mut rtp_port1: u16 = 0;
        let mut standby_resume_supported = false;

        for line in body.lines() {
            let Some((k, v)) = line.split_once(':') else {
                continue;
            };
            let key = k.trim();
            let val = v.trim();
            match key {
                "wfd_video_formats" => {
                    video = Some(WfdVideoFormat::parse(val)?);
                }
                "wfd_audio_codecs" => {
                    audio = WfdAudioCap::parse(val);
                }
                "wfd_client_rtp_ports" => {
                    // Format: RTP/AVP/UDP;unicast <port0> <port1> mode=play
                    let parts: Vec<&str> = val.split_whitespace().collect();
                    if parts.len() >= 3 {
                        if let Ok(p0) = parts[1].parse::<u16>()
                            && p0 > 0 {
                                rtp_port0 = p0;
                            }
                        if let Ok(p1) = parts[2].parse::<u16>() {
                            rtp_port1 = p1;
                        }
                    }
                }
                "wfd_standby_resume_capability" => {
                    standby_resume_supported = val.eq_ignore_ascii_case("supported");
                }
                _ => {}
            }
        }

        let video = video.ok_or_else(|| anyhow!("M3 response missing wfd_video_formats"))?;
        Ok(Self {
            video,
            audio,
            rtp_port0,
            rtp_port1,
            standby_resume_supported,
        })
    }

    /// Negotiates ONE complete, mutually supported `(profile, level, mode)` combination strictly from
    /// the sink's advertised per-profile bitmaps (optionally honoring the sink's own advertised
    /// `native` timing when a profile has a compatible H.264 level, e.g. LG webOS `native=0x40` +
    /// Level 4.2 = `1920x1080@60Hz`!). Returns `Err` if no common mode exists.
    pub fn negotiate_video(
        &self,
        desired_w: u32,
        desired_h: u32,
        desired_fps: u32,
    ) -> Result<NegotiatedVideo> {
        self.negotiate_video_inner(desired_w, desired_h, desired_fps, true)
    }

    /// Strict bitmap-only negotiation (ignores `native` byte fallback if a sink rejects native M4).
    pub fn negotiate_video_strict(
        &self,
        desired_w: u32,
        desired_h: u32,
        desired_fps: u32,
    ) -> Result<NegotiatedVideo> {
        self.negotiate_video_inner(desired_w, desired_h, desired_fps, false)
    }

    fn negotiate_video_inner(
        &self,
        desired_w: u32,
        desired_h: u32,
        desired_fps: u32,
        allow_native_timing: bool,
    ) -> Result<NegotiatedVideo> {
        let native_mode = if allow_native_timing {
            self.video.native_mode()
        } else {
            None
        };

        // Helper: find the best profile entry (preferring CHP High over CBP) that supports `mode`
        let best_profile_for_mode = |mode: WfdVideoMode| -> Option<(u8, &'static str, u8, &'static str)> {
            let mut best: Option<(u8, &'static str, u8, &'static str)> = None;
            let matches_native = native_mode == Some(mode);
            for p in &self.video.profiles {
                let Some((pbit, pname)) = p.best_profile() else {
                    continue;
                };
                // Mode must EITHER be set in this profile's resolution bitmap OR match the sink's
                // advertised `native` timing while this profile also has non-empty video bitmaps
                // AND a sufficient H.264 level (e.g. LG OLED65GX6LA: native=0x40 + L4.2 = 1080p60!).
                let has_any_mode = (p.cea_bitmap | p.vesa_bitmap | p.hh_bitmap) != 0;
                let supported = p.supports_mode(mode)
                    || (matches_native && has_any_mode && p.best_level_for(mode).is_some());
                if !supported {
                    continue;
                }
                let Some((lbit, lname)) = p.best_level_for(mode) else {
                    continue;
                };
                let replace = match best {
                    None => true,
                    Some((cur_pbit, _, cur_lbit, _)) => {
                        (pbit > cur_pbit) || (pbit == cur_pbit && lbit > cur_lbit)
                    }
                };
                if replace {
                    best = Some((pbit, pname, lbit, lname));
                }
            }
            best
        };

        // Selection priority:
        // 1. Exact (width, height, fps) match
        // 2. Same resolution, highest supported fps (e.g., 1080p60 -> 1080p30 on LG OLED65GX6LA)
        // 3. Highest supported mode <= desired resolution
        // 4. Highest supported mode at all
        let chosen = STANDARD_VIDEO_MODES
            .iter()
            .copied()
            .find_map(|m| {
                if m.width == desired_w && m.height == desired_h && m.fps == desired_fps {
                    best_profile_for_mode(m).map(|prof| (m, prof))
                } else {
                    None
                }
            })
            .or_else(|| {
                STANDARD_VIDEO_MODES.iter().copied().find_map(|m| {
                    if m.width == desired_w && m.height == desired_h {
                        best_profile_for_mode(m).map(|prof| (m, prof))
                    } else {
                        None
                    }
                })
            })
            .or_else(|| {
                STANDARD_VIDEO_MODES.iter().copied().find_map(|m| {
                    if m.width <= desired_w && m.height <= desired_h {
                        best_profile_for_mode(m).map(|prof| (m, prof))
                    } else {
                        None
                    }
                })
            })
            .or_else(|| {
                STANDARD_VIDEO_MODES
                    .iter()
                    .copied()
                    .find_map(|m| best_profile_for_mode(m).map(|prof| (m, prof)))
            });

        let Some((mode, (profile_bit, profile_name, level_bit, level_name))) = chosen else {
            bail!(
                "Sink advertised no usable WFD H.264 video format (profiles={:?})",
                self.video.profiles
            );
        };

        let mask = 1u32 << mode.bit_index;
        let (cea, vesa, hh) = match mode.table {
            VideoTable::Cea => (mask, 0, 0),
            VideoTable::Vesa => (0, mask, 0),
            VideoTable::Hh => (0, 0, mask),
        };

        // Per Wi-Fi Display 2.1 §6.1.3: M4 MUST carry native = 00 and exactly ONE mode bit,
        // ONE profile bit, and ONE H.264 level bit.
        let sel = WfdVideoFormat {
            native: 0x00,
            preferred_display_mode: 0x00,
            profiles: vec![WfdVideoProfile {
                profile_bitmap: profile_bit,
                level_bitmap: level_bit,
                cea_bitmap: cea,
                vesa_bitmap: vesa,
                hh_bitmap: hh,
                latency: 0x00,
                min_slice_size: 0x0000,
                slice_enc_params: 0x0000,
                frame_rate_control: 0x00,
            }],
        };

        let fallback_reason = if mode.width != desired_w || mode.height != desired_h || mode.fps != desired_fps {
            Some(format!(
                "requested {}x{}@{}Hz not advertised by TV; using {}x{}@{}Hz",
                desired_w, desired_h, desired_fps, mode.width, mode.height, mode.fps
            ))
        } else {
            None
        };

        Ok(NegotiatedVideo {
            width: mode.width,
            height: mode.height,
            fps: mode.fps,
            profile: profile_name,
            level: level_name,
            wfd_format_string: sel.to_wfd_string(),
            fallback_reason,
        })
    }

    /// Negotiates audio codec: prefers LPCM 48kHz 16-bit stereo (0 ms codec latency!) when requested & supported.
    pub fn negotiate_audio(&self, preferred: AudioCodec) -> NegotiatedAudio {
        match preferred {
            AudioCodec::Lpcm48k if self.audio.lpcm_48000_2ch => NegotiatedAudio {
                codec: AudioCodec::Lpcm48k,
                sample_rate: 48_000,
                channels: 2,
                wfd_audio_string: "LPCM 00000002 00",
            },
            AudioCodec::AacLc48k if self.audio.aac_48000_2ch => NegotiatedAudio {
                codec: AudioCodec::AacLc48k,
                sample_rate: 48_000,
                channels: 2,
                wfd_audio_string: "AAC 00000001 00",
            },
            _ if self.audio.lpcm_48000_2ch => NegotiatedAudio {
                codec: AudioCodec::Lpcm48k,
                sample_rate: 48_000,
                channels: 2,
                wfd_audio_string: "LPCM 00000002 00",
            },
            _ => NegotiatedAudio {
                codec: AudioCodec::AacLc48k,
                sample_rate: 48_000,
                channels: 2,
                wfd_audio_string: "AAC 00000001 00",
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Independent WFD 2.1 §6.1.3 M4 wire-format validator (never shares code with negotiate_video).
    fn decode_and_validate_m4(m4: &str) -> (u8, u8, u8, u32, u32, u32) {
        assert!(!m4.contains(','), "M4 must contain a single video format entry: {}", m4);
        let parts: Vec<&str> = m4.split_whitespace().collect();
        assert_eq!(parts.len(), 13, "M4 must have 13 tokens: {}", m4);
        let native = u8::from_str_radix(parts[0], 16).expect("native hex");
        let pref = u8::from_str_radix(parts[1], 16).expect("pref hex");
        let prof = u8::from_str_radix(parts[2], 16).expect("profile hex");
        let lvl = u8::from_str_radix(parts[3], 16).expect("level hex");
        let cea = u32::from_str_radix(parts[4], 16).expect("cea hex");
        let vesa = u32::from_str_radix(parts[5], 16).expect("vesa hex");
        let hh = u32::from_str_radix(parts[6], 16).expect("hh hex");

        assert_eq!(native, 0x00, "WFD §6.1.3 requires native=00 in M4");
        assert_eq!(pref, 0x00, "preferred_display_mode must be 00 in M4");
        assert_eq!(prof.count_ones(), 1, "M4 must select exactly 1 profile bit: {:02x}", prof);
        assert_eq!(lvl.count_ones(), 1, "M4 must select exactly 1 level bit: {:02x}", lvl);
        assert_eq!(
            cea.count_ones() + vesa.count_ones() + hh.count_ones(),
            1,
            "M4 must select exactly 1 resolution/fps bit across CEA/VESA/HH"
        );
        (native, prof, lvl, cea, vesa, hh)
    }

    const REAL_LG_OLED65GX6LA_M3: &str = "\
wfd_audio_codecs: LPCM 00000003 00, AAC 00000001 00\r\n\
wfd_video_formats: 40 00 01 10 000194FF 155575DF 00000555 00 0000 0000 1F none none, 02 10 000194FF 155575DF 00000555 00 0000 0000 1F none none\r\n\
wfd_content_protection: HDCP2.1 port=53002\r\n\
wfd_client_rtp_ports: RTP/AVP/UDP;unicast 53000 0 mode=play\r\n";

    #[test]
    fn replays_real_lg_oled65gx6la_1080p30_and_720p60() {
        let caps = WfdSinkCapabilities::parse_m3_body(REAL_LG_OLED65GX6LA_M3).unwrap();
        assert_eq!(caps.rtp_port0, 53000);
        assert_eq!(caps.video.profiles.len(), 2);

        // LG OLED65GX6LA advertises `native = 0x40` (CEA bit 8 = 1080p60) + Level 4.2 (`0x10`)
        // and accepts M4 `00000100` (1080p60) with 200 OK!
        let v1080p60 = caps.negotiate_video(1920, 1080, 60).unwrap();
        assert_eq!((v1080p60.width, v1080p60.height, v1080p60.fps), (1920, 1080, 60));
        assert_eq!(v1080p60.profile, "high");
        assert_eq!(v1080p60.level, "4.2");
        assert!(v1080p60.fallback_reason.is_none());
        let (native, prof, lvl, cea, vesa, hh) = decode_and_validate_m4(&v1080p60.wfd_format_string);
        assert_eq!((native, prof, lvl, cea, vesa, hh), (0x00, 0x02, 0x10, 0x0000_0100, 0, 0));

        // Strict bitmap-only fallback cleanly selects CEA bit 7 (0x00000080 = 1080p30)!
        let v1080_strict = caps.negotiate_video_strict(1920, 1080, 60).unwrap();
        assert_eq!((v1080_strict.width, v1080_strict.height, v1080_strict.fps), (1920, 1080, 30));
        assert!(v1080_strict.fallback_reason.is_some());
        let (native, prof, lvl, cea, vesa, hh) = decode_and_validate_m4(&v1080_strict.wfd_format_string);
        assert_eq!((native, prof, lvl, cea, vesa, hh), (0x00, 0x02, 0x10, 0x0000_0080, 0, 0));

        // Explicit 1080p30 request has NO fallback notice
        let v1080_exact = caps.negotiate_video(1920, 1080, 30).unwrap();
        assert_eq!((v1080_exact.width, v1080_exact.height, v1080_exact.fps), (1920, 1080, 30));
        assert!(v1080_exact.fallback_reason.is_none());

        // 720p60 request MUST select CEA bit 6 (0x00000040 = 1280x720p60) with CHP High L4.2!
        let v720 = caps.negotiate_video(1280, 720, 60).unwrap();
        assert_eq!((v720.width, v720.height, v720.fps), (1280, 720, 60));
        assert_eq!(v720.profile, "high");
        assert_eq!(v720.level, "4.2");
        assert!(v720.fallback_reason.is_none());
        let (_, prof, lvl, cea, vesa, hh) = decode_and_validate_m4(&v720.wfd_format_string);
        assert_eq!((prof, lvl, cea, vesa, hh), (0x02, 0x10, 0x0000_0040, 0, 0));
    }

    #[test]
    fn negotiates_1080p60_only_when_bit8_and_level42_present() {
        let modern = WfdVideoFormat::modern_1080p60_sink().to_wfd_string();
        let body = format!(
            "wfd_video_formats: {modern}\r\n\
             wfd_audio_codecs: LPCM 00000003 00, AAC 00000001 00\r\n\
             wfd_client_rtp_ports: RTP/AVP/UDP;unicast 19000 0 mode=play\r\n"
        );
        let caps = WfdSinkCapabilities::parse_m3_body(&body).unwrap();
        assert_eq!(caps.rtp_port0, 19000);
        let vid = caps.negotiate_video(1920, 1080, 60).unwrap();
        assert_eq!((vid.width, vid.height, vid.fps), (1920, 1080, 60));
        assert_eq!(vid.profile, "high");
        assert_eq!(vid.level, "4.2");
        assert!(vid.fallback_reason.is_none());
        let (_, prof, lvl, cea, vesa, hh) = decode_and_validate_m4(&vid.wfd_format_string);
        assert_eq!((prof, lvl, cea, vesa, hh), (0x02, 0x10, 0x0000_0100, 0, 0));

        // Sink advertising bit 8 (1080p60) ONLY at Level 4.0 (0x04) CANNOT do 1080p60!
        let lvl40_body = "\
wfd_video_formats: 40 00 02 04 00000180 00000000 00000000 00 0000 0000 00 none none\r\n\
wfd_client_rtp_ports: RTP/AVP/UDP;unicast 19000 0 mode=play\r\n";
        let caps40 = WfdSinkCapabilities::parse_m3_body(lvl40_body).unwrap();
        let vid40 = caps40.negotiate_video(1920, 1080, 60).unwrap();
        assert_eq!((vid40.width, vid40.height, vid40.fps), (1920, 1080, 30));
        assert_eq!(vid40.level, "4.0");
    }

    #[test]
    fn does_not_merge_disjoint_profiles() {
        // Profile 1: CBP L4.2 supports 1080p60 (bit 8 = 0x100)
        // Profile 2: CHP L3.2 supports ONLY 720p60 (bit 6 = 0x40)
        // Must NEVER invent CHP + L4.2 + 1080p60!
        let body = "\
wfd_video_formats: 00 00 01 10 00000100 00000000 00000000 00 0000 0000 00 none none, 02 02 00000040 00000000 00000000 00 0000 0000 00 none none\r\n\
wfd_client_rtp_ports: RTP/AVP/UDP;unicast 53000 0 mode=play\r\n";
        let caps = WfdSinkCapabilities::parse_m3_body(body).unwrap();

        let v1080 = caps.negotiate_video(1920, 1080, 60).unwrap();
        assert_eq!((v1080.width, v1080.height, v1080.fps), (1920, 1080, 60));
        assert_eq!(v1080.profile, "constrained-baseline");
        assert_eq!(v1080.level, "4.2");
        let (_, prof, lvl, cea, _, _) = decode_and_validate_m4(&v1080.wfd_format_string);
        assert_eq!((prof, lvl, cea), (0x01, 0x10, 0x0000_0100));

        let v720 = caps.negotiate_video(1280, 720, 60).unwrap();
        assert_eq!((v720.width, v720.height, v720.fps), (1280, 720, 60));
        assert_eq!(v720.profile, "high");
        assert_eq!(v720.level, "3.2");
        let (_, prof, lvl, cea, _, _) = decode_and_validate_m4(&v720.wfd_format_string);
        assert_eq!((prof, lvl, cea), (0x02, 0x02, 0x0000_0040));
    }

    #[test]
    fn rejects_missing_malformed_or_empty_video_capabilities() {
        assert!(WfdSinkCapabilities::parse_m3_body("wfd_audio_codecs: LPCM 00000003 00\r\n").is_err());
        assert!(WfdSinkCapabilities::parse_m3_body("wfd_video_formats: none\r\n").is_err());
        assert!(WfdSinkCapabilities::parse_m3_body("wfd_video_formats: 40 00 01\r\n").is_err());
        assert!(WfdSinkCapabilities::parse_m3_body("wfd_video_formats: ZZ 00 01 10 00000080 00000000 00000000 00 0000 0000 00 none none\r\n").is_err());

        // Valid syntax, zero supported modes -> negotiate_video must fail cleanly!
        let empty = WfdSinkCapabilities::parse_m3_body(
            "wfd_video_formats: 00 00 02 10 00000000 00000000 00000000 00 0000 0000 00 none none\r\n",
        )
        .unwrap();
        assert!(empty.negotiate_video(1920, 1080, 60).is_err());
    }
}
