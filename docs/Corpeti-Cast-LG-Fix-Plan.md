# Corpeti Cast fixes for LG webOS

*13 December 2026 in Madrid. LG OLED65GX6LA, Fedora 45, GNOME Wayland and MS-MICE.*

**Correct the mode sent to the TV, then trace fresh frames during motion.** The code builds a 1080p30 request for the 1080p60 preset. This affects both modes. Extend has an additional risk because it depends on a virtual monitor that can disappear while the daemon still owns the cast.

In Extend, the desktop appears but updates slowly or freezes. The latest warm-up produced an encoded frame, but the logs cannot show how often a new picture reached the TV. Keep Mirror’s responsive feel as the baseline for every change.

## What the LG sessions show

| Local time and mode | Observation and limit |
|---|---|
| **13:06 Mirror** | The first encoded frame arrived 80 ms after PLAY. This measures startup at the sender. TV latency needs a separate measurement. |
| **13:19 Extend, older code** | The virtual display disappeared 68 seconds before the logged Stop. This run still changed the layout after capture started. |
| **13:37 Extend, updated code** | GNOME added Meta-0 and the warm-up ran. The first encoded frame was 50,322 bytes, 681 ms after PLAY and 53 ms after the main pipeline launched. |
| **13:40:58 to 13:45:46** | GNOME removed Meta-0. PipeWire immediately reported a missing target and a broken pipe. The daemon logged Stop and restored audio 4 minutes 48 seconds later. The reason for removal is unknown. |

## What to keep

The daemon selects H.264 for this receiver, retains the Mutter connection and avoids a second layout change after capture starts. Keep the warm-up available for controlled tests. The updated GUI now tries the daemon first. Section 4 covers its remaining fallback risks.

## Recommended order

**P0 fixes before tuning.** Correct negotiation, measure fresh frames, protect H.264 references and handle source loss. Verify that Extend can share only the intended display.

**P1 improvements.** Tune pacing and timing against Mirror’s baseline. Make live controls reflect the active session. Use the LG checks in section 5 before changing defaults.

*Scope. Read-only review of the code, release binaries and existing logs. No new cast, benchmark or desktop changes were made.*

## 1. Correct the mode the TV receives

**P0 for both modes.** The TV reports its capabilities in M3. The sender selects one format in M4. The code maps 1080p60 to CEA bit 7, which means 1080p30. The current 1080p30 and 720p60 presets would signal 720p30 and 576p50 respectively. Confirm the outgoing M4 with an independent parser.

### Replay the LG capability response as a single line

```text
wfd_video_formats: 40 00 01 10 000194FF 155575DF 00000555 00 0000 0000 1F none none, 02 10 000194FF 155575DF 00000555 00 0000 0000 1F none none
```

