//! Fast zero-copy H.264 Annex-B NAL unit scanner, Access Unit normalizer, and SPS VUI inspector.

use bytes::{BufMut, BytesMut};

pub const NAL_SLICE: u8 = 1;
pub const NAL_IDR: u8 = 5;
pub const NAL_SEI: u8 = 6;
pub const NAL_SPS: u8 = 7;
pub const NAL_PPS: u8 = 8;
pub const NAL_AUD: u8 = 9;

/// A single NAL unit view within an Annex-B byte buffer.
#[derive(Debug, Clone, Copy)]
pub struct NalUnit<'a> {
    pub nal_type: u8,
    /// Payload starting at the NAL header byte (without Annex-B start code).
    pub data: &'a [u8],
}

/// Decoded key metadata from an H.264 SPS (Sequence Parameter Set).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpsVuiInfo {
    pub profile_idc: u8,
    pub constraint_flags: u8,
    pub level_idc: u8,
    pub max_num_ref_frames: u32,
    pub vui_present: bool,
    pub timing_info_present: bool,
    pub bitstream_restriction_flag: bool,
    pub max_num_reorder_frames: Option<u32>,
    pub max_dec_frame_buffering: Option<u32>,
}

/// Summary of an analyzed H.264 Access Unit.
#[derive(Debug, Clone, Copy, Default)]
pub struct H264FrameInfo {
    pub is_idr: bool,
    pub has_sps: bool,
    pub has_pps: bool,
    pub has_aud: bool,
    pub nal_count: usize,
}

/// Iterates over all NAL units in an Annex-B bitstream (`00 00 01` or `00 00 00 01` start codes).
pub fn parse_annex_b<'a>(buf: &'a [u8]) -> Vec<NalUnit<'a>> {
    let mut units = Vec::with_capacity(8);
    let len = buf.len();
    let mut i = 0;

    // Find first start code
    while i + 3 <= len {
        let sc_len = if i + 4 <= len && buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 0 && buf[i + 3] == 1 {
            4
        } else if buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 1 {
            3
        } else {
            i += 1;
            continue;
        };

        let nal_start = i + sc_len;
        let mut j = nal_start;
        while j + 3 <= len {
            if buf[j] == 0 && buf[j + 1] == 0 && (buf[j + 2] == 1 || (j + 3 < len && buf[j + 2] == 0 && buf[j + 3] == 1)) {
                break;
            }
            j += 1;
        }
        let nal_end = if j + 3 <= len { j } else { len };
        if nal_start < nal_end {
            let data = &buf[nal_start..nal_end];
            let nal_type = data[0] & 0x1F;
            units.push(NalUnit { nal_type, data });
        }
        i = nal_end;
    }

    units
}

/// Stateful H.264 Access Unit normalizer for Wi-Fi Display TV compatibility:
/// - Caches the latest SPS & PPS
/// - Ensures every Access Unit begins with an AUD (`00 00 00 01 09 F0`)
/// - Ensures every IDR frame contains fresh `SPS` + `PPS` immediately before the IDR slice
/// - Extracts SPS VUI low-latency buffering metadata (`max_num_reorder_frames`, `max_dec_frame_buffering`)
pub struct H264Normalizer {
    cached_sps: Option<Vec<u8>>,
    cached_pps: Option<Vec<u8>>,
    last_sps_info: Option<SpsVuiInfo>,
    target_fps: Option<u32>,
    scratch: BytesMut,
}

impl Default for H264Normalizer {
    fn default() -> Self {
        Self::new()
    }
}

impl H264Normalizer {
    pub fn new() -> Self {
        Self {
            cached_sps: None,
            cached_pps: None,
            last_sps_info: None,
            target_fps: None,
            scratch: BytesMut::with_capacity(256 * 1024),
        }
    }

    /// Sets the negotiated stream frame rate so encoders that omit SPS VUI `timing_info`
    /// (such as Android `c2.google.avc.encoder`) automatically get spec-compliant VUI timing.
    pub fn set_target_fps(&mut self, fps: u32) {
        if (15..=120).contains(&fps) {
            self.target_fps = Some(fps);
        }
    }

