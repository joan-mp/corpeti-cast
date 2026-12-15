//! Zero-Latency Wi-Fi Display (WFD) ISO/IEC 13818-1 MPEG-TS Muxer & Verification Demuxer.
//!
//! Designed from scratch to eliminate GStreamer `mpegtsmux`'s 50–150 ms collectpads holdback
//! and guarantee exact Wi-Fi Display Table 6-1 PID layout & descriptor compliance:
//! - PAT PID:   `0x0000`
//! - PMT PID:   `0x0100`
//! - PCR PID:   `0x1000`
//! - Video PID: `0x1011` (`0x1B` H.264 AVC)
//! - Audio PID: `0x1100` (`0x83` WFD LPCM 48kHz 16-bit 2ch OR `0x0F` AAC-ADTS)

use crate::h264::{H264FrameInfo, H264Normalizer};
use corpeti_core::AudioCodec;

pub const TS_PACKET_SIZE: usize = 188;
pub const TS_SYNC_BYTE: u8 = 0x47;

pub const PID_PAT: u16 = 0x0000;
pub const PID_PMT: u16 = 0x0100;
pub const PID_PCR: u16 = 0x1000;
pub const PID_VIDEO: u16 = 0x1011;
pub const PID_AUDIO: u16 = 0x1100;

pub const STREAM_TYPE_H264: u8 = 0x1B;
pub const STREAM_TYPE_HEVC: u8 = 0x24;
pub const STREAM_TYPE_AAC_ADTS: u8 = 0x0F;
pub const STREAM_TYPE_WFD_LPCM: u8 = 0x83;

pub const PES_STREAM_ID_VIDEO: u8 = 0xE0;
pub const PES_STREAM_ID_AAC: u8 = 0xC0;
pub const PES_STREAM_ID_PRIVATE_1: u8 = 0xBD;

