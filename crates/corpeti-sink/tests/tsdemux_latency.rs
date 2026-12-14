//! A real GStreamer `tsdemux` (the demuxer webOS media pipelines are built on)
//! must hand each video access unit downstream as soon as its last TS packet
//! arrives, not one frame later when the next PES header shows up.

use corpeti_media::gst_dyn::{GstDyn, GST_CLOCK_TIME_NONE, GST_STATE_NULL, GST_STATE_PLAYING};
use corpeti_mux::MpegTsMuxer;

/// Minimal Annex-B access units: SPS + PPS + IDR first, then P slices.
fn access_unit(i: usize) -> Vec<u8> {
    let mut au = Vec::new();
    if i == 0 {
        au.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2a, 0xac, 0xd9, 0x40, 0x78]);
        au.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0]);
        au.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84]);
    } else {
        au.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9a, 0x02]);
    }
    // Vary the size so the last TS packet needs stuffing in some frames.
    // The filler byte identifies the frame on the demuxer's output.
    au.extend(std::iter::repeat_n(tag(i), 3_000 + i * 97));
    au
}

fn tag(i: usize) -> u8 {
    0x20 + i as u8
}

/// Returns how many of `frames` access units left `tsdemux` before the next one was pushed.
fn frames_released_without_lookahead(bounded: bool, frames: usize) -> usize {
    let gst = GstDyn::global().expect("GStreamer");
    let pipe = gst
        .parse_launch(
            "appsrc name=src is-live=true format=bytes caps=video/mpegts,systemstream=true,packetsize=188 \
             ! tsdemux ! appsink name=out sync=false",
        )
        .unwrap();
    let src = pipe.get_by_name("src").unwrap();
    let out = pipe.get_by_name("out").unwrap();
    pipe.set_state(GST_STATE_PLAYING).unwrap();

    let mut mux = MpegTsMuxer::new(None);
    mux.set_bounded_video_pes(bounded);
    let mut released = 0;
    let mut ts = Vec::new();
    for i in 0..frames {
        ts.clear();
        let pcr = 90_000 + i as u64 * 1_500;
        mux.mux_video_au_with_pcr(&access_unit(i), pcr + 1_800, pcr, &mut ts);
        assert!(src.push_raw_buffer(&ts, GST_CLOCK_TIME_NONE, GST_CLOCK_TIME_NONE));
        // Wait briefly: an unbounded frame never comes out on its own.
        let mut timeout_ns = 300_000_000;
        while let Some((data, _)) = out.try_pull_sample(timeout_ns) {
            if i > 0 && data.last() == Some(&tag(i)) {
                released += 1;
            }
            timeout_ns = 0;
        }
    }
    pipe.set_state(GST_STATE_NULL).unwrap();
    released
}

#[test]
fn bounded_video_pes_reaches_the_decoder_without_waiting_for_the_next_frame() {
    // Frame 0 (IDR) may legitimately be held while tsdemux learns the PMT.
    assert_eq!(frames_released_without_lookahead(true, 12), 11);
}

#[test]
fn unbounded_video_pes_is_held_until_the_next_frame_starts() {
    // Documents why the bounded length matters: the classic layout costs one frame.
    assert_eq!(frames_released_without_lookahead(false, 12), 0);
}
