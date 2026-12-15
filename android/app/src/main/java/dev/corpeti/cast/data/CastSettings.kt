package dev.corpeti.cast.data

import android.content.Context

enum class ResolutionPreset(val label: String, val width: Int, val height: Int, val fps: Int) {
    P1080_60("1080p60", 1920, 1080, 60),
    P1080_30("1080p30", 1920, 1080, 30),
    P720_60("720p60", 1280, 720, 60),
}

enum class LatencyPreset(val label: String, val shortLabel: String, val playoutMs: Int, val sinkMode: String) {
    ULTRA_LOW("Ultra-Low (20 ms)", "20 ms", 20, "low"),
    LOW("Low (40 ms)", "40 ms", 40, "low"),
    BALANCED("Balanced (80 ms)", "80 ms", 80, "normal"),
    SMOOTH("Smooth (100 ms)", "100 ms", 100, "normal"),
}

enum class VideoCodecOption(val label: String, val isHevc: Boolean) {
    H264("H.264", false),
    HEVC("H.265", true),
}

enum class AudioCodecOption(val label: String, val preferAac: Boolean) {
    AAC("AAC-LC", true),
    LPCM("LPCM", false),
}

enum class EncoderOption(val label: String, val useCompatSoftware: Boolean) {
    HARDWARE("Hardware", false),
    COMPATIBLE("Compatible", true),
}

data class CastSettings(
    val resolution: ResolutionPreset = ResolutionPreset.P1080_60,
    val latency: LatencyPreset = LatencyPreset.ULTRA_LOW,
    val videoCodec: VideoCodecOption = VideoCodecOption.H264,
    val encoder: EncoderOption = EncoderOption.HARDWARE,
    val audioCodec: AudioCodecOption = AudioCodecOption.LPCM,
    val bitrateMbps: Int = 18,
    val includeAudio: Boolean = true,
    val lastDirectAddress: String = "",
)

class CastSettingsStore(context: Context) {
    private val prefs = context.getSharedPreferences("corpeti_cast_prefs", Context.MODE_PRIVATE)

    companion object {
        private const val PREFS_VERSION = 5
    }

    fun load(): CastSettings {
        val lastAddr = prefs.getString("last_direct_address", "") ?: ""
        if (prefs.getInt("prefs_version", 1) < PREFS_VERSION) {
            val migrated = CastSettings(lastDirectAddress = lastAddr)
            save(migrated)
            return migrated
        }
        val resName = prefs.getString("resolution", ResolutionPreset.P1080_60.name)
        val latName = prefs.getString("latency", LatencyPreset.ULTRA_LOW.name)
        val codecName = prefs.getString("codec", VideoCodecOption.H264.name)
        val encoderName = prefs.getString("encoder", EncoderOption.HARDWARE.name)
        val audioCodecName = prefs.getString("audio_codec", AudioCodecOption.LPCM.name)
        return CastSettings(
            resolution = ResolutionPreset.entries.firstOrNull { it.name == resName }
                ?: ResolutionPreset.P1080_60,
            latency = LatencyPreset.entries.firstOrNull { it.name == latName }
                ?: LatencyPreset.ULTRA_LOW,
            videoCodec = VideoCodecOption.entries.firstOrNull { it.name == codecName }
                ?: VideoCodecOption.H264,
            encoder = EncoderOption.entries.firstOrNull { it.name == encoderName }
                ?: EncoderOption.HARDWARE,
            audioCodec = AudioCodecOption.entries.firstOrNull { it.name == audioCodecName }
                ?: AudioCodecOption.LPCM,
            bitrateMbps = prefs.getInt("bitrate_mbps", 18).coerceIn(4, 24),
            includeAudio = prefs.getBoolean("include_audio", true),
            lastDirectAddress = lastAddr,
        )
    }

    fun save(settings: CastSettings) {
        prefs.edit()
            .putInt("prefs_version", PREFS_VERSION)
            .putString("resolution", settings.resolution.name)
            .putString("latency", settings.latency.name)
            .putString("codec", settings.videoCodec.name)
            .putString("encoder", settings.encoder.name)
            .putString("audio_codec", settings.audioCodec.name)
            .putInt("bitrate_mbps", settings.bitrateMbps)
            .putBoolean("include_audio", settings.includeAudio)
            .putString("last_direct_address", settings.lastDirectAddress)
            .apply()
    }
}