    pub fn last_sps_info(&self) -> Option<&SpsVuiInfo> {
        self.last_sps_info.as_ref()
    }

    /// Normalizes an incoming H.264 Annex-B Access Unit into an owned slice (reusing internal scratch buffer)
    /// guaranteed to satisfy WFD TV hardware decoders.
    pub fn normalize<'a>(&'a mut self, raw_au: &[u8]) -> (&'a [u8], H264FrameInfo) {
        let nals = parse_annex_b(raw_au);
        let mut info = H264FrameInfo {
            nal_count: nals.len(),
            ..Default::default()
        };

        for nal in &nals {
            match nal.nal_type {
                NAL_SPS => {
                    info.has_sps = true;
                    let dpb_patched = patch_sps_low_latency_dpb(nal.data);
                    let after_dpb = dpb_patched.as_deref().unwrap_or(nal.data);
                    let timing_patched = self
                        .target_fps
                        .and_then(|fps| inject_sps_vui_timing_info(after_dpb, fps));
                    let effective = timing_patched.as_deref().unwrap_or(after_dpb);
                    if self.cached_sps.as_deref() != Some(effective) {
                        self.cached_sps = Some(effective.to_vec());
                        self.last_sps_info = parse_sps_basic(effective);
                    }
                }
                NAL_PPS => {
                    info.has_pps = true;
                    if self.cached_pps.as_deref() != Some(nal.data) {
                        self.cached_pps = Some(nal.data.to_vec());
                    }
                }
                NAL_IDR => info.is_idr = true,
                NAL_AUD => info.has_aud = true,
                _ => {}
            }
        }

        self.scratch.clear();
        self.scratch.reserve(raw_au.len() + 256);

        // 1. Always emit AUD first (WFD Spec + Samsung/LG/Sony decoder requirement).
        //    primary_pic_type = 0 (I) for IDR, 1 (I,P) otherwise, or 7 (0xF0) universal.
        let aud_byte = if info.is_idr { 0x10 } else { 0x30 };
        self.scratch.put_slice(&[0x00, 0x00, 0x00, 0x01, NAL_AUD, aud_byte]);

        // 2. If this is an IDR and missing inline SPS/PPS, inject cached ones right after AUD.
        if info.is_idr && !info.has_sps {
            if let Some(sps) = &self.cached_sps {
                self.scratch.put_slice(&[0x00, 0x00, 0x00, 0x01]);
                self.scratch.put_slice(sps);
                info.has_sps = true;
            }
        }
        if info.is_idr && !info.has_pps {
            if let Some(pps) = &self.cached_pps {
                self.scratch.put_slice(&[0x00, 0x00, 0x00, 0x01]);
                self.scratch.put_slice(pps);
                info.has_pps = true;
            }
        }

        // 3. Emit remaining NAL units (skipping duplicate AUDs and replacing inline SPS with
        //    the low-latency DPB-patched cached SPS when available!).
        for nal in nals {
            if nal.nal_type == NAL_AUD {
                continue;
            }
            self.scratch.put_slice(&[0x00, 0x00, 0x00, 0x01]);
            if nal.nal_type == NAL_SPS {
                if let Some(ref sps) = self.cached_sps {
                    self.scratch.put_slice(sps);
                    continue;
                }
            }
            self.scratch.put_slice(nal.data);
        }

        info.has_aud = true;
        (&self.scratch, info)
    }
}

