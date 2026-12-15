package dev.corpeti.cast.nativebridge

import org.json.JSONArray
import org.json.JSONObject
import java.nio.ByteBuffer

data class NegotiatedInfo(
    val width: Int,
    val height: Int,
    val fps: Int,
    val videoCodec: String,
    val audioCodec: String,
    val sinkRtpAddr: String,
    val sinkLatencyMode: String?,
)

data class SessionStats(
    val active: Boolean,
    val paused: Boolean,
    val fps: Double,
    val videoBitrateKbps: Double,
    val audioBitrateKbps: Double,
    val audioDrops: Long,
    val audioJumps: Long,
    val paceLatencyUs: Long,
    val m13IdrRequests: Long,
    val socketEagainEvents: Long,
    val uptimeSecs: Double,
    val error: String?,
)

data class DiscoveredTv(
    val id: String,
    val name: String,
    val ip: String,
    val port: Int = 7250,
    val source: String = "mDNS",
    val protocol: String = "miracast",
) {
    val isChromecast: Boolean get() = protocol == "chromecast" || port == 8009
}

/** A DLNA/UPnP or Chromecast media player (TV, speaker) that can play files itself. */
data class MediaRenderer(
    val id: String,
    val name: String,
    val ip: String,
    /** Formats it advertises (empty when it does not say). */
    val sinkMimes: List<String>,
    /** The renderer as Rust serialised it, handed back unchanged to play on it. */
    val json: String,
    val protocol: String = "dlna",
) {
    private fun plays(prefix: String) = sinkMimes.isEmpty() || sinkMimes.any { it.startsWith(prefix) }

    /** Whether it plays files of this MIME type's kind (video/audio/image; true when unknown). */
    fun playsKindOf(mime: String): Boolean {
        val kind = mime.substringBefore('/', "")
        return kind.isEmpty() || plays("$kind/")
    }

    val playsVideo: Boolean get() = plays("video/")

    /** A Google Cast receiver (Chromecast, Google TV...), as opposed to a DLNA/UPnP renderer. */
    val isChromecast: Boolean get() = protocol == "chromecast"

    /** "Plays video, music and photos" (prefixed with "Chromecast · " for Cast receivers) */
    val capabilities: String
        get() {
            val kinds = listOfNotNull(
                "video".takeIf { plays("video/") },
                "music".takeIf { plays("audio/") },
                "photos".takeIf { plays("image/") },
            )
            val base = when (kinds.size) {
                0 -> "Media player"
                1 -> "Plays ${kinds[0]}"
                else -> "Plays " + kinds.dropLast(1).joinToString(", ") + " and " + kinds.last()
            }
            return if (isChromecast) "Chromecast · $base" else base
        }
}

/** A Chromecast that another app is casting a boostable stream to (not boosted yet). */
data class BoostableStream(
    val rendererId: String,
    val rendererName: String,
    val title: String?,
    /** What the Chromecast decodes now, when it says (e.g. "1280x720"). */
    val currentResolution: String?,
    /** The best quality the stream offers (e.g. "1920x1080"). */
    val bestResolution: String,
)

/** What a media player is doing with the file we sent it. */
data class MediaPlayback(
    val active: Boolean,
    val rendererId: String?,
    val rendererName: String?,
    val title: String?,
    val mime: String?,
    /** playing, paused, stopped, transitioning, no_media_present, unknown */
    val state: String?,
    val positionSecs: Long?,
    val durationSecs: Long?,
    val volume: Int?,
    val subtitle: String?,
    val error: String?,
)

object CorpetiNative {
    const val EVENT_NONE = 0
    const val EVENT_IDR_REQUESTED = 1
    const val EVENT_PAUSED = 2
    const val EVENT_RESUMED = 3
    const val EVENT_TEARDOWN = 4
    const val EVENT_LOCAL_IDR_REQUESTED = 5

    init {
        System.loadLibrary("corpeti_android")
    }

    @JvmStatic
    external fun nativeStartSession(
        targetIp: String,
        micePort: Int,
        deviceName: String,
        width: Int,
        height: Int,
        fps: Int,
        videoHevc: Boolean,
        bitrateKbps: Int,
        playoutDelayMs: Int,
        sinkLatencyMode: String,
        audioEnabled: Boolean,
        audioAac: Boolean,
    ): Long