/// Audio frame payload passed to the WFD MPEG-TS muxer.
pub enum AudioPayload<'a> {
    /// Interleaved little-endian 48kHz 16-bit stereo PCM samples (`s16le` from PipeWire).
    /// Must be a multiple of 320 bytes (80 samples = 1.667 ms WFD LPCM access unit);
    /// typical chunk is 960 bytes (5 ms) or 1920 bytes (10 ms).
    Lpcm48kS16Le(&'a [u8]),
    /// Pre-encoded AAC-LC ADTS frame(s) (starting with 0xFFF syncword).
    AacAdts(&'a [u8]),
}

/// Zero-latency WFD MPEG-TS Muxer.
///
/// Immediately serializes every H.264 Access Unit and Audio Access Unit into 188-byte TS packets
/// into a caller-provided output buffer with zero internal frame holdback.
pub struct MpegTsMuxer {
    video_is_hevc: bool,
    audio_codec: Option<AudioCodec>,
    h264: H264Normalizer,
    cc_pat: u8,
    cc_pmt: u8,
    cc_pcr: u8,
    cc_video: u8,
    cc_audio: u8,
    last_psi_pcr_90k: Option<u64>,
    last_pcr_90k: Option<u64>,
    pmt_version: u8,
    last_pmt_avc_sig: Option<(u8, u8, u8)>,
    lpcm_frame_counter: u8,
    /// Write the real `PES_packet_length` on video PES packets that fit in 16 bits.
    bounded_video_pes: bool,
    /// Pre-allocated PES assembly buffer (zero allocation on hot path!).
    pes_buf: Vec<u8>,
}

impl MpegTsMuxer {
    pub fn new(audio_codec: Option<AudioCodec>) -> Self {
        Self::new_with_video_codec(false, audio_codec)
    }

    pub fn new_with_video_codec(video_is_hevc: bool, audio_codec: Option<AudioCodec>) -> Self {
        Self {
            video_is_hevc,
            audio_codec,
            h264: H264Normalizer::new(),
            cc_pat: 0,
            cc_pmt: 0,
            cc_pcr: 0,
            cc_video: 0,
            cc_audio: 0,
            last_psi_pcr_90k: None,
            last_pcr_90k: None,
            pmt_version: 0,
            last_pmt_avc_sig: None,
            lpcm_frame_counter: 0,
            bounded_video_pes: true,
            pes_buf: Vec::with_capacity(512 * 1024),
        }
    }

    /// With an unbounded (`0`) video `PES_packet_length`, a demuxer only knows an access unit is
    /// complete when the next PES starts, holding every frame back by one frame interval
    /// (GStreamer `tsdemux`, used by webOS, behaves this way). A bounded length lets it emit the
    /// frame as soon as its last TS packet arrives. Frames too large for 16 bits (big IDRs)
    /// stay unbounded, as ISO/IEC 13818-1 allows for video. Enabled by default.
    pub fn set_bounded_video_pes(&mut self, bounded: bool) {
        self.bounded_video_pes = bounded;
    }

    pub fn set_audio_codec(&mut self, audio_codec: Option<AudioCodec>) {
        self.audio_codec = audio_codec;
        // Force immediate PAT/PMT refresh on next packet
        self.last_psi_pcr_90k = None;
    }

    pub fn set_target_fps(&mut self, fps: u32) {
        self.h264.set_target_fps(fps);
    }

    pub fn h264_normalizer(&self) -> &H264Normalizer {
        &self.h264
    }

    /// Emits a strictly monotonic PCR packet on PID 0x1000 if at least `min_interval_90k` (e.g. 1800 = 20ms)
    /// has elapsed since the previous PCR (or immediately if `force` is true).
    /// NEVER lets PCR jump backwards — critical for preventing 2–5s A/V resync buffering on LG/Samsung TVs!
    pub fn maybe_emit_pcr(&mut self, pcr_90k: u64, force: bool, out: &mut Vec<u8>) {
        let mono_pcr = match self.last_pcr_90k {
            Some(prev) if pcr_90k <= prev => {
                if !force {
                    return;
                }
                prev.wrapping_add(1)
            }
            Some(prev) if !force && pcr_90k.wrapping_sub(prev) < 1_350 => return,
            _ => pcr_90k,
        };
        self.emit_pcr(mono_pcr & 0x1_FFFF_FFFF, 0, out);
        self.last_pcr_90k = Some(mono_pcr);
    }

    /// Emits a standalone PCR heartbeat (and refreshes PAT/PMT if needed) whenever at least 30 ms
    /// (2700 ticks on 90 kHz) has elapsed since the previous PCR — guarantees PCR strictly obeys
    /// ISO/IEC 13818-1 (<= 40 ms) even when mobile LTPO displays drop to 1–24 Hz or video is paused.
    pub fn emit_pcr_heartbeat(&mut self, pcr_90k: u64, out: &mut Vec<u8>) -> bool {
        let need_pcr = self
            .last_pcr_90k
            .is_none_or(|prev| pcr_90k > prev && pcr_90k.wrapping_sub(prev) >= 2_250);
        if !need_pcr {
            return false;
        }
        let need_psi = self
            .last_psi_pcr_90k
            .is_none_or(|last| pcr_90k.wrapping_sub(last) >= 9_000);
        if need_psi {
            self.emit_pat(out);
            self.emit_pmt(out);
            self.last_psi_pcr_90k = Some(pcr_90k);
        }
        self.maybe_emit_pcr(pcr_90k, true, out);
        true
    }

    /// Muxes a single H.264/HEVC Annex-B Access Unit at `pts_90k` using an explicit strictly-monotonic
    /// master `pcr_90k` clock.
    pub fn mux_video_au_with_pcr(
        &mut self,
        raw_au: &[u8],
        pts_90k: u64,
        pcr_90k: u64,
        out: &mut Vec<u8>,
    ) -> H264FrameInfo {
        let info = if self.video_is_hevc {
            let is_idr = raw_au.windows(5).any(|w| {
                w[0] == 0 && w[1] == 0 && w[2] == 0 && w[3] == 1 && matches!((w[4] >> 1) & 0x3F, 19..=21)
            });
            self.pes_buf.clear();
            self.pes_buf.reserve(14 + raw_au.len());
            self.pes_buf.extend_from_slice(&[
                0x00, 0x00, 0x01, PES_STREAM_ID_VIDEO, 0x00, 0x00, 0x80, 0x80, 0x05,
            ]);
            write_pts_5bytes(&mut self.pes_buf, 0x20, pts_90k);
            self.pes_buf.extend_from_slice(raw_au);
            H264FrameInfo {
                is_idr,
                has_sps: is_idr,
                has_pps: is_idr,
                has_aud: true,
                nal_count: 1,
            }
        } else {
            let (normalized, info) = self.h264.normalize(raw_au);
            self.pes_buf.clear();
            self.pes_buf.reserve(14 + normalized.len());
            self.pes_buf.extend_from_slice(&[
                0x00,
                0x00,
                0x01,
                PES_STREAM_ID_VIDEO,
                0x00,
                0x00, // PES_packet_length: set below when it fits (see set_bounded_video_pes)
                0x80, // '10' marker
                0x80, // PTS_DTS_flags = '10' (PTS only, B-frames=0 => DTS == PTS)
                0x05, // PES_header_data_length = 5 bytes
            ]);
            write_pts_5bytes(&mut self.pes_buf, 0x20, pts_90k);
            self.pes_buf.extend_from_slice(normalized);
            info
        };

        if self.bounded_video_pes {
            set_pes_packet_length(&mut self.pes_buf);
        }

        // Emit PAT + PMT on every IDR and at least every 100 ms (9000 ticks)
        let need_psi = info.is_idr
            || self
                .last_psi_pcr_90k
                .is_none_or(|last| pcr_90k.wrapping_sub(last) >= 9_000);
        if need_psi {
            self.emit_pat(out);
            self.emit_pmt(out);
            self.last_psi_pcr_90k = Some(pcr_90k);
        }

        // Emit strictly monotonic PCR every <= 20ms and on every IDR
        self.maybe_emit_pcr(pcr_90k, info.is_idr, out);

        let mut cc = self.cc_video;
        packetize_pes(PID_VIDEO, &self.pes_buf, info.is_idr, &mut cc, out);
        self.cc_video = cc;

        info
    }

    /// Convenience wrapper deriving `pcr_90k` 10ms behind `pts_90k` (for single-clock tests/benchmarks).
    pub fn mux_video_au(&mut self, raw_au: &[u8], pts_90k: u64, out: &mut Vec<u8>) -> H264FrameInfo {
        let pcr = pts_90k.saturating_sub(900);
        self.mux_video_au_with_pcr(raw_au, pts_90k, pcr, out)
    }

    /// Muxes an Audio frame (WFD LPCM 48kHz 16-bit stereo or AAC-ADTS) using explicit master `pcr_90k`.
    pub fn mux_audio_with_pcr(
        &mut self,
        payload: AudioPayload<'_>,
        pts_90k: u64,
        pcr_90k: u64,
        out: &mut Vec<u8>,
    ) {
        self.maybe_emit_pcr(pcr_90k, false, out);

        self.pes_buf.clear();
        match payload {
            AudioPayload::Lpcm48kS16Le(s16le) => {
                // WFD LPCM requires multiples of 80 stereo 16-bit samples (320 bytes).
                // Split into chunks of up to 6 frames (480 samples = 10 ms = 1920 bytes) per PES.
                const WFD_LPCM_UNIT_BYTES: usize = 320; // 80 samples * 2ch * 2bytes
                const MAX_UNITS_PER_PES: usize = 6; // 10 ms per PES (WFD spec max)
                const MAX_CHUNK_BYTES: usize = WFD_LPCM_UNIT_BYTES * MAX_UNITS_PER_PES;

                let usable_len = (s16le.len() / WFD_LPCM_UNIT_BYTES) * WFD_LPCM_UNIT_BYTES;
                if usable_len == 0 {
                    return;
                }

                let mut offset = 0usize;
                let mut cur_pts = pts_90k;
                while offset < usable_len {
                    let chunk_len = (usable_len - offset).min(MAX_CHUNK_BYTES);
                    let num_units = (chunk_len / WFD_LPCM_UNIT_BYTES) as u8;
                    let pes_payload_len = 4 + chunk_len;
                    let pes_packet_len = (3 + 5 + pes_payload_len) as u16;

                    self.pes_buf.clear();
                    self.pes_buf.reserve(18 + chunk_len);
                    self.pes_buf.extend_from_slice(&[
                        0x00,
                        0x00,
                        0x01,
                        PES_STREAM_ID_PRIVATE_1,
                        (pes_packet_len >> 8) as u8,
                        (pes_packet_len & 0xFF) as u8,
                        0x84, // '10', data_alignment_indicator = 1
                        0x80, // PTS only
                        0x05, // PTS header length
                    ]);
                    write_pts_5bytes(&mut self.pes_buf, 0x20, cur_pts);

                    // 4-byte WFD LPCM Private Header (Wi-Fi Display Spec Table 6-6):
                    // [0] sub_stream_id = 0xA0
                    // [1] number_of_frame_headers = num_units (1..6)
                    // [2] emphasis(0) | mute(0) | reserved(0) | audio_frame_number(5 bits)
                    // [3] quantization(00=16-bit) | sample_rate(01=48kHz) | reserved(0) | channels(001=2ch) = 0x11
                    self.pes_buf.push(0xA0);
                    self.pes_buf.push(num_units);
                    self.pes_buf.push(self.lpcm_frame_counter & 0x1F);
                    self.pes_buf.push(0x11);
                    self.lpcm_frame_counter = self.lpcm_frame_counter.wrapping_add(1) & 0x1F;

                    // Convert S16LE -> S16BE (network byte order required by WFD LPCM spec)
                    let chunk = &s16le[offset..offset + chunk_len];
                    for pair in chunk.chunks_exact(2) {
                        self.pes_buf.push(pair[1]);
                        self.pes_buf.push(pair[0]);
                    }

                    let mut cc = self.cc_audio;
                    packetize_pes(PID_AUDIO, &self.pes_buf, false, &mut cc, out);
                    self.cc_audio = cc;

                    offset += chunk_len;
                    // 80 samples at 48 kHz = 150 ticks on 90 kHz clock! (Exact integer!)
                    cur_pts = cur_pts.wrapping_add(num_units as u64 * 150);
                }
            }
            AudioPayload::AacAdts(adts) => {
                if adts.is_empty() {
                    return;
                }
                let pes_packet_len = (3 + 5 + adts.len()).min(u16::MAX as usize) as u16;
                self.pes_buf.reserve(14 + adts.len());
                self.pes_buf.extend_from_slice(&[
                    0x00,
                    0x00,
                    0x01,
                    PES_STREAM_ID_AAC,
                    (pes_packet_len >> 8) as u8,
                    (pes_packet_len & 0xFF) as u8,
                    0x84, // data_alignment_indicator = 1
                    0x80, // PTS only
                    0x05,
                ]);
                write_pts_5bytes(&mut self.pes_buf, 0x20, pts_90k);
                self.pes_buf.extend_from_slice(adts);

                let mut cc = self.cc_audio;
                packetize_pes(PID_AUDIO, &self.pes_buf, false, &mut cc, out);
                self.cc_audio = cc;
            }
        }
    }

    /// Convenience wrapper deriving `pcr_90k` 10ms behind `pts_90k`.
    pub fn mux_audio(&mut self, payload: AudioPayload<'_>, pts_90k: u64, out: &mut Vec<u8>) {
        let pcr = pts_90k.saturating_sub(900);
        self.mux_audio_with_pcr(payload, pts_90k, pcr, out);
    }

    /// Emits a 188-byte Program Association Table (PAT) pointing Program 1 -> PMT PID 0x0100.
    pub fn emit_pat(&mut self, out: &mut Vec<u8>) {
        let mut section = [0u8; 16];
        // table_id = 0x00 (PAT)
        section[0] = 0x00;
        // section_syntax_indicator(1)=1, '0'(1)=0, reserved(2)=11, section_length(12)=13 (0x00D)
        section[1] = 0xB0;
        section[2] = 0x0D;
        // transport_stream_id = 0x0001
        section[3] = 0x00;
        section[4] = 0x01;
        // reserved(2)=11, version(5)=0, current_next(1)=1
        section[5] = 0xC1;
        // section_number = 0, last_section_number = 0
        section[6] = 0x00;
        section[7] = 0x00;
        // program_number = 1 -> PMT PID 0x0100
        section[8] = 0x00;
        section[9] = 0x01;
        section[10] = 0xE0 | ((PID_PMT >> 8) as u8 & 0x1F);
        section[11] = (PID_PMT & 0xFF) as u8;

        let crc = crc32_mpeg2(&section[..12]);
        section[12..16].copy_from_slice(&crc.to_be_bytes());

        emit_psi_packet(PID_PAT, &section, &mut self.cc_pat, out);
    }

    /// Emits a 188-byte Program Map Table (PMT) with WFD-compliant PIDs & descriptors.
    pub fn emit_pmt(&mut self, out: &mut Vec<u8>) {
        let avc_sig = self
            .h264
            .last_sps_info()
            .map(|s| (s.profile_idc, s.constraint_flags, s.level_idc))
            .unwrap_or((0x64, 0x00, 0x2A));
        if !self.video_is_hevc {
            if let Some(prev) = self.last_pmt_avc_sig
                && prev != avc_sig {
                    self.pmt_version = (self.pmt_version + 1) & 0x1F;
                }
            self.last_pmt_avc_sig = Some(avc_sig);
        }

        let mut section = Vec::with_capacity(64);
        section.push(0x02); // table_id = PMT
        section.push(0xB0); // placeholder for section_length high
        section.push(0x00); // placeholder for section_length low
        section.extend_from_slice(&[0x00, 0x01]); // program_number = 1
        section.push(0xC1 | ((self.pmt_version & 0x1F) << 1)); // version, current_next=1
        section.push(0x00); // section_number
        section.push(0x00); // last_section_number
        section.push(0xE0 | ((PID_PCR >> 8) as u8 & 0x1F));
        section.push((PID_PCR & 0xFF) as u8);

        // Program info descriptors: Registration descriptor "HDMV" (optional; helps LPCM TVs)
        // Only include HDMV registration descriptor when LPCM is active, or keep clean empty=0
        section.push(0xF0);
        section.push(0x00); // program_info_length = 0

        // Elementary stream 1: H.264 (0x1B) or WFD-R2 HEVC (0x24) Video on PID 0x1011
        if self.video_is_hevc {
            section.push(STREAM_TYPE_HEVC);
            section.push(0xE0 | ((PID_VIDEO >> 8) as u8 & 0x1F));
            section.push((PID_VIDEO & 0xFF) as u8);
            // Registration descriptor "HEVC" (tag=0x05, len=4)
            let hevc_desc: [u8; 6] = [0x05, 0x04, b'H', b'E', b'V', b'C'];
            section.push(0xF0);
            section.push(hevc_desc.len() as u8);
            section.extend_from_slice(&hevc_desc);
        } else {
            section.push(STREAM_TYPE_H264);
            section.push(0xE0 | ((PID_VIDEO >> 8) as u8 & 0x1F));
            section.push((PID_VIDEO & 0xFF) as u8);
            // AVC Video Descriptor (tag=0x28, len=4): mirror actual SPS profile/constraints/level
            // so strict TV demuxers never see a mismatch between PMT and SPS (e.g. CBP vs High).
            let (profile_idc, constraint_flags, level_idc) = avc_sig;
            let avc_desc: [u8; 6] = [0x28, 0x04, profile_idc, constraint_flags, level_idc, 0x3F];
            section.push(0xF0);
            section.push(avc_desc.len() as u8);
            section.extend_from_slice(&avc_desc);
        }

        // Elementary stream 2: Audio on PID 0x1100 (if enabled)
        if let Some(codec) = self.audio_codec {
            match codec {
                AudioCodec::Lpcm48k => {
                    section.push(STREAM_TYPE_WFD_LPCM);
                    section.push(0xE0 | ((PID_AUDIO >> 8) as u8 & 0x1F));
                    section.push((PID_AUDIO & 0xFF) as u8);
                    // WFD LPCM Audio Stream Descriptor (tag=0x83, len=2):
                    // Byte 0: sampling_freq(010=48kHz) | bits_per_sample(00=16bit) | emphasis(0) | reserved(11) = 0x43
                    // Byte 1: num_channels(001=2ch) | reserved(11111) = 0x3F
                    let lpcm_desc: [u8; 4] = [0x83, 0x02, 0x43, 0x3F];
                    section.push(0xF0);
                    section.push(lpcm_desc.len() as u8);
                    section.extend_from_slice(&lpcm_desc);
                }
                AudioCodec::AacLc48k => {
                    section.push(STREAM_TYPE_AAC_ADTS);
                    section.push(0xE0 | ((PID_AUDIO >> 8) as u8 & 0x1F));
                    section.push((PID_AUDIO & 0xFF) as u8);
                    section.push(0xF0);
                    section.push(0x00);
                }
                AudioCodec::Opus48k => {
                    // Opus is carried in Cast Streaming RTP rather than WFD MPEG-TS.
                }
            }
        }

        // Fill section_length (bytes after byte 2, including 4-byte CRC32)
        let section_len = (section.len() - 3 + 4) as u16;
        section[1] = 0xB0 | ((section_len >> 8) as u8 & 0x0F);
        section[2] = (section_len & 0xFF) as u8;

        let crc = crc32_mpeg2(&section);
        section.extend_from_slice(&crc.to_be_bytes());

        emit_psi_packet(PID_PMT, &section, &mut self.cc_pmt, out);
    }

    /// Emits a 188-byte adaptation-field-only PCR packet on PID 0x1000.
    pub fn emit_pcr(&mut self, pcr_base_90k: u64, pcr_ext_27m: u16, out: &mut Vec<u8>) {
        let mut pkt = [0xFFu8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = ((PID_PCR >> 8) as u8) & 0x1F;
        pkt[2] = (PID_PCR & 0xFF) as u8;
        // adaptation_field_control = '10' (adaptation field only, no payload).
        // Per ISO/IEC 13818-1, CC does NOT increment on adaptation-only packets.
        pkt[3] = 0x20 | (self.cc_pcr & 0x0F);
        // adaptation_field_length = 183 bytes (rest of packet)
        pkt[4] = 183;
        // flags: PCR_flag = 1 (0x10)
        pkt[5] = 0x10;
        let base = pcr_base_90k & 0x1_FFFF_FFFF;
        let ext = pcr_ext_27m & 0x01FF;
        pkt[6] = (base >> 25) as u8;
        pkt[7] = (base >> 17) as u8;
        pkt[8] = (base >> 9) as u8;
        pkt[9] = (base >> 1) as u8;
        pkt[10] = (((base & 1) as u8) << 7) | 0x7E | (((ext >> 8) as u8) & 0x01);
        pkt[11] = (ext & 0xFF) as u8;
        out.extend_from_slice(&pkt);
    }
}

fn emit_psi_packet(pid: u16, section: &[u8], cc: &mut u8, out: &mut Vec<u8>) {
    debug_assert!(section.len() <= 183);
    let mut pkt = [0xFFu8; TS_PACKET_SIZE];
    pkt[0] = TS_SYNC_BYTE;
    pkt[1] = 0x40 | (((pid >> 8) as u8) & 0x1F); // PUSI = 1
    pkt[2] = (pid & 0xFF) as u8;
    pkt[3] = 0x10 | (*cc & 0x0F); // payload only
    *cc = (*cc + 1) & 0x0F;
    pkt[4] = 0x00; // pointer_field = 0
    pkt[5..5 + section.len()].copy_from_slice(section);
    out.extend_from_slice(&pkt);
}

/// Writes `PES_packet_length` (bytes after the length field) when it fits; otherwise leaves 0.
fn set_pes_packet_length(pes: &mut [u8]) {
    let len = pes.len().saturating_sub(6);
    let field = if len <= u16::MAX as usize { len as u16 } else { 0 };
    pes[4..6].copy_from_slice(&field.to_be_bytes());
}

fn packetize_pes(pid: u16, pes: &[u8], random_access: bool, cc: &mut u8, out: &mut Vec<u8>) {
    let mut offset = 0usize;
    let total = pes.len();
    let mut first = true;

    while offset < total {
        let remaining = total - offset;
        let mut pkt = [0xFFu8; TS_PACKET_SIZE];
        pkt[0] = TS_SYNC_BYTE;
        pkt[1] = (if first { 0x40 } else { 0x00 }) | (((pid >> 8) as u8) & 0x1F);
        pkt[2] = (pid & 0xFF) as u8;

        // If we need random_access_indicator on the first packet of an IDR, or if remaining < 184,
        // we include an adaptation field for stuffing / flags.
        let need_rai = first && random_access;
        if need_rai {
            // Minimum adaptation field with RAI flag is 2 bytes (len=1, flags=0x40), leaving 182 payload bytes.
            let max_payload = 182;
            let payload_len = remaining.min(max_payload);
            let stuff_len = max_payload - payload_len;
            let af_len = 1 + stuff_len; // flags byte + stuffing bytes
            pkt[3] = 0x30 | (*cc & 0x0F); // adaptation + payload
            pkt[4] = af_len as u8;
            pkt[5] = 0x40; // random_access_indicator = 1
            let payload_start = 5 + af_len;
            pkt[payload_start..payload_start + payload_len]
                .copy_from_slice(&pes[offset..offset + payload_len]);
            offset += payload_len;
        } else if remaining >= 184 {
            pkt[3] = 0x10 | (*cc & 0x0F); // payload only
            pkt[4..188].copy_from_slice(&pes[offset..offset + 184]);
            offset += 184;
        } else {
            // Need stuffing in adaptation field
            let stuff_total = 184 - remaining;
            pkt[3] = 0x30 | (*cc & 0x0F); // adaptation + payload
            if stuff_total == 1 {
                pkt[4] = 0x00; // adaptation_field_length = 0 (just the length byte!)
            } else {
                pkt[4] = (stuff_total - 1) as u8;
                pkt[5] = 0x00; // flags = 0
                // bytes 6..(4+stuff_total) are already 0xFF stuffing
            }
            let payload_start = 4 + stuff_total;
            pkt[payload_start..188].copy_from_slice(&pes[offset..offset + remaining]);
            offset += remaining;
        }

        *cc = (*cc + 1) & 0x0F;
        first = false;
        out.extend_from_slice(&pkt);
    }
}

#[inline]
fn write_pts_5bytes(buf: &mut Vec<u8>, prefix_high_nibble: u8, pts: u64) {
    let p = pts & 0x1_FFFF_FFFF;
    buf.push((prefix_high_nibble & 0xF0) | (((p >> 29) as u8) & 0x0E) | 0x01);
    buf.push((p >> 22) as u8);
    buf.push((((p >> 14) as u8) & 0xFE) | 0x01);
    buf.push((p >> 7) as u8);
    buf.push((((p << 1) as u8) & 0xFE) | 0x01);
}

/// Standard ISO/IEC 13818-1 MPEG-2 CRC-32 (poly 0x04C11DB7, init 0xFFFFFFFF, MSB-first).
pub fn crc32_mpeg2(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= (b as u32) << 24;
        for _ in 0..8 {
            if (crc & 0x8000_0000) != 0 {
                crc = (crc << 1) ^ 0x04C1_1DB7;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

/// Demuxed elementary packet yielded by `TsDemuxer` (used by `corpeti-sink` & unit tests).
#[derive(Debug, Clone)]
pub enum TsDemuxPacket {
    Pat,
    Pmt {
        video_pid: Option<u16>,
        audio_pid: Option<u16>,
        audio_stream_type: Option<u8>,
    },
    Pcr {
        pcr_base_90k: u64,
    },
    VideoAu {
        pts_90k: u64,
        data: Vec<u8>,
    },
    AudioLpcm {
        pts_90k: u64,
        num_frames: u8,
        pcm_be: Vec<u8>,
    },
    AudioAac {
        pts_90k: u64,
        adts: Vec<u8>,
    },
}

/// Lightweight, strict MPEG-TS demuxer for sink verification, packet-loss detection, and benchmarks.
pub struct TsDemuxer {
    video_acc: Vec<u8>,
    video_pts: Option<u64>,
    audio_acc: Vec<u8>,
    audio_pts: Option<u64>,
    last_cc: [Option<u8>; 8192],
    pub cc_errors: u64,
    pub sync_errors: u64,
    pub ts_packets_parsed: u64,
}

impl Default for TsDemuxer {
    fn default() -> Self {
        Self::new()
    }
}

impl TsDemuxer {
    pub fn new() -> Self {
        Self {
            video_acc: Vec::with_capacity(256 * 1024),
            video_pts: None,
            audio_acc: Vec::with_capacity(8192),
            audio_pts: None,
            last_cc: [None; 8192],
            cc_errors: 0,
            sync_errors: 0,
            ts_packets_parsed: 0,
        }
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<TsDemuxPacket> {
        let mut events = Vec::new();
        for pkt in bytes.chunks_exact(TS_PACKET_SIZE) {
            if pkt[0] != TS_SYNC_BYTE {
                self.sync_errors += 1;
                continue;
            }
            self.ts_packets_parsed += 1;

            let pusi = (pkt[1] & 0x40) != 0;
            let pid = (((pkt[1] & 0x1F) as u16) << 8) | (pkt[2] as u16);
            let afc = (pkt[3] >> 4) & 0x03;
            let cc = pkt[3] & 0x0F;
            let has_af = (afc & 0x02) != 0;
            let has_payload = (afc & 0x01) != 0;

            // Check continuity counter for payload-bearing packets
            if has_payload && pid != 0x1FFF {
                if let Some(prev) = self.last_cc[pid as usize]
                    && ((prev + 1) & 0x0F) != cc {
                        self.cc_errors += 1;
                    }
                self.last_cc[pid as usize] = Some(cc);
            }

            let mut offset = 4usize;
            if has_af {
                let af_len = pkt[4] as usize;
                if af_len > 0 && 5 < TS_PACKET_SIZE {
                    let flags = pkt[5];
                    if (flags & 0x10) != 0 && af_len >= 7 && 11 < TS_PACKET_SIZE {
                        let base = ((pkt[6] as u64) << 25)
                            | ((pkt[7] as u64) << 17)
                            | ((pkt[8] as u64) << 9)
                            | ((pkt[9] as u64) << 1)
                            | (((pkt[10] as u64) >> 7) & 1);
                        events.push(TsDemuxPacket::Pcr { pcr_base_90k: base });
                    }
                }
                offset = (5 + af_len).min(TS_PACKET_SIZE);
            }

            if !has_payload || offset >= TS_PACKET_SIZE {
                continue;
            }
            let payload = &pkt[offset..TS_PACKET_SIZE];

            match pid {
                PID_PAT => events.push(TsDemuxPacket::Pat),
                PID_PMT
                    if pusi && !payload.is_empty() => {
                        let ptr = payload[0] as usize;
                        if 1 + ptr < payload.len()
                            && let Some(pmt) = parse_pmt_section(&payload[1 + ptr..]) {
                                events.push(pmt);
                            }
                    }
                PID_VIDEO => {
                    if pusi {
                        if let Some(pts) = self.video_pts.take()
                            && !self.video_acc.is_empty() {
                                events.push(TsDemuxPacket::VideoAu {
                                    pts_90k: pts,
                                    data: std::mem::take(&mut self.video_acc),
                                });
                            }
                        if let Some((pts, body)) = parse_pes_header(payload) {
                            self.video_pts = Some(pts);
                            self.video_acc.extend_from_slice(body);
                        }
                    } else if self.video_pts.is_some() {
                        self.video_acc.extend_from_slice(payload);
                    }
                }
                PID_AUDIO => {
                    if pusi {
                        self.flush_audio(&mut events);
                        if let Some((pts, body)) = parse_pes_header(payload) {
                            self.audio_pts = Some(pts);
                            self.audio_acc.extend_from_slice(body);
                        }
                    } else if self.audio_pts.is_some() {
                        self.audio_acc.extend_from_slice(payload);
                    }
                }
                _ => {}
            }
        }
        events
    }

    pub fn flush(&mut self) -> Vec<TsDemuxPacket> {
        let mut events = Vec::new();
        if let Some(pts) = self.video_pts.take()
            && !self.video_acc.is_empty() {
                events.push(TsDemuxPacket::VideoAu {
                    pts_90k: pts,
                    data: std::mem::take(&mut self.video_acc),
                });
            }
        self.flush_audio(&mut events);
        events
    }

    fn flush_audio(&mut self, events: &mut Vec<TsDemuxPacket>) {
        if let Some(pts) = self.audio_pts.take() {
            let acc = std::mem::take(&mut self.audio_acc);
            if acc.len() >= 4 && acc[0] == 0xA0 && acc[3] == 0x11 {
                events.push(TsDemuxPacket::AudioLpcm {
                    pts_90k: pts,
                    num_frames: acc[1],
                    pcm_be: acc[4..].to_vec(),
                });
            } else if !acc.is_empty() {
                events.push(TsDemuxPacket::AudioAac {
                    pts_90k: pts,
                    adts: acc,
                });
            }
        }
    }
}

fn parse_pes_header(data: &[u8]) -> Option<(u64, &[u8])> {
    if data.len() < 9 || data[0] != 0x00 || data[1] != 0x00 || data[2] != 0x01 {
        return None;
    }
    let flags2 = data[7];
    let hdr_len = data[8] as usize;
    let body_start = 9 + hdr_len;
    if body_start > data.len() {
        return None;
    }
    let pts = if (flags2 & 0x80) != 0 && hdr_len >= 5 {
        let b = &data[9..14];
        ((b[0] as u64 & 0x0E) << 29)
            | ((b[1] as u64) << 22)
            | ((b[2] as u64 & 0xFE) << 14)
            | ((b[3] as u64) << 7)
            | ((b[4] as u64) >> 1)
    } else {
        0
    };
    Some((pts, &data[body_start..]))
}

fn parse_pmt_section(sec: &[u8]) -> Option<TsDemuxPacket> {
    if sec.len() < 12 || sec[0] != 0x02 {
        return None;
    }
    let sec_len = (((sec[1] & 0x0F) as usize) << 8) | (sec[2] as usize);
    let end = (3 + sec_len).saturating_sub(4).min(sec.len());
    let prog_info_len = (((sec[10] & 0x0F) as usize) << 8) | (sec[11] as usize);
    let mut pos = 12 + prog_info_len;
    let mut video_pid = None;
    let mut audio_pid = None;
    let mut audio_stream_type = None;

    while pos + 5 <= end {
        let st = sec[pos];
        let pid = (((sec[pos + 1] & 0x1F) as u16) << 8) | (sec[pos + 2] as u16);
        let es_info_len = (((sec[pos + 3] & 0x0F) as usize) << 8) | (sec[pos + 4] as usize);
        if st == STREAM_TYPE_H264 || st == STREAM_TYPE_HEVC {
            video_pid = Some(pid);
        } else if st == STREAM_TYPE_WFD_LPCM || st == STREAM_TYPE_AAC_ADTS {
            audio_pid = Some(pid);
            audio_stream_type = Some(st);
        }
        pos += 5 + es_info_len;
    }

    Some(TsDemuxPacket::Pmt {
        video_pid,
        audio_pid,
        audio_stream_type,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mux_and_demux_roundtrip_video_and_lpcm() {
        let mut muxer = MpegTsMuxer::new(Some(AudioCodec::Lpcm48k));
        let mut ts_bytes = Vec::new();

        let idr = [
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A,
            0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80,
            0, 0, 0, 1, 0x65, 0x88, 0x84, 0x11, 0x22, 0x33,
        ];
        muxer.mux_video_au(&idr, 90_000, &mut ts_bytes);
        assert_eq!(ts_bytes.len() % TS_PACKET_SIZE, 0);

        // 480 samples (10 ms) of 48kHz stereo S16LE = 1920 bytes
        let mut pcm = vec![0u8; 1920];
        pcm[0] = 0x34;
        pcm[1] = 0x12; // 0x1234 LE -> 0x12, 0x34 BE
        muxer.mux_audio(AudioPayload::Lpcm48kS16Le(&pcm), 90_000, &mut ts_bytes);
        assert_eq!(ts_bytes.len() % TS_PACKET_SIZE, 0);

        let mut demux = TsDemuxer::new();
        let mut events = demux.push_bytes(&ts_bytes);
        events.extend(demux.flush());

        assert_eq!(demux.sync_errors, 0);
        assert_eq!(demux.cc_errors, 0);

        let mut saw_pat = false;
        let mut saw_pmt = false;
        let mut saw_pcr = false;
        let mut saw_video = false;
        let mut saw_audio = false;

        for ev in events {
            match ev {
                TsDemuxPacket::Pat => saw_pat = true,
                TsDemuxPacket::Pmt { video_pid, audio_pid, audio_stream_type } => {
                    assert_eq!(video_pid, Some(PID_VIDEO));
                    assert_eq!(audio_pid, Some(PID_AUDIO));
                    assert_eq!(audio_stream_type, Some(STREAM_TYPE_WFD_LPCM));
                    saw_pmt = true;
                }
                TsDemuxPacket::Pcr { pcr_base_90k } => {
                    assert_eq!(pcr_base_90k, 89_100);
                    saw_pcr = true;
                }
                TsDemuxPacket::VideoAu { pts_90k, data } => {
                    assert_eq!(pts_90k, 90_000);
                    assert!(data.starts_with(&[0, 0, 0, 1, 9]));
                    saw_video = true;
                }
                TsDemuxPacket::AudioLpcm { pts_90k, num_frames, pcm_be } => {
                    assert_eq!(pts_90k, 90_000);
                    assert_eq!(num_frames, 6);
                    assert_eq!(pcm_be.len(), 1920);
                    assert_eq!(pcm_be[0], 0x12);
                    assert_eq!(pcm_be[1], 0x34);
                    saw_audio = true;
                }
                _ => {}
            }
        }
        assert!(saw_pat && saw_pmt && saw_pcr && saw_video && saw_audio);
    }

    #[test]
    fn pmt_avc_descriptor_mirrors_sps_and_bumps_version_on_change() {
        let mut muxer = MpegTsMuxer::new(Some(AudioCodec::Lpcm48k));
        let mut out1 = Vec::new();
        // Before any SPS, PMT defaults to High 4.2 (0x64 0x00 0x2A), version 0.
        muxer.emit_pmt(&mut out1);
        assert_eq!(out1[10] & 0x3E, 0); // version = 0

        // After muxing a real Constrained Baseline L4.2 SPS (captured from Pixel 10 Pro),
        // PMT mirrors (0x42 0x40 0x2A) and bumps version to 1.
        let cbp_idr = [
            0, 0, 0, 1, 0x67, 0x42, 0x40, 0x2a, 0xe9, 0x00, 0xf0, 0x04, 0x4f, 0xcb, 0x35, 0x01,
            0x01, 0x01, 0x40, 0x00, 0x00, 0x03, 0x00, 0x40, 0x00, 0x00, 0x1e, 0x03, 0xc2, 0x01,
            0x0a, 0x80,
            0, 0, 0, 1, 0x68, 0xCE, 0x38, 0x80,
            0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00,
        ];
        let mut out2 = Vec::new();
        muxer.mux_video_au_with_pcr(&cbp_idr, 90_000, 88_200, &mut out2);
        let pmt_pkt = out2
            .chunks_exact(TS_PACKET_SIZE)
            .find(|p| (((p[1] & 0x1F) as u16) << 8 | p[2] as u16) == PID_PMT)
            .expect("PMT emitted on IDR");
        // Byte 4 is pointer_field=0, section starts at byte 5: byte 10 has version in bits 5..1.
        assert_eq!((pmt_pkt[10] >> 1) & 0x1F, 1);
        // AVC descriptor (0x28 0x04 <profile> <constraints> <level> 0x3F)
        assert!(pmt_pkt.windows(6).any(|w| w == [0x28, 0x04, 0x42, 0x40, 0x2A, 0x3F]));
    }

    #[test]
    fn pcr_heartbeat_strictly_obeys_iso_40ms_ceiling() {
        let mut muxer = MpegTsMuxer::new(Some(AudioCodec::Lpcm48k));
        let mut out = Vec::new();
        let mut emitted_pcrs = Vec::new();
        // Step in 5 ms increments (450 ticks) across 2 seconds of idle screen.
        for step in 0..400u64 {
            let pcr = 90_000 + step * 450;
            out.clear();
            if muxer.emit_pcr_heartbeat(pcr, &mut out) {
                emitted_pcrs.push(pcr);
            }
        }
        assert!(emitted_pcrs.len() >= 70, "expected >=70 heartbeats in 2s");
        for win in emitted_pcrs.windows(2) {
            let delta_ticks = win[1] - win[0];
            assert!(
                delta_ticks <= 3_600,
                "PCR gap {} ticks ({:.1} ms) violated ISO 13818-1 40 ms ceiling",
                delta_ticks,
                delta_ticks as f64 / 90.0
            );
        }
    }
}