/// Remove H.264 emulation prevention bytes (`00 00 03` -> `00 00`) to get raw RBSP.
fn nal_to_rbsp(nal: &[u8]) -> Vec<u8> {
    if nal.len() <= 1 {
        return Vec::new();
    }
    let body = &nal[1..];
    let mut rbsp = Vec::with_capacity(body.len());
    let mut zeros = 0u8;
    for &b in body {
        if zeros == 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        rbsp.push(b);
        if b == 0 {
            zeros = zeros.saturating_add(1);
        } else {
            zeros = 0;
        }
    }
    rbsp
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Option<u32> {
        let byte_idx = self.bit_pos / 8;
        if byte_idx >= self.data.len() {
            return None;
        }
        let bit_idx = 7 - (self.bit_pos % 8);
        self.bit_pos += 1;
        Some(((self.data[byte_idx] >> bit_idx) & 1) as u32)
    }

    fn read_bits(&mut self, n: usize) -> Option<u32> {
        let mut val = 0u32;
        for _ in 0..n {
            val = (val << 1) | self.read_bit()?;
        }
        Some(val)
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut leading_zeros = 0usize;
        while self.read_bit()? == 0 {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return None;
            }
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(leading_zeros)?;
        Some((1u32 << leading_zeros) - 1 + suffix)
    }

    fn read_se(&mut self) -> Option<i32> {
        let ue = self.read_ue()?;
        if ue % 2 == 0 {
            Some(-((ue / 2) as i32))
        } else {
            Some(((ue + 1) / 2) as i32)
        }
    }

    fn skip_scaling_list(&mut self, size: usize) -> Option<()> {
        let mut last_scale = 8i32;
        let mut next_scale = 8i32;
        for _ in 0..size {
            if next_scale != 0 {
                let delta = self.read_se()?;
                next_scale = (last_scale + delta + 256) % 256;
            }
            last_scale = if next_scale == 0 { last_scale } else { next_scale };
        }
        Some(())
    }
}

/// Re-inserts H.264 emulation prevention bytes (`00 00 00..03` -> `00 00 03 00..03`) to build a valid NAL unit.
fn rbsp_to_nal(nal_header: u8, rbsp: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(rbsp.len() + 8);
    out.push(nal_header);
    let mut zeros = 0u8;
    for &b in rbsp {
        if zeros == 2 && b <= 0x03 {
            out.push(0x03);
            zeros = 0;
        }
        out.push(b);
        if b == 0 {
            zeros = zeros.saturating_add(1);
        } else {
            zeros = 0;
        }
    }
    out
}

struct BitWriter {
    bytes: Vec<u8>,
    cur: u8,
    bits_in_cur: u8,
}

impl BitWriter {
    fn new(cap: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(cap),
            cur: 0,
            bits_in_cur: 0,
        }
    }

    fn write_bit(&mut self, b: u8) {
        self.cur = (self.cur << 1) | (b & 1);
        self.bits_in_cur += 1;
        if self.bits_in_cur == 8 {
            self.bytes.push(self.cur);
            self.cur = 0;
            self.bits_in_cur = 0;
        }
    }

    fn write_bits(&mut self, val: u32, count: usize) {
        for shift in (0..count).rev() {
            self.write_bit(((val >> shift) & 1) as u8);
        }
    }

    fn copy_rbsp_bits(&mut self, rbsp: &[u8], start_bit: usize, end_bit: usize) {
        for pos in start_bit..end_bit {
            let bit = (rbsp[pos / 8] >> (7 - (pos % 8))) & 1;
            self.write_bit(bit);
        }
    }

    fn finish_rbsp(mut self) -> Vec<u8> {
        self.write_bit(1); // rbsp_stop_one_bit
        while self.bits_in_cur != 0 {
            self.write_bit(0);
        }
        self.bytes
    }
}

fn find_rbsp_stop_one_bit(rbsp: &[u8]) -> Option<usize> {
    let mut last_nz = rbsp.len();
    while last_nz > 0 && rbsp[last_nz - 1] == 0 {
        last_nz -= 1;
    }
    if last_nz == 0 {
        return None;
    }
    let b = rbsp[last_nz - 1];
    let tz = b.trailing_zeros() as usize;
    Some((last_nz - 1) * 8 + (7 - tz))
}

