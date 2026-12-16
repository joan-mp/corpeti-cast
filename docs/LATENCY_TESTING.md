# Latency testing on a real TV

The laptop side of a cast is measured on every one-second log line:

```
journalctl --user -u corpeti-castd -f | grep -o 'fps=[0-9.]*\|cap->send=[^ ]*'
```

`cap->send=avg/max` runs from the moment PipeWire hands over a captured frame to
the moment its last RTP packet is sent (scale, encode, mux, pacing). On a Radeon
880M it is about 9–10 ms in Extend and 12 ms in Mirror (two GPU scaling passes
from the 2560×1600 panel). It does not include the compositor's own time from
drawing a frame to handing it to PipeWire (up to one 60 Hz frame on the Extend
virtual monitor). Everything else in a glass-to-glass number is Wi-Fi and the
TV: its network buffer, the PTS lead below, decoding and picture processing.

## What changed on `perf/latency-60ms`

| Change | Saves | Default |
|---|---|---|
| Video PES packets carry their real length. GStreamer `tsdemux` (verified by a test) then hands each frame to the decoder when its last packet arrives instead of when the next frame starts. Whether the LG's demuxer behaves the same is what row 6 tests. Frames over 64 KB (every IDR, about 2.5% of frames at 18 Mbps) stay unbounded | one frame interval if the TV behaves like `tsdemux`: 16.7 ms at 60 fps, more on an idle desktop | on (`CORPETI_PES_UNBOUNDED=1` reverts) |
| Frames are rate-limited on arrival instead of by `videorate`, which held each frame until the next one arrived. PTS spacing is snapped to whole frame periods, so the TV still sees a regular 60 fps grid (Mirror with motion: 7/671 gaps off-grid, `videorate` 9/660) | ~6 ms Mirror, up to 17 ms Extend | on (`CORPETI_VIDEORATE=1` reverts the limiter) |
| The Extend virtual monitor runs at the primary panel's refresh rate (180 Hz here) instead of the stream's 60 Hz, so app redraws and compositor paints on it wait ~5.5 ms instead of ~16.7 ms. The stream stays 60 fps | LG TV, Extend: 120–130 → 85–100 ms | on (`CORPETI_VIRTUAL_HZ=60` reverts) |
| The PTS mapper no longer lets a slow anchor frame (e.g. the first IDR) keep every later frame up to 20 ms ahead of the configured lead | 0–20 ms, varies per session | on |

## A/B experiments (one variable at a time)

Set a variable, restart the daemon (not casting), cast, measure, then unset it:

```bash
systemctl --user set-environment VAR=value
systemctl --user restart corpeti-castd
# ...cast and measure...
systemctl --user unset-environment VAR
systemctl --user restart corpeti-castd
```

Measure the same way every time, e.g. photograph a millisecond stopwatch shown
on both screens (Mirror), or film the laptop and TV together while dragging a
window (Extend). Take at least 5 readings per row.

| # | Variable | What it tells us |
|---|---|---|
| 0 | none | new baseline (compare with the old 90–110 ms Mirror / 120–140 ms Extend) |
| 1 | `CORPETI_PLAYOUT_MS=10` | does the TV honour PTS? (LG GX: no gain in Mirror, Extend got 70 ms *worse*; keep 20) |
| 2 | `CORPETI_PLAYOUT_MS=60` | if this adds ~40 ms over row 1, the TV presents at PTS and `=6` is worth a try; if nothing changes, the TV ignores PTS and the lead does not matter |
| 3 | `CORPETI_AUDIO=off` | video-only stream (no sound on the TV). If much faster, the TV delays video to match its own audio output |
| 4 | `CORPETI_AUDIO_LEAD_MS=20` | audio PTS lead equal to the video lead (default 50 ms). Listen for crackles |
| 5 | `CORPETI_VIRTUAL_HZ=60` | Extend only: old 60 Hz virtual monitor (now defaults to the primary panel's rate) |
| 6 | `CORPETI_PES_UNBOUNDED=1` | old PES layout; should be ~17 ms slower if the TV's demuxer behaves like `tsdemux` |
| 7 | `CORPETI_VIDEORATE=1` | old `videorate` path. Use it if row 0 stutters or judders, to see whether the limiter is the cause |

## Results on an LG OLED65GX6LA (stopwatch photos, ±10 ms)

| Build / settings | Mirror | Extend |
|---|---|---|
| before this branch | 90–110 | 120–140 |
| branch, 60 Hz virtual monitor | 70–80 | 120–130 |
| branch defaults (virtual monitor at 180 Hz) | 75–90 | 85–100 |
| + `CORPETI_PLAYOUT_MS=10` | 80–90 | 160–190 |
| + `CORPETI_AUDIO=off` (playout 20) | 80–100 | 80–100 |
| + `CORPETI_AUDIO_LEAD_MS=20` | 75–85 | 90–100 |

Budget at the defaults: ~10–12 ms capture→send, up to ~5 ms compositor, 20 ms
PTS lead, ~2 ms Wi-Fi one way (3.5 ms ping RTT), which leaves ~45–55 ms
of decoding and picture processing inside the TV. Lowering the PTS lead or
dropping audio did not help on this TV.

## TV settings worth trying

These are outside the caster's control. Some may not exist on the Screen Share input:

- Picture mode: **Game** (or Game Optimizer / Instant Game Response, if offered for this input).
- TruMotion, noise reduction, and other motion/picture processing: off.
- Wired Ethernet for the TV, or the laptop on 5 GHz close to the router: MS-MICE streams travel through the router.

## Android

Every fifth second the cast service logs a Stats line:

```
adb logcat -s CastService | grep -o 'enc=[^ ]*'
```

`enc=avg/max` runs from a frame's presentation time (the EGL pacer's tick) to
its encoded buffer leaving MediaCodec. It leaves out SurfaceFlinger's
composition of the virtual display and RTP pacing (`pace=`).

The encoder runs at the highest frame rate it reports for the stream's size
(`KEY_OPERATING_RATE`), and vendor low-latency keys it declares are switched
on. Results with 1080p60 to the LG OLED65GX6LA:

| Device | Encoder | Before | After |
|---|---|---|---|
| AYN Odin 2 Portal (Snapdragon 8 Gen 2) | `c2.qti.avc.encoder` | 22 ms avg, 32–44 max | 9.5 ms avg, 12–30 max |
| Pixel 10 Pro | `c2.google.avc.encoder` | not measured | 11.7 ms avg, 15–25 max |

On the Snapdragon, `vendor.qti-ext-enc-low-latency.enable` alone gave 22 → 13 ms
and an operating rate of 240 (its 1080p limit) 13 → 9.5 ms. Glass to glass in
Mirror was 90–100 ms afterwards (Linux: 75–90 ms). An operating rate of
`Short.MAX_VALUE` passes `configure()` and then fails once encoding starts.

Debug builds (`assembleDebug`, installed as "Corpeti Cast Dev" next to the
release app) log the encoder's vendor parameters and apply any
`debug.corpeti.fmt.<MediaFormat key>` system property to the encoder format,
so an experiment needs no rebuild:

```bash
adb shell setprop debug.corpeti.fmt.operating-rate 120   # then start a new cast
adb shell setprop debug.corpeti.fmt.operating-rate "' '" # blank: back to default
adb shell setprop debug.corpeti.nopacer 1                # bypass the EGL pacer
```
