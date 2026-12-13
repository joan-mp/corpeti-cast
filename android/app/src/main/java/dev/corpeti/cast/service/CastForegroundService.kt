package dev.corpeti.cast.service

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioPlaybackCaptureConfiguration
import android.media.AudioRecord
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaFormat
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.os.PowerManager
import android.os.Process
import android.util.Log
import android.view.Surface
import androidx.core.app.NotificationCompat
import androidx.core.content.ContextCompat
import dev.corpeti.cast.MainActivity
import dev.corpeti.cast.R
import dev.corpeti.cast.nativebridge.CorpetiNative
import dev.corpeti.cast.nativebridge.NegotiatedInfo
import dev.corpeti.cast.nativebridge.SessionStats
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import java.util.concurrent.atomic.AtomicBoolean

sealed interface CastUiState {
    data object Idle : CastUiState
    data class Connecting(val deviceName: String, val detail: String) : CastUiState
    data class Streaming(
        val deviceName: String,
        val targetIp: String,
        val resolutionLabel: String,
        val codecLabel: String,
        val playoutMs: Int,
        val audioActive: Boolean,
        val stats: SessionStats?,
    ) : CastUiState

    data class Error(val message: String) : CastUiState
}

/**
 * Foreground service owning the Android `MediaProjection` -> zero-copy `VirtualDisplay` ->
 * hardware `MediaCodec` -> Rust WFD/MPEG-TS/RTP pacer pipeline + optional `AudioPlaybackCapture`.
 */
class CastForegroundService : Service() {

    companion object {
        private const val TAG = "CastService"
        private const val CHANNEL_ID = "corpeti_cast_session"
        private const val NOTIF_ID = 1042

        const val ACTION_START = "dev.corpeti.cast.ACTION_START"
        const val ACTION_STOP = "dev.corpeti.cast.ACTION_STOP"

        const val EXTRA_RESULT_CODE = "result_code"
        const val EXTRA_RESULT_DATA = "result_data"
        const val EXTRA_TARGET_IP = "target_ip"
        const val EXTRA_MICE_PORT = "mice_port"
        const val EXTRA_DEVICE_NAME = "device_name"
        const val EXTRA_WIDTH = "width"
        const val EXTRA_HEIGHT = "height"
        const val EXTRA_FPS = "fps"
        const val EXTRA_HEVC = "hevc"
        const val EXTRA_BITRATE_MBPS = "bitrate_mbps"
        const val EXTRA_PLAYOUT_MS = "playout_ms"
        const val EXTRA_SINK_LATENCY = "sink_latency"
        const val EXTRA_INCLUDE_AUDIO = "include_audio"
        const val EXTRA_AUDIO_AAC = "audio_aac"

        private val _state = MutableStateFlow<CastUiState>(CastUiState.Idle)
        val state: StateFlow<CastUiState> = _state.asStateFlow()

        fun clearError() {
            if (_state.value is CastUiState.Error) {
                _state.value = CastUiState.Idle
            }
        }
    }

    private val running = AtomicBoolean(false)
    private var nativeHandle: Long = 0L
    private var mediaProjection: MediaProjection? = null
    private var virtualDisplay: VirtualDisplay? = null
    private var mediaCodec: MediaCodec? = null
    private var audioCodec: MediaCodec? = null
    private var inputSurface: Surface? = null
    private var audioRecord: AudioRecord? = null
    private var wifiLock: WifiManager.WifiLock? = null
    private var wakeLock: PowerManager.WakeLock? = null

    private var workerThread: Thread? = null
    private var audioThread: Thread? = null
    private var statsThread: Thread? = null

    private val mainHandler = Handler(Looper.getMainLooper())

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        ensureNotificationChannel()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_STOP -> {
                // Run synchronous RTSP M8 + MS-MICE teardown off the main thread BEFORE stopSelf()
                // so the TV cleanly reopens port 7250 for immediate reconnections!
                Thread({
                    stopCasting(resetToIdle = true, waitForTeardown = true)
                    mainHandler.post { stopSelf() }
                }, "corpeti-stop").start()
                return START_NOT_STICKY
            }