/// Injects `timing_info_present_flag = 1` (`num_units_in_tick = 1`, `time_scale = 2 * fps`,
/// `fixed_frame_rate_flag = 0`) into an H.264 SPS whose VUI omitted timing info.
/// Self-verifies the rewritten SPS before returning it so a malformed SPS is never emitted.
pub fn inject_sps_vui_timing_info(nal: &[u8], fps: u32) -> Option<Vec<u8>> {
    if !(15..=120).contains(&fps) {
        return None;
    }
    let parsed = parse_sps_positions(nal)?;
    if !parsed.info.vui_present || parsed.info.timing_info_present {
        return None;
    }
    let timing_bit_pos = parsed.timing_bit_pos?;
    let rbsp = nal_to_rbsp(nal);
    let stop_bit_pos = find_rbsp_stop_one_bit(&rbsp)?;
    if timing_bit_pos >= stop_bit_pos {
        return None;
    }

    let mut bw = BitWriter::new(rbsp.len() + 10);
    bw.copy_rbsp_bits(&rbsp, 0, timing_bit_pos);
    bw.write_bit(1); // timing_info_present_flag = 1
    bw.write_bits(1, 32); // num_units_in_tick = 1
    bw.write_bits(fps.saturating_mul(2), 32); // time_scale = 2 * fps (field clock)
    bw.write_bit(0); // fixed_frame_rate_flag = 0 (mobile VFR-safe)
    bw.copy_rbsp_bits(&rbsp, timing_bit_pos + 1, stop_bit_pos);

    let new_rbsp = bw.finish_rbsp();
    let patched = rbsp_to_nal(nal[0], &new_rbsp);
    let verify = parse_sps_basic(&patched)?;
    if verify.timing_info_present
        && verify.profile_idc == parsed.info.profile_idc
        && verify.constraint_flags == parsed.info.constraint_flags
        && verify.level_idc == parsed.info.level_idc
        && verify.max_num_ref_frames == parsed.info.max_num_ref_frames
        && verify.max_num_reorder_frames == parsed.info.max_num_reorder_frames
        && verify.max_dec_frame_buffering == parsed.info.max_dec_frame_buffering
    {
        Some(patched)
    } else {
        None
    }
}

/// Patches an H.264 SPS NAL in-place (zero bit-shifting!) when `max_num_ref_frames <= 1`,
/// `max_num_reorder_frames == 0`, and `max_dec_frame_buffering == 2`:
/// changes `ue(2)` (`0b011`, 3 bits) to `ue(1)` (`0b010`, 3 bits), cutting 1 full frame
/// (16.7–33.3 ms) of TV hardware decoder DPB buffering latency!
pub fn patch_sps_low_latency_dpb(nal: &[u8]) -> Option<Vec<u8>> {
    let parsed = parse_sps_positions(nal)?;
    let info = parsed.info;
    if info.max_num_ref_frames <= 1
        && info.max_num_reorder_frames == Some(0)
        && info.max_dec_frame_buffering == Some(2)
    {
        let start_bit = parsed.dpb_bit_pos?;
        let mut rbsp = nal_to_rbsp(nal);
        // `ue(2)` is `011` at bits `[start_bit, start_bit+1, start_bit+2]`;
        // flipping bit `start_bit + 2` from 1 -> 0 produces exact `ue(1)` = `010`!
        let flip_bit = start_bit + 2;
        let byte_idx = flip_bit / 8;
        let bit_mask = 1u8 << (7 - (flip_bit % 8));
        if byte_idx < rbsp.len() && (rbsp[byte_idx] & bit_mask) != 0 {
            rbsp[byte_idx] &= !bit_mask;
            let patched = rbsp_to_nal(nal[0], &rbsp);
            // Self-verify patched SPS before returning!
            if parse_sps_basic(&patched)
                .and_then(|p| p.max_dec_frame_buffering)
                == Some(1)
            {
                return Some(patched);
            }
        }
    }
    None
}

/// Parses H.264 SPS header & VUI parameters to inspect `max_num_ref_frames` and
/// `bitstream_restriction_flag` (which controls TV decoder reordering delay).
pub fn parse_sps_basic(nal: &[u8]) -> Option<SpsVuiInfo> {
    parse_sps_positions(nal).map(|p| p.info)
}

struct ParsedSpsPositions {
    info: SpsVuiInfo,
    dpb_bit_pos: Option<usize>,
    timing_bit_pos: Option<usize>,
}

