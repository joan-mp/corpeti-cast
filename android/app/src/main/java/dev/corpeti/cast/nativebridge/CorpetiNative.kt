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
}