            ACTION_START -> {
                val resultCode = intent.getIntExtra(EXTRA_RESULT_CODE, 0)
                val resultData: Intent? = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    intent.getParcelableExtra(EXTRA_RESULT_DATA, Intent::class.java)
                } else {
                    @Suppress("DEPRECATION")
                    intent.getParcelableExtra(EXTRA_RESULT_DATA)
                }
                val targetIp = intent.getStringExtra(EXTRA_TARGET_IP).orEmpty()
                val micePort = intent.getIntExtra(EXTRA_MICE_PORT, 7250)
                val deviceName = intent.getStringExtra(EXTRA_DEVICE_NAME).orEmpty().ifBlank { targetIp }
                val reqWidth = intent.getIntExtra(EXTRA_WIDTH, 1920)
                val reqHeight = intent.getIntExtra(EXTRA_HEIGHT, 1080)
                val reqFps = intent.getIntExtra(EXTRA_FPS, 60)
                val useHevc = intent.getBooleanExtra(EXTRA_HEVC, false)
                val bitrateMbps = intent.getIntExtra(EXTRA_BITRATE_MBPS, 6)
                val playoutMs = intent.getIntExtra(EXTRA_PLAYOUT_MS, 100)
                val sinkLatency = intent.getStringExtra(EXTRA_SINK_LATENCY) ?: "normal"
                val includeAudio = intent.getBooleanExtra(EXTRA_INCLUDE_AUDIO, true)
                val audioAac = intent.getBooleanExtra(EXTRA_AUDIO_AAC, false)

                if (resultData == null || targetIp.isBlank()) {
                    _state.value = CastUiState.Error("Missing screen capture permission or TV IP.")
                    stopSelf()
                    return START_NOT_STICKY
                }