fn parse_sps_positions(nal: &[u8]) -> Option<ParsedSpsPositions> {
    if nal.is_empty() || (nal[0] & 0x1F) != NAL_SPS {
        return None;
    }
    let rbsp = nal_to_rbsp(nal);
    let mut br = BitReader::new(&rbsp);

    let profile_idc = br.read_bits(8)? as u8;
    let constraint_flags = br.read_bits(8)? as u8;
    let level_idc = br.read_bits(8)? as u8;
    let _seq_param_set_id = br.read_ue()?;

    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134
    ) {
        let chroma_format_idc = br.read_ue()?;
        if chroma_format_idc == 3 {
            let _separate_colour_plane = br.read_bit()?;
        }
        let _bit_depth_luma = br.read_ue()?;
        let _bit_depth_chroma = br.read_ue()?;
        let _qpprime_y_zero = br.read_bit()?;
        let seq_scaling_matrix_present = br.read_bit()?;
        if seq_scaling_matrix_present == 1 {
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..count {
                if br.read_bit()? == 1 {
                    br.skip_scaling_list(if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }

    let _log2_max_frame_num = br.read_ue()?;
    let pic_order_cnt_type = br.read_ue()?;
    if pic_order_cnt_type == 0 {
        let _log2_max_poc = br.read_ue()?;
    } else if pic_order_cnt_type == 1 {
        let _delta_pic_order = br.read_bit()?;
        let _offset_non_ref = br.read_se()?;
        let _offset_top_bottom = br.read_se()?;
        let num_ref_in_cycle = br.read_ue()?;
        for _ in 0..num_ref_in_cycle {
            let _ = br.read_se()?;
        }
    }

    let max_num_ref_frames = br.read_ue()?;
    let _gaps_in_frame_num = br.read_bit()?;
    let _pic_width_mbs = br.read_ue()?;
    let _pic_height_map_units = br.read_ue()?;
    let frame_mbs_only = br.read_bit()?;
    if frame_mbs_only == 0 {
        let _mb_adaptive_frame_field = br.read_bit()?;
    }
    let _direct_8x8 = br.read_bit()?;
    let frame_cropping = br.read_bit()?;
    if frame_cropping == 1 {
        let _ = br.read_ue()?;
        let _ = br.read_ue()?;
        let _ = br.read_ue()?;
        let _ = br.read_ue()?;
    }

    let mut info = SpsVuiInfo {
        profile_idc,
        constraint_flags,
        level_idc,
        max_num_ref_frames,
        ..Default::default()
    };

    let mut dpb_bit_pos: Option<usize> = None;
    let mut timing_bit_pos: Option<usize> = None;
    let vui_present = br.read_bit()? == 1;
    info.vui_present = vui_present;
    if vui_present {
        if br.read_bit()? == 1 {
            let aspect_ratio_idc = br.read_bits(8)?;
            if aspect_ratio_idc == 255 {
                let _ = br.read_bits(16)?;
                let _ = br.read_bits(16)?;
            }
        }
        if br.read_bit()? == 1 {
            let _ = br.read_bit()?;
        }
        if br.read_bit()? == 1 {
            let _ = br.read_bits(3)?;
            let _ = br.read_bit()?;
            if br.read_bit()? == 1 {
                let _ = br.read_bits(24)?;
            }
        }
        if br.read_bit()? == 1 {
            let _ = br.read_ue()?;
            let _ = br.read_ue()?;
        }
        timing_bit_pos = Some(br.bit_pos);
        if br.read_bit()? == 1 {
            info.timing_info_present = true;
            let _ = br.read_bits(32)?;
            let _ = br.read_bits(32)?;
            let _ = br.read_bit()?;
        }
        let nal_hrd = br.read_bit()? == 1;
        if nal_hrd {
            skip_hrd(&mut br)?;
        }
        let vcl_hrd = br.read_bit()? == 1;
        if vcl_hrd {
            skip_hrd(&mut br)?;
        }
        if nal_hrd || vcl_hrd {
            let _ = br.read_bit()?;
        }
        let _pic_struct = br.read_bit()?;
        if br.read_bit()? == 1 {
            info.bitstream_restriction_flag = true;
            let _motion_vectors = br.read_bit()?;
            let _max_bytes_per_pic = br.read_ue()?;
            let _max_bits_per_mb = br.read_ue()?;
            let _log2_mv_h = br.read_ue()?;
            let _log2_mv_v = br.read_ue()?;
            info.max_num_reorder_frames = Some(br.read_ue()?);
            dpb_bit_pos = Some(br.bit_pos);
            info.max_dec_frame_buffering = Some(br.read_ue()?);
        }
    }

    Some(ParsedSpsPositions {
        info,
        dpb_bit_pos,
        timing_bit_pos,
    })
}

fn skip_hrd(br: &mut BitReader<'_>) -> Option<()> {
    let cpb_cnt = br.read_ue()? + 1;
    let _ = br.read_bits(4)?;
    let _ = br.read_bits(4)?;
    for _ in 0..cpb_cnt {
        let _ = br.read_ue()?;
        let _ = br.read_ue()?;
        let _ = br.read_bit()?;
    }
    let _ = br.read_bits(5)?;
    let _ = br.read_bits(5)?;
    let _ = br.read_bits(5)?;
    let _ = br.read_bits(5)?;
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizer_prepends_aud_and_injects_sps_pps_on_idr() {
        let mut norm = H264Normalizer::new();
        // First AU has SPS + PPS + IDR (no AUD)
        let first = [
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2A, // SPS
            0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80, // PPS
            0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, // IDR
        ];
        let (out1, info1) = norm.normalize(&first);
        assert!(info1.is_idr);
        assert!(info1.has_aud);
        assert!(info1.has_sps);
        assert!(info1.has_pps);
        let nals1 = parse_annex_b(out1);
        assert_eq!(nals1[0].nal_type, NAL_AUD);
        assert_eq!(nals1[1].nal_type, NAL_SPS);
        assert_eq!(nals1[2].nal_type, NAL_PPS);
        assert_eq!(nals1[3].nal_type, NAL_IDR);

        // Second AU is an IDR without SPS/PPS -> should auto-inject cached SPS/PPS!
        let second = [0, 0, 0, 1, 0x65, 0xAA, 0xBB];
        let (out2, info2) = norm.normalize(&second);
        assert!(info2.is_idr);
        assert!(info2.has_sps);
        assert!(info2.has_pps);
        let nals2 = parse_annex_b(out2);
        assert_eq!(nals2[0].nal_type, NAL_AUD);
        assert_eq!(nals2[1].nal_type, NAL_SPS);
        assert_eq!(nals2[2].nal_type, NAL_PPS);
        assert_eq!(nals2[3].nal_type, NAL_IDR);
    }

    #[test]
    fn injects_vui_timing_info_into_real_pixel_tensor_sps() {
        // Real 19-byte SPS captured from Google Pixel 10 Pro `c2.google.avc.encoder`
        let pixel_sps: [u8; 19] = [
            0x67, 0x64, 0x00, 0x2a, 0xac, 0xd2, 0x01, 0xe0, 0x08, 0x9f, 0x96, 0x6a, 0x02, 0x02,
            0x02, 0x0f, 0x08, 0x04, 0x2a,
        ];
        let orig = parse_sps_basic(&pixel_sps).expect("parse real pixel SPS");
        assert_eq!(orig.profile_idc, 100);
        assert_eq!(orig.level_idc, 42);
        assert_eq!(orig.max_num_ref_frames, 1);
        assert!(orig.vui_present);
        assert!(!orig.timing_info_present);
        assert_eq!(orig.max_num_reorder_frames, Some(0));
        assert_eq!(orig.max_dec_frame_buffering, Some(1));

        let patched = inject_sps_vui_timing_info(&pixel_sps, 60).expect("inject 60fps VUI timing");
        let after = parse_sps_basic(&patched).expect("parse patched pixel SPS");
        assert!(after.timing_info_present);
        assert_eq!(after.profile_idc, 100);
        assert_eq!(after.level_idc, 42);
        assert_eq!(after.max_num_ref_frames, 1);
        assert_eq!(after.max_num_reorder_frames, Some(0));
        assert_eq!(after.max_dec_frame_buffering, Some(1));

        // Second pass must be a no-op since timing_info is already present.
        assert!(inject_sps_vui_timing_info(&patched, 60).is_none());
    }
}