    @JvmStatic
    external fun nativeGetLastError(): String

    @JvmStatic
    external fun nativeGetNegotiatedJson(handle: Long): String

    @JvmStatic
    external fun nativePushVideoDirect(
        handle: Long,
        buffer: ByteBuffer,
        offset: Int,
        length: Int,
        ptsUs: Long,
        isKeyframe: Boolean,
        isCodecConfig: Boolean,
    ): Boolean

    @JvmStatic
    external fun nativePushVideoBytes(
        handle: Long,
        data: ByteArray,
        length: Int,
        ptsUs: Long,
        isKeyframe: Boolean,
        isCodecConfig: Boolean,
    ): Boolean

    @JvmStatic
    external fun nativePushAudioPcm(
        handle: Long,
        pcm: ByteArray,
        length: Int,
    ): Boolean

    @JvmStatic
    external fun nativePushAudioDirect(
        handle: Long,
        buffer: ByteBuffer,
        offset: Int,
        length: Int,
    ): Boolean

    @JvmStatic
    external fun nativePushAudioAac(
        handle: Long,
        buffer: ByteBuffer,
        offset: Int,
        length: Int,
    ): Boolean

    @JvmStatic
    external fun nativePollEvent(handle: Long): Int

    @JvmStatic
    external fun nativeGetStatsJson(handle: Long): String

    @JvmStatic
    external fun nativeTeardownNetwork(handle: Long)

    @JvmStatic
    external fun nativeDestroySession(handle: Long)

    @JvmStatic
    external fun nativeStopSession(handle: Long)

    @JvmStatic
    external fun nativeStartChromecastSession(
        targetIp: String,
        castPort: Int,
        width: Int,
        height: Int,
        fps: Int,
        bitrateKbps: Int,
        playoutDelayMs: Int,
        audioEnabled: Boolean,
    ): Long

    @JvmStatic
    external fun nativePushAudioOpus(
        handle: Long,
        buffer: ByteBuffer,
        offset: Int,
        length: Int,
        samplesPerChannel: Int,
    ): Boolean

    @JvmStatic
    external fun nativeScanChromecastJson(timeoutMs: Int): String

    @JvmStatic
    external fun nativeScanMiceJson(timeoutMs: Int): String

    fun getNegotiated(handle: Long): NegotiatedInfo {
        val obj = JSONObject(nativeGetNegotiatedJson(handle))
        return NegotiatedInfo(
            width = obj.optInt("width", 1920),
            height = obj.optInt("height", 1080),
            fps = obj.optInt("fps", 60),
            videoCodec = obj.optString("video_codec", "h264"),
            audioCodec = obj.optString("audio_codec", "LPCM 48kHz"),
            sinkRtpAddr = obj.optString("sink_rtp_addr", ""),
            sinkLatencyMode = if (obj.isNull("sink_latency_mode")) null else obj.optString("sink_latency_mode"),
        )
    }

    fun getStats(handle: Long): SessionStats {
        val obj = JSONObject(nativeGetStatsJson(handle))
        return SessionStats(
            active = obj.optBoolean("active", false),
            paused = obj.optBoolean("paused", false),
            fps = obj.optDouble("fps", 0.0),
            videoBitrateKbps = obj.optDouble("video_bitrate_kbps", 0.0),
            audioBitrateKbps = obj.optDouble("audio_bitrate_kbps", 0.0),
            audioDrops = obj.optLong("audio_drops", 0L),
            audioJumps = obj.optLong("audio_jumps", 0L),
            paceLatencyUs = obj.optLong("pace_latency_us", 0L),
            m13IdrRequests = obj.optLong("m13_idr_requests", 0L),
            socketEagainEvents = obj.optLong("socket_eagain_events", 0L),
            uptimeSecs = obj.optDouble("uptime_secs", 0.0),
            error = if (obj.isNull("error")) null else obj.optString("error"),
        )
    }