                // Android 14+ requires startForeground(MEDIA_PROJECTION) BEFORE getMediaProjection().
                val notif = buildNotification("Connecting to $deviceName…")
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    startForeground(NOTIF_ID, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION)
                } else {
                    startForeground(NOTIF_ID, notif)
                }

                stopCasting(resetToIdle = false, waitForTeardown = true)
                acquireRadioLocks()
                startCasting(
                    resultCode = resultCode,
                    resultData = resultData,
                    targetIp = targetIp,
                    micePort = micePort,
                    deviceName = deviceName,
                    reqWidth = reqWidth,
                    reqHeight = reqHeight,
                    reqFps = reqFps,
                    useHevc = useHevc,
                    bitrateMbps = bitrateMbps,
                    playoutMs = playoutMs,
                    sinkLatency = sinkLatency,
                    includeAudio = includeAudio,
                    preferAac = audioAac,
                )
            }
        }
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        stopCasting(resetToIdle = false)
        super.onDestroy()
    }

    private fun startCasting(
        resultCode: Int,
        resultData: Intent,
        targetIp: String,
        micePort: Int,
        deviceName: String,
        reqWidth: Int,
        reqHeight: Int,
        reqFps: Int,
        useHevc: Boolean,
        bitrateMbps: Int,
        playoutMs: Int,
        sinkLatency: String,
        includeAudio: Boolean,
        preferAac: Boolean,
    ) {
        running.set(true)
        _state.value = CastUiState.Connecting(deviceName, "Negotiating Miracast (WFD)…")

        val projMgr = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
        val projection = runCatching { projMgr.getMediaProjection(resultCode, resultData) }.getOrNull()
        if (projection == null) {
            failAndStop("Could not obtain Android MediaProjection session.")
            return
        }
        mediaProjection = projection
        projection.registerCallback(
            object : MediaProjection.Callback() {
                override fun onStop() {
                    if (running.get()) {
                        Log.i(TAG, "MediaProjection revoked by system")
                        Thread({
                            stopCasting(resetToIdle = true, waitForTeardown = true)
                            mainHandler.post { stopSelf() }
                        }, "corpeti-mp-stop").start()
                    }
                }
            },
            mainHandler
        )

        val hasAudioPerm = ContextCompat.checkSelfPermission(
            this,
            Manifest.permission.RECORD_AUDIO
        ) == PackageManager.PERMISSION_GRANTED
        val wantAudio = includeAudio && hasAudioPerm

        workerThread = Thread({
            Process.setThreadPriority(Process.THREAD_PRIORITY_DISPLAY)
            try {
                val friendlyName = "${Build.MANUFACTURER.replaceFirstChar { it.uppercase() }} ${Build.MODEL}".trim()
                val handle = CorpetiNative.nativeStartSession(
                    targetIp = targetIp,
                    micePort = micePort,
                    deviceName = friendlyName,
                    width = reqWidth,
                    height = reqHeight,
                    fps = reqFps,
                    videoHevc = useHevc,
                    bitrateKbps = bitrateMbps * 1000,
                    playoutDelayMs = playoutMs,
                    sinkLatencyMode = sinkLatency,
                    audioEnabled = wantAudio,
                    audioAac = preferAac,
                )
                if (handle == 0L || !running.get()) {
                    val err = CorpetiNative.nativeGetLastError().ifBlank { "Connection to $deviceName failed" }
                    if (running.get()) failAndStop(err)
                    return@Thread
                }
                nativeHandle = handle
                val neg = CorpetiNative.getNegotiated(handle)
                Log.i(TAG, "Negotiated WFD: ${neg.width}x${neg.height}@${neg.fps}Hz audio=${neg.audioCodec} rtp=${neg.sinkRtpAddr}")

                val (codec, surface) = configureHardwareEncoder(
                    width = neg.width,
                    height = neg.height,
                    fps = neg.fps,
                    useHevc = useHevc,
                    bitrateBps = bitrateMbps * 1_000_000,
                )
                mediaCodec = codec
                inputSurface = surface

                val dpi = resources.displayMetrics.densityDpi
                virtualDisplay = projection.createVirtualDisplay(
                    "CorpetiCast",
                    neg.width,
                    neg.height,
                    dpi,
                    DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                    surface,
                    null,
                    mainHandler,
                )

                val audioStarted = if (wantAudio && neg.audioCodec != "none") {
                    startAudioCapture(projection, handle, useAac = neg.audioCodec == "aac")
                } else {
                    false
                }

                val resLabel = "${neg.width}×${neg.height} @ ${neg.fps} Hz"
                val codecLabel = if (useHevc) "H.265" else "H.264"
                updateNotification("Casting to $deviceName · $resLabel")
                _state.value = CastUiState.Streaming(
                    deviceName = deviceName,
                    targetIp = targetIp,
                    resolutionLabel = resLabel,
                    codecLabel = codecLabel,
                    playoutMs = playoutMs,
                    audioActive = audioStarted,
                    stats = null,
                )

                startStatsPoller(handle, deviceName, targetIp, resLabel, codecLabel, playoutMs, audioStarted)
                drainEncoderLoop(codec, handle)
            } catch (t: Throwable) {
                Log.e(TAG, "Cast pipeline failed", t)
                if (running.get()) {
                    failAndStop(t.message ?: "Hardware encoder or network error")
                }
            }
        }, "corpeti-video-enc").apply { start() }
    }

    private fun configureHardwareEncoder(
        width: Int,
        height: Int,
        fps: Int,
        useHevc: Boolean,
        bitrateBps: Int,
    ): Pair<MediaCodec, Surface> {
        val mime = if (useHevc) MediaFormat.MIMETYPE_VIDEO_HEVC else MediaFormat.MIMETYPE_VIDEO_AVC
        val codec = MediaCodec.createEncoderByType(mime)
        val caps = runCatching { codec.codecInfo.getCapabilitiesForType(mime) }.getOrNull()
        val encCaps = caps?.encoderCapabilities

        fun buildFormat(tier: Int): MediaFormat {
            return MediaFormat.createVideoFormat(mime, width, height).apply {
                setInteger(
                    MediaFormat.KEY_COLOR_FORMAT,
                    MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface
                )
                setInteger(MediaFormat.KEY_BIT_RATE, bitrateBps)
                setInteger(MediaFormat.KEY_FRAME_RATE, fps)
                setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 2)
                // 33.3 ms (30 Hz) keepalive avoids double-firing 70-76 fps on 120 Hz Pixel displays
                // while still keeping static UI responsive (CBR + QP floor already cap burst spikes).
                setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 33_333L)
                // Strictly enforce CBR whenever the encoder advertises support (tiers 0 and 1).
                if (tier <= 1) {
                    val cbrMode = when {
                        Build.VERSION.SDK_INT >= Build.VERSION_CODES.S &&
                            encCaps?.isBitrateModeSupported(MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR_FD) == true ->
                            MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR_FD
                        encCaps == null ||
                            encCaps.isBitrateModeSupported(MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR) ->
                            MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR
                        else -> null
                    }
                    if (cbrMode != null) {
                        setInteger(MediaFormat.KEY_BITRATE_MODE, cbrMode)
                    }
                    setInteger(MediaFormat.KEY_MAX_B_FRAMES, 0)
                    setInteger(MediaFormat.KEY_PRIORITY, 0)
                    // Android 12+ QP floor prevents Pixel/Exynos encoders from dropping QP to ~10
                    // on calm scenes and emitting 400-500 KB frames on sudden motion/cuts!
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                        setInteger(MediaFormat.KEY_VIDEO_QP_I_MIN, 22)
                        setInteger(MediaFormat.KEY_VIDEO_QP_P_MIN, 22)
                        setInteger(MediaFormat.KEY_VIDEO_QP_I_MAX, 42)
                        setInteger(MediaFormat.KEY_VIDEO_QP_P_MAX, 44)
                    }
                }
                if (tier == 0) {
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
                        setInteger(MediaFormat.KEY_LOW_LATENCY, 1)
                    }
                    setInteger(MediaFormat.KEY_OPERATING_RATE, fps)
                    if (!useHevc) {
                        // Constrained Baseline eliminates High-profile CABAC/8x8/MMCO quirks
                        // that can trigger repeated M13 IDR resets on LG webOS decoders.
                        setInteger(
                            MediaFormat.KEY_PROFILE,
                            MediaCodecInfo.CodecProfileLevel.AVCProfileConstrainedBaseline
                        )
                        setInteger(
                            MediaFormat.KEY_LEVEL,
                            MediaCodecInfo.CodecProfileLevel.AVCLevel42
                        )
                    }
                }
            }
        }

        // Tiered configure: never throw away CBR + QP bounds just because a vendor dislikes
        // KEY_LOW_LATENCY or explicit High/4.2 profile!
        var configuredTier = -1
        var lastErr: Exception? = null
        for (tier in 0..2) {
            try {
                if (tier > 0) codec.reset()
                codec.configure(buildFormat(tier), null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                configuredTier = tier
                break
            } catch (e: Exception) {
                Log.w(TAG, "Encoder ${codec.name} rejected tier $tier (${e.message})")
                lastErr = e
            }
        }
        if (configuredTier < 0) {
            codec.release()
            throw lastErr ?: IllegalStateException("Failed to configure $mime encoder")
        }
        Log.i(TAG, "Configured ${codec.name} at tier=$configuredTier bitrate=${bitrateBps / 1_000_000}Mbps ${width}x${height}@${fps}Hz")
        val surface = codec.createInputSurface()
        codec.start()
        return codec to surface
    }

    private fun drainEncoderLoop(codec: MediaCodec, handle: Long) {
        val bufferInfo = MediaCodec.BufferInfo()
        val syncFrameBundle = Bundle().apply {
            putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0)
        }

        while (running.get()) {
            when (CorpetiNative.nativePollEvent(handle)) {
                CorpetiNative.EVENT_IDR_REQUESTED -> {
                    Log.i(TAG, "TV requested M13 IDR -> requesting immediate MediaCodec sync frame")
                    runCatching { codec.setParameters(syncFrameBundle) }
                }

                CorpetiNative.EVENT_TEARDOWN -> {
                    Log.i(TAG, "TV closed Miracast session")
                    stopCasting(resetToIdle = true)
                    stopSelf()
                    return
                }
            }

            val outIdx = codec.dequeueOutputBuffer(bufferInfo, 8_000L)
            if (outIdx >= 0) {
                try {
                    val outBuf = codec.getOutputBuffer(outIdx)
                    if (outBuf != null && bufferInfo.size > 0) {
                        val isConfig = (bufferInfo.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0
                        val isKey = (bufferInfo.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0
                        val ok = if (outBuf.isDirect) {
                            CorpetiNative.nativePushVideoDirect(
                                handle = handle,
                                buffer = outBuf,
                                offset = bufferInfo.offset,
                                length = bufferInfo.size,
                                ptsUs = bufferInfo.presentationTimeUs,
                                isKeyframe = isKey,
                                isCodecConfig = isConfig,
                            )
                        } else {
                            outBuf.position(bufferInfo.offset)
                            outBuf.limit(bufferInfo.offset + bufferInfo.size)
                            val tmp = ByteArray(bufferInfo.size)
                            outBuf.get(tmp)
                            CorpetiNative.nativePushVideoBytes(
                                handle = handle,
                                data = tmp,
                                length = tmp.size,
                                ptsUs = bufferInfo.presentationTimeUs,
                                isKeyframe = isKey,
                                isCodecConfig = isConfig,
                            )
                        }
                        if (!ok) {
                            Log.w(TAG, "Rust video pump closed")
                            break
                        }
                    }
                } finally {
                    codec.releaseOutputBuffer(outIdx, false)
                }
            }
        }
    }

    private fun startAudioCapture(
        projection: MediaProjection,
        handle: Long,
        useAac: Boolean,
    ): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) return false
        return runCatching {
            val captureConfig = AudioPlaybackCaptureConfiguration.Builder(projection)
                .addMatchingUsage(AudioAttributes.USAGE_MEDIA)
                .addMatchingUsage(AudioAttributes.USAGE_GAME)
                .addMatchingUsage(AudioAttributes.USAGE_UNKNOWN)
                .build()

            val format = AudioFormat.Builder()
                .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                .setSampleRate(48_000)
                .setChannelMask(AudioFormat.CHANNEL_IN_STEREO)
                .build()

            val minBuf = AudioRecord.getMinBufferSize(
                48_000,
                AudioFormat.CHANNEL_IN_STEREO,
                AudioFormat.ENCODING_PCM_16BIT,
            ).coerceAtLeast(1920 * 4)

            // Large internal ring buffer (>= 64 KB ~ 340 ms) prevents AudioFlinger capture overruns
            // with zero added latency since we drain every 20 ms immediately.
            val ringBytes = (minBuf * 8).coerceAtLeast(65_536)

            @Suppress("MissingPermission")
            val record = AudioRecord.Builder()
                .setAudioFormat(format)
                .setBufferSizeInBytes(ringBytes)
                .setAudioPlaybackCaptureConfig(captureConfig)
                .build()

            if (record.state != AudioRecord.STATE_INITIALIZED) {
                record.release()
                return false
            }

            audioRecord = record
            record.startRecording()

            if (useAac) {
                val aacFormat = MediaFormat.createAudioFormat(
                    MediaFormat.MIMETYPE_AUDIO_AAC,
                    48_000,
                    2,
                ).apply {
                    setInteger(MediaFormat.KEY_AAC_PROFILE, MediaCodecInfo.CodecProfileLevel.AACObjectLC)
                    setInteger(MediaFormat.KEY_BIT_RATE, 192_000)
                    setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, 16_384)
                }
                val aacEnc = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_AUDIO_AAC)
                aacEnc.configure(aacFormat, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                aacEnc.start()
                audioCodec = aacEnc

                audioThread = Thread({
                    Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO)
                    // 1024 stereo 16-bit samples = 4096 bytes = 1 exact AAC-LC frame (21.33 ms)!
                    val pcmBuf = java.nio.ByteBuffer.allocateDirect(4096)
                    val aacScratch = java.nio.ByteBuffer.allocateDirect(8192)
                    val outInfo = MediaCodec.BufferInfo()
                    var ptsUs = 0L
                    try {
                        while (running.get()) {
                            pcmBuf.clear()
                            val read = record.read(pcmBuf, 4096, AudioRecord.READ_BLOCKING)
                            if (read <= 0) {
                                if (read < 0) break
                                continue
                            }
                            val inIdx = aacEnc.dequeueInputBuffer(10_000L)
                            if (inIdx >= 0) {
                                val inBuf = aacEnc.getInputBuffer(inIdx)
                                if (inBuf != null) {
                                    inBuf.clear()
                                    pcmBuf.position(0)
                                    pcmBuf.limit(read.coerceAtMost(inBuf.remaining()))
                                    inBuf.put(pcmBuf)
                                    aacEnc.queueInputBuffer(inIdx, 0, pcmBuf.limit(), ptsUs, 0)
                                    ptsUs += (pcmBuf.limit().toLong() * 1_000_000L) / (48_000L * 4L)
                                }
                            }
                            while (running.get()) {
                                val outIdx = aacEnc.dequeueOutputBuffer(outInfo, 0L)
                                if (outIdx < 0) break
                                try {
                                    val isCfg = (outInfo.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0
                                    val outBuf = aacEnc.getOutputBuffer(outIdx)
                                    if (!isCfg && outBuf != null && outInfo.size > 0) {
                                        val ok = if (outBuf.isDirect) {
                                            CorpetiNative.nativePushAudioAac(handle, outBuf, outInfo.offset, outInfo.size)
                                        } else if (outInfo.size <= aacScratch.capacity()) {
                                            outBuf.position(outInfo.offset)
                                            outBuf.limit(outInfo.offset + outInfo.size)
                                            aacScratch.clear()
                                            aacScratch.put(outBuf)
                                            CorpetiNative.nativePushAudioAac(handle, aacScratch, 0, outInfo.size)
                                        } else {
                                            true
                                        }
                                        if (!ok) return@Thread
                                    }
                                } finally {
                                    aacEnc.releaseOutputBuffer(outIdx, false)
                                }
                            }
                        }
                    } catch (e: IllegalStateException) {
                        if (running.get()) Log.w(TAG, "AAC encoder stopped: ${e.message}")
                    }
                }, "corpeti-audio-aac").apply { start() }
            } else {
                audioThread = Thread({
                    Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO)
                    val pcmBuf = java.nio.ByteBuffer.allocateDirect(3840) // 20 ms zero-copy DirectByteBuffer
                    while (running.get()) {
                        pcmBuf.clear()
                        val read = record.read(pcmBuf, 3840, AudioRecord.READ_BLOCKING)
                        if (read > 0) {
                            if (!CorpetiNative.nativePushAudioDirect(handle, pcmBuf, 0, read)) {
                                break
                            }
                        } else if (read < 0) {
                            break
                        }
                    }
                }, "corpeti-audio-lpcm").apply { start() }
            }
            true
        }.getOrElse {
            Log.w(TAG, "AudioPlaybackCapture unavailable: ${it.message}")
            false
        }
    }

    private fun startStatsPoller(
        handle: Long,
        deviceName: String,
        targetIp: String,
        resLabel: String,
        codecLabel: String,
        playoutMs: Int,
        audioActive: Boolean,
    ) {
        statsThread = Thread({
            while (running.get()) {
                try {
                    Thread.sleep(1000L)
                } catch (_: InterruptedException) {
                    break
                }
                if (!running.get() || nativeHandle != handle) break
                val st = CorpetiNative.getStats(handle)
                if (!st.active) {
                    if (st.error != null) {
                        failAndStop(st.error)
                    } else {
                        stopCasting(resetToIdle = true)
                        stopSelf()
                    }
                    break
                }
                _state.value = CastUiState.Streaming(
                    deviceName = deviceName,
                    targetIp = targetIp,
                    resolutionLabel = resLabel,
                    codecLabel = codecLabel,
                    playoutMs = playoutMs,
                    audioActive = audioActive,
                    stats = st,
                )
            }
        }, "corpeti-stats").apply { start() }
    }

    private fun failAndStop(message: String) {
        Log.e(TAG, "Cast failed: $message")
        stopCasting(resetToIdle = false)
        _state.value = CastUiState.Error(message)
        stopSelf()
    }

    @Synchronized
    private fun stopCasting(resetToIdle: Boolean, waitForTeardown: Boolean = false) {
        running.set(false)
        val cur = Thread.currentThread()

        val st = statsThread
        statsThread = null
        st?.interrupt()

        // Stop capture/encoders first and join producer threads BEFORE freeing the Rust handle
        // so no thread can dereference `nativeHandle` during teardown, while keeping Wi-Fi/Wake
        // locks held until RTSP M5->M8 + MS-MICE STOP_PROJECTION complete cleanly!
        runCatching { audioRecord?.stop() }
        runCatching { mediaCodec?.stop() }
        runCatching { virtualDisplay?.release() }
        virtualDisplay = null

        val at = audioThread
        audioThread = null
        if (at != null && at != cur) runCatching { at.join(400) }

        val wt = workerThread
        workerThread = null
        if (wt != null && wt != cur) runCatching { wt.join(400) }

        if (st != null && st != cur) runCatching { st.join(300) }

        val h = nativeHandle
        nativeHandle = 0L
        if (h != 0L) {
            if (waitForTeardown) {
                runCatching { CorpetiNative.nativeStopSession(h) }
            } else {
                Thread({
                    runCatching { CorpetiNative.nativeStopSession(h) }
                }, "corpeti-teardown").start()
            }
        }

        runCatching { audioRecord?.release() }
        audioRecord = null

        runCatching { audioCodec?.stop() }
        runCatching { audioCodec?.release() }
        audioCodec = null

        runCatching { mediaCodec?.release() }
        mediaCodec = null

        runCatching { inputSurface?.release() }
        inputSurface = null

        runCatching { mediaProjection?.stop() }
        mediaProjection = null

        releaseRadioLocks()

        if (resetToIdle) {
            _state.value = CastUiState.Idle
        }
    }

    private fun acquireRadioLocks() {
        runCatching {
            val wm = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
            val mode = WifiManager.WIFI_MODE_FULL_LOW_LATENCY
            wifiLock = wm.createWifiLock(mode, "CorpetiCast:LowLatencyWifi").apply {
                setReferenceCounted(false)
                acquire()
            }
        }
        runCatching {
            val pm = applicationContext.getSystemService(Context.POWER_SERVICE) as PowerManager
            wakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "CorpetiCast:StreamingWake").apply {
                setReferenceCounted(false)
                acquire(4 * 60 * 60 * 1000L) // 4h safety timeout
            }
        }
    }

    private fun releaseRadioLocks() {
        runCatching { wifiLock?.takeIf { it.isHeld }?.release() }
        wifiLock = null
        runCatching { wakeLock?.takeIf { it.isHeld }?.release() }
        wakeLock = null
    }

    private fun ensureNotificationChannel() {
        val nm = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        val channel = NotificationChannel(
            CHANNEL_ID,
            "Screen Casting",
            NotificationManager.IMPORTANCE_LOW,
        ).apply {
            description = "Active Miracast wireless display session"
            setShowBadge(false)
        }
        nm.createNotificationChannel(channel)
    }

    private fun buildNotification(text: String): Notification {
        val openIntent = PendingIntent.getActivity(
            this,
            0,
            Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        val stopIntent = PendingIntent.getService(
            this,
            1,
            Intent(this, CastForegroundService::class.java).setAction(ACTION_STOP),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        return NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(R.drawable.ic_corpeti_cast)
            .setContentTitle("Corpeti Cast")
            .setContentText(text)
            .setOngoing(true)
            .setContentIntent(openIntent)
            .addAction(0, "Disconnect", stopIntent)
            .build()
    }

    private fun updateNotification(text: String) {
        val nm = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        nm.notify(NOTIF_ID, buildNotification(text))
    }
}