Both profile entries include bits 6 and 7 and omit bit 8. The native byte `40` identifies 1080p60 as the display’s native timing. Choose the stream from each profile’s advertised mask. See [Wi-Fi Display 2.1, Tables 34–37](https://raw.githubusercontent.com/wiki/albfan/miraclecast/files/Wi-Fi_Display_Technical_Specification_v2.1_0.pdf#page=85).

### Fix 13 of the 16 entries in STANDARD_VIDEO_MODES

| Progressive mode | Frame rates (fps) | Current bits | Correct bits |
|---|---|---|---|
| CEA 1920 × 1080 | 60, 50, 30, 25, 24 | 7, 16, 5, 14, 13 | 8, 13, 7, 12, 16 |
| CEA 1280 × 720 | 60, 50, 30, 25 | 3, 12, 2, 11 | 6, 11, 5, 10 |
| VESA 1920 × 1200 | 60, 30 | 25, 24 | No bit for 60, 28 for 30 |
| VESA 1440 × 900 | 60 | 15 | 19 |
| VESA 1366 × 768 | 60 | 11 | 13 |

Keep VESA 1600 × 900p60 at bit 21 and CEA 720 × 480p60 and 640 × 480p60 at bits 1 and 0. Update the mock sink and tests that treat `000000AF` as 1080p60.

### Select one complete format

Keep each M3 profile, level limit and mode mask together. Remove the bitwise merge across profiles and the default 1080p60 fallback. Reject missing or unusable video capabilities. In M4, use one supported combination, the actual H.264 level and a zero native byte. Verify the H.264 sequence header (SPS), size and real frame timing against M4. See [§6.1.3](https://raw.githubusercontent.com/wiki/albfan/miraclecast/files/Wi-Fi_Display_Technical_Specification_v2.1_0.pdf#page=117).

**After the fix**, offer 1080p30 (`00000080`) for text and 720p60 (`00000040`) for motion. Offer 1080p60 only with bit 8 (`00000100`) in a compatible profile. Apply the result to the virtual display as well as the encoder and UI. Show the fallback if the request changed.

*Code. wfd_params.rs — parse, negotiate_video and modern_1080p60_sink. rtsp.rs — accept_and_negotiate. engine.rs — run_cast_session.*

## 2. Find where Extend stops updating

**P0 for Extend.** Run the same numbered animation on the physical and virtual displays. Compare one negotiated mode at a time. Scrolling a static page by hand makes it too easy to confuse an idle desktop with a stalled capture.

### Count new pictures separately from repeated buffers

Today, `capture_counter` increments when the app pulls an encoded sample. The drop counter never increments, and the reported encode time comes from waiting for that sample. The [PipeWire source](https://chromium.googlesource.com/external/gitlab.freedesktop.org/pipewire/pipewire/+/7ee2416bdd2b1f25240c063a05e1b7fea011f4dd/src/gst/gstpipewiresrc.c#1620) can resend an old buffer after 100 ms of silence. A reassuring FPS number can coexist with a frozen picture.

Report one-second summaries for a single session ID. Record timestamps, repeats and the negotiated memory type at capture. At each subsequent stage, count input, output, drops, queue age and frame gaps. Read the source sequence before keepalives or rate conversion where possible. Use the visible counter to verify freshness when metadata is missing or rewritten.

| First sign of trouble | Next change or test |
|---|---|
| **Only the virtual source** delivers few fresh frames during continuous motion. | Compare warm-up on and off at the same mode. Verify the actual Mutter refresh and PipeWire format. Test an explicit virtual mode if the installed Mutter supports it. |
| **Raw capture is regular**, but encoder output has gaps. | Time encoder input to output using matched timestamps. Compare DMA-BUF and raw upload with the same encoder. Check queue pressure and negotiated caps. |
| **Encoding is steady**, but sending is late or loses frames. | Log each queue eviction, retry and failed send. Test reference preservation and packet pacing in section 3. |
| **Sending is steady**, but the LG freezes. | Compare the same stream on a decoding test receiver. Check packet loss, timestamps, H.264 headers and TV-visible frame IDs before blaming the network. |
| **The node disappears** or the pipeline ends. | Record the first close or error event. Follow section 4. A static desktop alone must never trigger a restart. |

### Keep experiments specific to Extend

`RecordVirtual` currently logs the requested size and rate. Its options set cursor and platform flags, while PipeWire caps set a maximum rate. If input exceeds the selected rate, limit raw frames before encoding. Log the actual backend so a virtual connector captured with `RecordMonitor` stays separate from a native virtual display. Keep Mirror’s existing drop-only limiter for high-refresh displays.

*Code. display.rs — start_mutter_capture. encoder.rs — build_pipewire_dmabuf_pipeline and the sample worker. metrics.rs — TelemetrySampler.*

## 3. Keep fast video smooth in both modes

### P0. Protect the H.264 reference chain

The [encoded appsink](https://gstreamer.freedesktop.org/documentation/app/appsink.html#appsink:drop) can discard a frame when its single slot fills. The next two-slot channel also evicts its oldest frame. Later pictures can depend on that missing frame. A slow sender can even lose the first keyframe while audio and the blank image are being prepared.

**Drop stale raw frames before encoding.** Keep the existing leaky raw queue. Make the encoded queues bounded, ordered and cancellable. Start the consumer in time to retain the first independently decodable frame. A slow consumer should apply pressure upstream without blocking shutdown.

**Recover at a clean keyframe.** On loss, resume or unblank, request an IDR keyframe. Discard dependent pictures until a verified IDR arrives with valid decoder headers (SPS/PPS). Count the event and set a recovery deadline. Verify with a decoder under induced sender stalls. See the [WFD frame-skipping rules](https://raw.githubusercontent.com/wiki/albfan/miraclecast/files/Wi-Fi_Display_Technical_Specification_v2.1_0.pdf#page=58).

### P1. Stabilize timing before reducing latency

The live sender assigns video presentation time from the pump clock plus 80 ms. This carries scheduling jitter into playback. Map valid source timestamps onto one session clock, preserve real gaps and re-anchor on discontinuity. Measure post-encode queue age using `ready_at`. Keep 80 ms as the initial comparison point.

For steady motion, expect about 1,500 ticks at 60 fps or 3,000 at 30 fps on the 90 kHz clock. Advance audio by its sample count. The current 900 ticks fit 480 samples at 48 kHz. A 1,024-sample AAC frame needs 1,920 ticks. Keep the program clock reference (PCR) flowing at least every 100 ms while skipping video.

### P1. Spread large frames without delaying audio

A prior Mirror run produced a 177,565-byte first frame. If sent in the default 3.5 ms keyframe window, that implies about **406 Mb/s** of payload during the burst. Actual Wi-Fi throughput remains unmeasured.

Replace fixed 3.5 ms and 0.8 ms windows with a budget based on frame size and available time. Interleave audio and bound queue age. Log actual send duration and failed retries. Adaptive mode tries to cut bitrate by 20% after three TV keyframe requests (M13) in five seconds. Check for local drops and sender backlog first.

Use the same buffer policy at startup and on live changes. Startup caps the buffer at 900 kbit and live updates set a 1,200 kbit minimum. With [VA variable bitrate](https://gstreamer.freedesktop.org/documentation/va/vah264enc.html#vah264enc:target-percentage) at 75%, a 16 Mb/s target implies a nominal maximum near 21.3 Mb/s. Measure actual peaks.

*Code. encoder.rs — build_encoder_tail, set_bitrate_kbps and worker. engine.rs — RTP pump and M13 handler. rtp.rs — send_ts_burst. mpegts.rs — maybe_emit_pcr.*

## 4. Recover cleanly and show the real state

### P0. Make one session own its workers and resources

**Starting.** Replace the 400 ms and 120 ms sleeps with a readiness check and timeout. [GStreamer state changes](https://gstreamer.freedesktop.org/documentation/gstreamer/gstelement.html#gst_element_set_state) can finish asynchronously. Watch the bus for errors and end of stream. Require negotiated caps, a decodable keyframe and a successful send before showing “Streaming”. Log each milestone separately.

**Running.** A worker can exit silently while the controller still reports “Streaming”. Distinguish a timeout from a closed channel. Notify one supervisor of worker exits, terminal socket errors, monitor loss and session closure.

| Failure or user action | Expected response |
|---|---|
| DMA-BUF negotiation fails, source still valid | Try raw upload once with the same authorized source. Show the actual memory path and reason for fallback. |
| Source or sender is gone | Leave “Streaming”. Reopen only when permission is still valid and the loss is transient. Obtain a fresh node if needed. Otherwise show a specific error and a reconnect action. |
| Stop, TV teardown or permission revoked | Cancel pending startup and retries. Join workers, close the session, unload the temporary audio sink and restore routing. Never restart capture automatically. |
| Pause, freeze or blank | Distinguish all three. Pause media on RTSP pause. On resume, restore the active state after a clean keyframe. Blank must mute audio and work even if capture stalls. |

### Make controls match the active cast

**P0. Keep Extend private.** The portal currently offers both monitor and virtual sources, then assumes the first result is virtual. Request only a virtual source and validate the [portal source type](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.ScreenCast.html) when available. If ambiguous, stop and offer Mirror as a separate user choice.

**P1. Fix session controls.** Mode changes currently edit configuration without swapping capture. Label them “Next connection” or reconnect explicitly. Hide inactive position and scale controls. Do not reapply the display layout midstream. Replace the 150 ms stop delay with an awaited shutdown and a session ID so an old task cannot clear a new one.

**P1. Keep a single owner.** The GUI tries the daemon first. Keep controls and status with the session owner. Show daemon errors. On a lost reply, check status before retrying. Fall back locally only if the request never reached the daemon. Disable Connect for discovery-only Chromecast entries.

*Code. engine.rs — start_cast, stop_cast and control loop. gst_dyn.rs — set_state. display.rs — start_portal_capture. audio.rs — AudioRouterHandle. GUI main.rs — start_connect and controls.*

## 5. Verify the fixes on the LG

**Proposed release checks.** Record the build and capture path, then measure the current Mirror baseline on the same laptop, network and TV. Use separate connections for each resolution and rate.

| Test | Procedure and pass condition |
|---|---|
| **Negotiation** | Replay the LG fixture and independently decode M4. Verify 1080p30 and 720p60. Test a valid bit-8 sink, disjoint profiles, malformed input and no common mode. Never select an invented combination. |
| **Motion** | Run three 60-second numbered animations at 1080p30 and 720p60 in both Mirror and Extend. Hold audio at LPCM and start at 16 Mb/s with adaptation off. After warm-up, show at least 95% distinct frames (57 fps at 60 or 28.5 at 30). No freeze may exceed 250 ms. |
| **Idle and return** | Hold still for 30 seconds, then move a window. Require visible motion within 250 ms, no reconnect while idle and no stale frames counted as fresh. Repeat after freeze, blank and pause. |
| **Demanding video** | Play the same ten-minute clip with motion, scene cuts and audio. Compare legibility, frame gaps and delay to the installed Mirror baseline. Aim for no visible corruption and no growing audio drift. |
| **Failures and cleanup** | Delay the sender, force an asynchronous startup failure, remove the source and revoke permission in separate tests. Require recovery or a clear error within five seconds. Revocation must end capture. Run five quick stop/start cycles with no orphan monitor, sink or worker. |
| **GUI and daemon** | Test daemon present, absent and restored mid-cast. Simulate a lost reply. Verify one owner, one active source and matching controls. Stop must reach the right session. |

### Decide from the measurements

Film a synchronized reference counter and the TV together at high frame rate. Compare median and 95th-percentile delay. Aim for no more than one extra frame of Mirror delay and a 99th-percentile sender gap within two frame periods during continuous motion. Log the first failure with its build, mode, session and timestamp.

Use the loopback benchmark in bench.rs for transport regression tests. It uses synthetic video and a different timing path. A pass cannot validate GNOME capture or the television. Update the README and performance study with the test conditions and results.

*Snapshot. SHA-256 prefixes for the daemon 57ad289121b5, GUI binary 3c193bb6a2a1, GUI source bb2932f49ed1, encoder.rs c2797da5b8c0, engine.rs 294815da9bb5 and wfd_params.rs 7037c0ce3889. The 13:37 cast predates the GUI change. Project root is /home/joan/projects/corpeti-cast.*
