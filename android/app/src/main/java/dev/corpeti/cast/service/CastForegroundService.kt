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
import java.util.concurrent.atomic.AtomicLong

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

        /** Vendor MediaFormat keys that turn on an encoder's own low-latency mode (value 1). */
        private val VENDOR_LOW_LATENCY_KEYS = setOf(
            "vendor.qti-ext-enc-low-latency.enable",
        )
        const val ACTION_STOP = "dev.corpeti.cast.ACTION_STOP"

        const val EXTRA_RESULT_CODE = "result_code"
        const val EXTRA_RESULT_DATA = "result_data"
        const val EXTRA_TARGET_IP = "target_ip"
        const val EXTRA_MICE_PORT = "mice_port"
        const val EXTRA_PROTOCOL = "protocol"
        const val EXTRA_DEVICE_NAME = "device_name"
        const val EXTRA_WIDTH = "width"
        const val EXTRA_HEIGHT = "height"
        const val EXTRA_FPS = "fps"
        const val EXTRA_HEVC = "hevc"
        const val EXTRA_COMPAT_ENCODER = "compat_encoder"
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
    @Volatile
    private var nativeHandle: Long = 0L
    private var mediaProjection: MediaProjection? = null
    private var virtualDisplay: VirtualDisplay? = null
    private var mediaCodec: MediaCodec? = null
    private var audioCodec: MediaCodec? = null
    private var inputSurface: Surface? = null
    private var eglPacer: EglSurfacePacer? = null
    private var audioRecord: AudioRecord? = null
    private var wifiLock: WifiManager.WifiLock? = null
    private var wakeLock: PowerManager.WakeLock? = null

    private var workerThread: Thread? = null
    private var audioThread: Thread? = null
    private var statsThread: Thread? = null

    // Encode latency: from the frame's presentation time (the EGL pacer's tick, or SurfaceFlinger's
    // timestamp without the pacer; both System.nanoTime) to the moment its encoded buffer is
    // dequeued. Android's counterpart of the Linux daemon's cap->send, minus RTP pacing.
    private val encLatSumUs = AtomicLong(0)
    private val encLatCount = AtomicLong(0)
    private val encLatMaxUs = AtomicLong(0)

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
                val protocol = intent.getStringExtra(EXTRA_PROTOCOL)
                    ?: if (micePort == 8009) "chromecast" else "miracast"
                val deviceName = intent.getStringExtra(EXTRA_DEVICE_NAME).orEmpty().ifBlank { targetIp }
                val reqWidth = intent.getIntExtra(EXTRA_WIDTH, 1920)
                val reqHeight = intent.getIntExtra(EXTRA_HEIGHT, 1080)
                val reqFps = intent.getIntExtra(EXTRA_FPS, 60)
                val useHevc = intent.getBooleanExtra(EXTRA_HEVC, false)
                val useCompatEncoder = intent.getBooleanExtra(EXTRA_COMPAT_ENCODER, false)
                val bitrateMbps = intent.getIntExtra(EXTRA_BITRATE_MBPS, 18)
                val playoutMs = intent.getIntExtra(EXTRA_PLAYOUT_MS, 20)
                val sinkLatency = intent.getStringExtra(EXTRA_SINK_LATENCY) ?: "low"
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
                    protocol = protocol,
                    deviceName = deviceName,
                    reqWidth = reqWidth,
                    reqHeight = reqHeight,
                    reqFps = reqFps,
                    useHevc = useHevc,
                    useCompatEncoder = useCompatEncoder,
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
        protocol: String,
        deviceName: String,
        reqWidth: Int,
        reqHeight: Int,
        reqFps: Int,
        useHevc: Boolean,
        useCompatEncoder: Boolean,
        bitrateMbps: Int,
        playoutMs: Int,
        sinkLatency: String,
        includeAudio: Boolean,
        preferAac: Boolean,
    ) {
        val isChromecast = protocol == "chromecast"
        running.set(true)
        _state.value = CastUiState.Connecting(
            deviceName,
            if (isChromecast) "Connecting to Chromecast…" else "Negotiating Miracast (WFD)…",
        )
        CorpetiCastTileService.requestUpdate(this)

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
                // OpenH264 (`c2.android.avc.encoder`) supports max 245,760 macroblocks/sec:
                // 30 fps at 1080p or 60 fps at 720p. Request matching WFD fps when compat mode is on.
                val effectiveReqFps = if (useCompatEncoder && !useHevc && reqWidth >= 1920 && reqFps > 30) {
                    30
                } else {
                    reqFps
                }
                // Cap Chromecast encoder peaks at 10 Mbps (matching Linux) so motion spikes stay
                // inside Chromecast Ultra's 20 ms playout window while Miracast gets full bitrate.
                val effectiveBitrateMbps = if (isChromecast) bitrateMbps.coerceAtMost(10) else bitrateMbps
                val handle = if (isChromecast) {
                    CorpetiNative.nativeStartChromecastSession(
                        targetIp = targetIp,
                        castPort = micePort,
                        width = reqWidth,
                        height = reqHeight,
                        fps = effectiveReqFps,
                        bitrateKbps = effectiveBitrateMbps * 1000,
                        playoutDelayMs = playoutMs,
                        audioEnabled = wantAudio,
                    )
                } else {
                    CorpetiNative.nativeStartSession(
                        targetIp = targetIp,
                        micePort = micePort,
                        deviceName = friendlyName,
                        width = reqWidth,
                        height = reqHeight,
                        fps = effectiveReqFps,
                        videoHevc = useHevc,
                        bitrateKbps = effectiveBitrateMbps * 1000,
                        playoutDelayMs = playoutMs,
                        sinkLatencyMode = sinkLatency,
                        audioEnabled = wantAudio,
                        audioAac = preferAac,
                    )
                }
                if (handle == 0L || !running.get()) {
                    val err = CorpetiNative.nativeGetLastError().ifBlank { "Connection to $deviceName failed" }
                    if (running.get()) failAndStop(err)
                    return@Thread
                }
                nativeHandle = handle
                val neg = CorpetiNative.getNegotiated(handle)
                val effectiveHevc = !isChromecast && useHevc
                Log.i(TAG, "Negotiated ${if (isChromecast) "Chromecast" else "WFD"}: ${neg.width}x${neg.height}@${neg.fps}Hz audio=${neg.audioCodec} rtp=${neg.sinkRtpAddr}")

                val (codec, surface) = configureHardwareEncoder(
                    width = neg.width,
                    height = neg.height,
                    fps = neg.fps,
                    useHevc = effectiveHevc,
                    useCompatEncoder = useCompatEncoder,
                    bitrateBps = effectiveBitrateMbps * 1_000_000,
                )
                mediaCodec = codec
                inputSurface = surface

                // Start AudioPlaybackCapture BEFORE EglSurfacePacer so MediaCodec never builds up
                // a startup backlog of encoded frames while AudioRecord initializes!
                val audioStarted = if (wantAudio && neg.audioCodec != "none") {
                    startAudioCapture(projection, handle, audioMode = neg.audioCodec)
                } else {
                    false
                }

                // Bridge VirtualDisplay (1-120 Hz LTPO) to MediaCodec via a zero-copy OpenGL ES 2.0
                // exact CFR pacer so TV decoders receive rock-solid 60/30 Hz cadence with zero 120 Hz
                // bursts or 100 ms stalls. Falls back seamlessly to direct Surface if EGL is unavailable.
                val vdSurface = if (debugProp("debug.corpeti.nopacer") == "1") {
                    Log.i(TAG, "Debug: EGL CFR pacer bypassed")
                    surface
                } else runCatching {
                    val pacer = EglSurfacePacer(surface, neg.width, neg.height, neg.fps)
                    val s = pacer.start()
                    eglPacer = pacer
                    s
                }.getOrElse { e ->
                    Log.w(TAG, "EGL CFR pacer unavailable (${e.message}), using direct Surface")
                    surface
                }

                val dpi = resources.displayMetrics.densityDpi
                virtualDisplay = projection.createVirtualDisplay(
                    "CorpetiCast",
                    neg.width,
                    neg.height,
                    dpi,
                    DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                    vdSurface,
                    null,
                    mainHandler,
                )

                val resLabel = "${neg.width}×${neg.height} @ ${neg.fps} Hz"
                val codecLabel = if (effectiveHevc) "H.265" else "H.264"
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
                CorpetiCastTileService.requestUpdate(this)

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
        useCompatEncoder: Boolean,
        bitrateBps: Int,
    ): Pair<MediaCodec, Surface> {
        val mime = if (useHevc) MediaFormat.MIMETYPE_VIDEO_HEVC else MediaFormat.MIMETYPE_VIDEO_AVC
        val codec = if (useCompatEncoder && !useHevc) {
            runCatching { MediaCodec.createByCodecName("c2.android.avc.encoder") }
                .getOrElse { MediaCodec.createEncoderByType(mime) }
        } else {
            MediaCodec.createEncoderByType(mime)
        }
        val caps = runCatching { codec.codecInfo.getCapabilitiesForType(mime) }.getOrNull()
        val encCaps = caps?.encoderCapabilities
        // Run the encoder at the highest frame rate it reports for this size, not just the stream's:
        // it clocks up and each frame leaves sooner (Snapdragon 8 Gen 2: 240 for 1080p, encode
        // 13 -> 9.5 ms). Only a reported value is safe: QTI accepts Short.MAX_VALUE in configure()
        // and then fails once encoding starts, where the tier fallback below cannot catch it.
        val operatingRate = runCatching {
            caps?.videoCapabilities?.getSupportedFrameRatesFor(width, height)?.upper?.toInt()
        }.getOrNull()?.coerceIn(fps, fps * 4) ?: fps
        // Vendor low-latency switches this encoder declares, besides the standard KEY_LOW_LATENCY.
        // Qualcomm's holds about one frame without it (Snapdragon 8 Gen 2: encode 22 -> 13 ms).
        val vendorLowLatency = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            runCatching { codec.supportedVendorParameters }.getOrDefault(emptyList())
                .filter { it in VENDOR_LOW_LATENCY_KEYS }
        } else {
            emptyList()
        }

        fun buildFormat(tier: Int): MediaFormat {
            return MediaFormat.createVideoFormat(mime, width, height).apply {
                setInteger(
                    MediaFormat.KEY_COLOR_FORMAT,
                    MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface
                )
                setInteger(MediaFormat.KEY_BIT_RATE, bitrateBps)
                setInteger(MediaFormat.KEY_FRAME_RATE, fps)
                setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 2)
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    setFloat(MediaFormat.KEY_MAX_FPS_TO_ENCODER, (fps + 2).toFloat())
                }
                // EglSurfacePacer drives MediaCodec at exact CFR (1/fps); keep a wide 200 ms
                // fallback repeat timer only in case EGL fallback to direct Surface occurs.
                setLong(MediaFormat.KEY_REPEAT_PREVIOUS_FRAME_AFTER, 200_000L)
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
                    setInteger(MediaFormat.KEY_OPERATING_RATE, operatingRate)
                    vendorLowLatency.forEach { setInteger(it, 1) }
                    if (!useHevc) {
                        // Match RTSP M4's negotiated H.264 High Profile L4.2 on hardware encoders
                        // (identical to Linux VA-API; CABAC + 8x8 gives ~25% sharper video at the
                        // same bitrate). Use Constrained Baseline for Compatible (OpenH264) mode.
                        setInteger(
                            MediaFormat.KEY_PROFILE,
                            if (useCompatEncoder) {
                                MediaCodecInfo.CodecProfileLevel.AVCProfileConstrainedBaseline
                            } else {
                                MediaCodecInfo.CodecProfileLevel.AVCProfileHigh
                            }
                        )
                        setInteger(
                            MediaFormat.KEY_LEVEL,
                            MediaCodecInfo.CodecProfileLevel.AVCLevel42
                        )
                    }
                }
                if (tier == 0) debugFormatOverrides().forEach { (key, value) ->
                    when {
                        value.contains('.') -> value.toFloatOrNull()?.let { setFloat(key, it) }
                        else -> value.toLongOrNull()?.let {
                            if (it in Int.MIN_VALUE..Int.MAX_VALUE) setInteger(key, it.toInt()) else setLong(key, it)
                        }
                    }
                    Log.i(TAG, "Debug encoder override: $key=$value")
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
        Log.i(TAG, "Configured ${codec.name} at tier=$configuredTier bitrate=${bitrateBps / 1_000_000}Mbps ${width}x${height}@${fps}Hz operatingRate=$operatingRate vendorLowLatency=$vendorLowLatency")
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            runCatching {
                codec.supportedVendorParameters.sorted().chunked(12).forEach { part ->
                    Log.i(TAG, "Encoder ${codec.name} vendor parameters: ${part.joinToString()}")
                }
            }
        }
        val surface = codec.createInputSurface()
        codec.start()
        return codec to surface
    }

    /**
     * Debug builds only: every `debug.corpeti.fmt.<MediaFormat key>` system property is applied to
     * the encoder format, so encoder experiments need `adb shell setprop` and a new cast instead
     * of a rebuild. Setting the property to a blank value (" ") turns it off again.
     */
    private fun debugProp(name: String): String? {
        if ((applicationInfo.flags and android.content.pm.ApplicationInfo.FLAG_DEBUGGABLE) == 0) return null
        return runCatching {
            Runtime.getRuntime().exec(arrayOf("getprop", name)).inputStream.bufferedReader().readText().trim()
        }.getOrNull()?.ifBlank { null }
    }

    private fun debugFormatOverrides(): List<Pair<String, String>> {
        if ((applicationInfo.flags and android.content.pm.ApplicationInfo.FLAG_DEBUGGABLE) == 0) return emptyList()
        val prefix = "debug.corpeti.fmt."
        val line = Regex("^\\[(.+?)\\]: \\[(.*)\\]$")
        return runCatching {
            Runtime.getRuntime().exec(arrayOf("getprop")).inputStream.bufferedReader().readLines()
                .mapNotNull { l ->
                    val (name, value) = line.find(l)?.destructured ?: return@mapNotNull null
                    if (name.startsWith(prefix) && value.isNotBlank()) name.removePrefix(prefix) to value.trim() else null
                }
        }.getOrDefault(emptyList())
    }

    private fun drainEncoderLoop(codec: MediaCodec, handle: Long) {
        val bufferInfo = MediaCodec.BufferInfo()
        val syncFrameBundle = Bundle().apply {
            putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0)
        }

        var m13RequestedAtMs = 0L

        while (running.get()) {
            when (CorpetiNative.nativePollEvent(handle)) {
                CorpetiNative.EVENT_IDR_REQUESTED -> {
                    m13RequestedAtMs = System.currentTimeMillis()
                    Log.i(TAG, "TV requested M13 IDR -> requesting immediate MediaCodec sync frame")
                    runCatching { codec.setParameters(syncFrameBundle) }
                }

                CorpetiNative.EVENT_LOCAL_IDR_REQUESTED -> {
                    Log.w(TAG, "Local video queue drop -> requesting MediaCodec sync frame")
                    runCatching { codec.setParameters(syncFrameBundle) }
                }

                CorpetiNative.EVENT_TEARDOWN -> {
                    Log.i(TAG, "TV closed Miracast session")
                    stopCasting(resetToIdle = true, waitForTeardown = true)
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
                        if (!isConfig) {
                            val latUs = System.nanoTime() / 1000 - bufferInfo.presentationTimeUs
                            if (latUs in 0..1_000_000) {
                                encLatSumUs.addAndGet(latUs)
                                encLatCount.incrementAndGet()
                                encLatMaxUs.accumulateAndGet(latUs, ::maxOf)
                            }
                        }
                        if (isKey && m13RequestedAtMs > 0L) {
                            val recoveryMs = System.currentTimeMillis() - m13RequestedAtMs
                            m13RequestedAtMs = 0L
                            Log.i(TAG, "Emitted M13 recovery IDR (${bufferInfo.size} B) in ${recoveryMs} ms")
                        }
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
        audioMode: String,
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

            if (audioMode == "opus") {
                val opusFormat = MediaFormat.createAudioFormat(
                    MediaFormat.MIMETYPE_AUDIO_OPUS,
                    48_000,
                    2,
                ).apply {
                    setInteger(MediaFormat.KEY_BIT_RATE, 128_000)
                    setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, 8192)
                }
                val opusEnc = MediaCodec.createEncoderByType(MediaFormat.MIMETYPE_AUDIO_OPUS)
                opusEnc.configure(opusFormat, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
                opusEnc.start()
                audioCodec = opusEnc

                audioThread = Thread({
                    Process.setThreadPriority(Process.THREAD_PRIORITY_URGENT_AUDIO)
                    // 10 ms @ 48 kHz stereo S16LE = 480 samples/ch = 1920 bytes
                    val pcmBuf = java.nio.ByteBuffer.allocateDirect(1920)
                    val opusScratch = java.nio.ByteBuffer.allocateDirect(4096)
                    val outInfo = MediaCodec.BufferInfo()
                    var ptsUs = 0L
                    try {
                        while (running.get()) {
                            pcmBuf.clear()
                            val read = record.read(pcmBuf, 1920, AudioRecord.READ_BLOCKING)
                            if (read <= 0) {
                                if (read < 0) break
                                continue
                            }
                            val inIdx = opusEnc.dequeueInputBuffer(10_000L)
                            if (inIdx >= 0) {
                                val inBuf = opusEnc.getInputBuffer(inIdx)
                                if (inBuf != null) {
                                    inBuf.clear()
                                    pcmBuf.position(0)
                                    pcmBuf.limit(read.coerceAtMost(inBuf.remaining()))
                                    inBuf.put(pcmBuf)
                                    opusEnc.queueInputBuffer(inIdx, 0, pcmBuf.limit(), ptsUs, 0)
                                    ptsUs += (pcmBuf.limit().toLong() * 1_000_000L) / (48_000L * 4L)
                                }
                            }
                            while (running.get()) {
                                val outIdx = opusEnc.dequeueOutputBuffer(outInfo, 0L)
                                if (outIdx < 0) break
                                try {
                                    val isCfg = (outInfo.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0
                                    val outBuf = opusEnc.getOutputBuffer(outIdx)
                                    if (!isCfg && outBuf != null && outInfo.size > 0) {
                                        // Android's Opus encoder emits 20 ms (960 samples) packets by default.
                                        val ok = if (outBuf.isDirect) {
                                            CorpetiNative.nativePushAudioOpus(handle, outBuf, outInfo.offset, outInfo.size, 960)
                                        } else if (outInfo.size <= opusScratch.capacity()) {
                                            outBuf.position(outInfo.offset)
                                            outBuf.limit(outInfo.offset + outInfo.size)
                                            opusScratch.clear()
                                            opusScratch.put(outBuf)
                                            CorpetiNative.nativePushAudioOpus(handle, opusScratch, 0, outInfo.size, 960)
                                        } else {
                                            true
                                        }
                                        if (!ok) return@Thread
                                    }
                                } finally {
                                    opusEnc.releaseOutputBuffer(outIdx, false)
                                }
                            }
                        }
                    } catch (e: IllegalStateException) {
                        if (running.get()) Log.w(TAG, "Opus encoder stopped: ${e.message}")
                    }
                }, "corpeti-audio-opus").apply { start() }
            } else if (audioMode == "aac") {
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
            var tick = 0
            while (running.get()) {
                try {
                    Thread.sleep(1000L)
                } catch (_: InterruptedException) {
                    break
                }
                if (!running.get() || nativeHandle != handle) break
                val st = CorpetiNative.getStats(handle)
                tick++
                if (tick % 5 == 0) {
                    val encN = encLatCount.getAndSet(0)
                    val encSum = encLatSumUs.getAndSet(0)
                    val encMax = encLatMaxUs.getAndSet(0)
                    val encAvgMs = if (encN > 0) encSum / encN / 1000.0 else 0.0
                    Log.i(
                        TAG,
                        String.format(
                            "Stats t=%ds fps=%.1f video=%.1fMbps audio=%.0fkbps m13=%d aDrops=%d aJumps=%d pace=%dus enc=%.1f/%.1fms",
                            tick,
                            st.fps,
                            st.videoBitrateKbps / 1000.0,
                            st.audioBitrateKbps,
                            st.m13IdrRequests,
                            st.audioDrops,
                            st.audioJumps,
                            st.paceLatencyUs,
                            encAvgMs,
                            encMax / 1000.0,
                        ),
                    )
                }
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

        // 1. IMMEDIATELY tear down MS-MICE + WFD RTSP at t=0ms BEFORE stopping AudioRecord.
        //    Android AudioFlinger can block audioRecord.stop() for >1000ms after MediaProjection
        //    revocation; tearing down the network first keeps disconnects instant (<50ms) and
        //    prevents TV watchdog timeouts while WifiLock is still held!
        val h = nativeHandle
        nativeHandle = 0L
        var asyncTeardown: Thread? = null
        if (h != 0L) {
            if (waitForTeardown) {
                runCatching { CorpetiNative.nativeTeardownNetwork(h) }
            } else {
                asyncTeardown = Thread({
                    runCatching { CorpetiNative.nativeTeardownNetwork(h) }
                }, "corpeti-teardown-net").apply { start() }
            }
        }

        val st = statsThread
        statsThread = null
        st?.interrupt()

        runCatching { virtualDisplay?.release() }
        virtualDisplay = null
        runCatching { eglPacer?.stop() }
        eglPacer = null
        runCatching { mediaCodec?.stop() }
        runCatching { audioRecord?.stop() }

        val wt = workerThread
        workerThread = null
        if (wt != null && wt != cur) runCatching { wt.join(2000) }

        val at = audioThread
        audioThread = null
        if (at != null && at != cur) runCatching { at.join(2000) }

        if (st != null && st != cur) runCatching { st.join(1000) }

        if (h != 0L) {
            val allStopped = (wt == null || wt == cur || !wt.isAlive) &&
                (at == null || at == cur || !at.isAlive) &&
                (st == null || st == cur || !st.isAlive)
            if (waitForTeardown && allStopped) {
                runCatching { CorpetiNative.nativeDestroySession(h) }
            } else {
                Thread({
                    runCatching { asyncTeardown?.join(3000) }
                    if (wt != null && wt != cur) runCatching { wt.join(3000) }
                    if (at != null && at != cur) runCatching { at.join(3000) }
                    if (st != null && st != cur) runCatching { st.join(1000) }
                    val safeToFree = (wt == null || wt == cur || !wt.isAlive) &&
                        (at == null || at == cur || !at.isAlive) &&
                        (st == null || st == cur || !st.isAlive)
                    if (safeToFree) {
                        runCatching { CorpetiNative.nativeDestroySession(h) }
                    } else {
                        Log.w(TAG, "Producer thread still alive after teardown; skipping nativeDestroySession to avoid UAF")
                    }
                }, "corpeti-destroy").start()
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
        CorpetiCastTileService.requestUpdate(this)
    }

    private fun acquireRadioLocks() {
        // NOTE: Do NOT acquire WifiManager.WIFI_MODE_FULL_LOW_LATENCY!
        // Silicon link-layer telemetry on Pixel 10 Pro (Broadcom bcmdhd) proved that
        // WIFI_MODE_FULL_LOW_LATENCY slashes hardware TX retries and causes 1-21 packets/sec
        // permanent `tx_bad` drops even at -43 dBm, triggering TV M13 resets and video artifacts.
        // Keeping only PARTIAL_WAKE_LOCK preserves full 802.11ax Block-Ack hardware reliability.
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