    fun scanMice(timeoutMs: Int = 2500): List<DiscoveredTv> {
        val arr = JSONArray(nativeScanMiceJson(timeoutMs))
        val out = ArrayList<DiscoveredTv>(arr.length())
        for (i in 0 until arr.length()) {
            val o = arr.getJSONObject(i)
            val ip = o.optString("ip", "")
            if (ip.isBlank()) continue
            val port = o.optInt("port", 7250)
            out.add(
                DiscoveredTv(
                    id = o.optString("id", "mice:$ip:$port"),
                    name = o.optString("name", "Miracast TV ($ip)"),
                    ip = ip,
                    port = port,
                    source = "MS-MICE",
                )
            )
        }
        return out
    }

    fun scanChromecasts(timeoutMs: Int = 2500): List<DiscoveredTv> {
        val arr = JSONArray(nativeScanChromecastJson(timeoutMs))
        val out = ArrayList<DiscoveredTv>(arr.length())
        for (i in 0 until arr.length()) {
            val o = arr.getJSONObject(i)
            val ip = o.optString("ip", "")
            if (ip.isBlank()) continue
            val port = o.optInt("port", 8009)
            out.add(
                DiscoveredTv(
                    id = o.optString("id", "chromecast:$ip:$port"),
                    name = o.optString("name", "Chromecast ($ip)"),
                    ip = ip,
                    port = port,
                    source = "Chromecast",
                    protocol = "chromecast",
                )
            )
        }
        return out
    }

    @JvmStatic
    external fun nativeScanRenderersJson(timeoutMs: Int): String

    /** Rust takes ownership of [fd] and [subtitleFd] (detached; -1 = none) and closes them. */
    @JvmStatic
    external fun nativePlayMedia(
        rendererJson: String,
        fd: Int,
        mime: String,
        title: String,
        subtitleFd: Int,
        subtitleName: String,
    ): Boolean

    @JvmStatic
    external fun nativeMediaControl(action: String, value: Long): Boolean

    @JvmStatic
    external fun nativeMediaStatusJson(): String

    @JvmStatic
    external fun nativeBoostChromecast(rendererJson: String): String

    @JvmStatic
    external fun nativeBoostableJson(renderersJson: String): String

    @JvmStatic
    external fun nativeMimeForName(name: String): String

    fun scanRenderers(timeoutMs: Int = 3000): List<MediaRenderer> {
        val arr = JSONArray(nativeScanRenderersJson(timeoutMs))
        return (0 until arr.length()).map { i ->
            val o = arr.getJSONObject(i)
            val mimes = o.optJSONArray("sink_mimes")
            MediaRenderer(
                id = o.optString("id"),
                name = o.optString("name"),
                ip = o.optString("ip"),
                sinkMimes = (0 until (mimes?.length() ?: 0)).map { mimes!!.getString(it) },
                json = o.toString(),
                protocol = o.optString("protocol", "dlna"),
            )
        }
    }

    /** Which of [renderers] can be boosted now. Blocks a few seconds: call off the main thread. */
    fun boostableStreams(renderers: List<MediaRenderer>): List<BoostableStream> {
        val input = JSONArray().apply { renderers.forEach { put(JSONObject(it.json)) } }
        val arr = JSONArray(nativeBoostableJson(input.toString()))
        return (0 until arr.length()).map { i ->
            val o = arr.getJSONObject(i)
            fun str(k: String) = if (o.isNull(k) || !o.has(k)) null else o.optString(k).ifBlank { null }
            BoostableStream(
                rendererId = o.optString("renderer_id"),
                rendererName = o.optString("renderer_name"),
                title = str("title"),
                currentResolution = str("current_resolution"),
                bestResolution = o.optString("best_resolution"),
            )
        }
    }

    fun mediaStatus(): MediaPlayback {
        val o = JSONObject(nativeMediaStatusJson())
        fun str(k: String) = if (o.isNull(k) || !o.has(k)) null else o.optString(k)
        fun long(k: String) = if (o.isNull(k) || !o.has(k)) null else o.optLong(k)
        return MediaPlayback(
            active = o.optBoolean("active", false),
            rendererId = str("renderer_id"),
            rendererName = str("renderer_name"),
            title = str("title"),
            mime = str("mime"),
            state = str("state"),
            positionSecs = long("position_secs"),
            durationSecs = long("duration_secs"),
            volume = long("volume")?.toInt(),
            subtitle = str("subtitle"),
            error = str("error"),
        )
    }
}
