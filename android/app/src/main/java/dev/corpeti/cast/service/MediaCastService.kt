package dev.corpeti.cast.service

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.Uri
import android.net.wifi.WifiManager
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import android.provider.OpenableColumns
import android.util.Log
import androidx.core.app.NotificationCompat
import androidx.core.content.ContextCompat
import dev.corpeti.cast.MainActivity
import dev.corpeti.cast.R
import dev.corpeti.cast.nativebridge.BoostableStream
import dev.corpeti.cast.nativebridge.CorpetiNative
import dev.corpeti.cast.nativebridge.MediaPlayback
import dev.corpeti.cast.nativebridge.MediaRenderer
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull

/** A file picked or shared to the app, waiting to be played. */
data class PickedMedia(val uri: Uri, val name: String, val mime: String)

/**
 * Plays files on DLNA/UPnP media players: the player fetches the file from a small HTTP
 * server in the Rust library and plays it with its own decoder, at full quality.
 * Native calls block, so they all run on [Dispatchers.IO].
 */
object MediaCastController {
    private const val TAG = "MediaCast"
    private const val BOOSTABLE_POLL_MS = 6_000L

    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.IO)

    private val _renderers = MutableStateFlow<List<MediaRenderer>>(emptyList())
    val renderers: StateFlow<List<MediaRenderer>> = _renderers.asStateFlow()

    /** What is playing, or null. */
    private val _playback = MutableStateFlow<MediaPlayback?>(null)
    val playback: StateFlow<MediaPlayback?> = _playback.asStateFlow()

    private val _error = MutableStateFlow<String?>(null)
    val error: StateFlow<String?> = _error.asStateFlow()

    /** Id of the Chromecast being boosted right now, if any. */
    private val _boostingId = MutableStateFlow<String?>(null)
    val boostingId: StateFlow<String?> = _boostingId.asStateFlow()

    /** Chromecasts another app is casting a boostable stream to; see [watchBoostable]. */
    private val _boostable = MutableStateFlow<List<BoostableStream>>(emptyList())
    val boostable: StateFlow<List<BoostableStream>> = _boostable.asStateFlow()

    /**
     * Keeps [boostable] current while the caller is active (the app on screen): checks the
     * known video Chromecasts every few seconds.
     */
    suspend fun watchBoostable() = withContext(Dispatchers.IO) {
        while (isActive) {
            val chromecasts = renderers.value.filter { it.isChromecast && it.playsVideo }
            val found = if (chromecasts.isEmpty()) emptyList()
            else runCatching { CorpetiNative.boostableStreams(chromecasts) }.getOrDefault(emptyList())
            // A boost started meanwhile: don't bring its button back.
            _boostable.value = found.filter { it.rendererId != _boostingId.value }
            delay(BOOSTABLE_POLL_MS)
        }
    }

    /** Why the last boost failed; shown in the boost section, apart from file playback errors. */
    private val _boostError = MutableStateFlow<String?>(null)
    val boostError: StateFlow<String?> = _boostError.asStateFlow()

    fun clearBoostError() {
        _boostError.value = null
    }

    /** The file playing now, to restart it with other subtitles. */
    var current: PickedMedia? = null
        private set
    private var currentRenderer: MediaRenderer? = null
    private var currentSubtitle: PickedMedia? = null

    private var pollJob: Job? = null

    /** Blocking SSDP search; call while a Wi-Fi multicast lock is held. */
    fun scanRenderersBlocking(timeoutMs: Int = 3000) {
        val found = runCatching { CorpetiNative.scanRenderers(timeoutMs) }
            .onFailure { Log.w(TAG, "Media player scan failed: ${it.message}") }
            .getOrNull() ?: return
        // Keep players that missed this search (SSDP is lossy) but are still in use.
        val keep = _renderers.value.filter { old ->
            found.none { it.id == old.id } && old.id == _playback.value?.rendererId
        }
        _renderers.value = (found + keep).sortedBy { it.name.lowercase() }
    }

    fun describe(context: Context, uri: Uri, typeHint: String? = null): PickedMedia {
        val cr = context.contentResolver
        val name = runCatching {
            cr.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { c ->
                if (c.moveToFirst()) c.getString(0) else null
            }
        }.getOrNull() ?: uri.lastPathSegment?.substringAfterLast('/') ?: "Video"
        val byName = runCatching { CorpetiNative.nativeMimeForName(name) }.getOrDefault("")
        val type = cr.getType(uri) ?: typeHint
        // Content providers often say application/octet-stream or the wrong video type.
        val mime = when {
            byName.isNotEmpty() -> byName
            !type.isNullOrBlank() && type != "*/*" -> type
            else -> "application/octet-stream"
        }
        return PickedMedia(uri, name, mime)
    }

    fun clearError() {
        _error.value = null
    }

    /**
     * Inspects whatever HLS stream is currently playing on [renderer] (e.g. from 3Cat or
     * another live TV app), locks it to the best quality it offers via the Rust LAN proxy,
     * and keeps the proxy alive in [MediaCastService] even when the screen turns off.
     */
    fun boost(context: Context, renderer: MediaRenderer) {
        val app = context.applicationContext
        _boostError.value = null
        _boostingId.value = renderer.id
        _playback.value = MediaPlayback(
            active = true,
            rendererId = renderer.id,
            rendererName = renderer.name,
            title = "Boosting stream…",
            mime = "application/x-mpegurl",
            state = "transitioning",
            positionSecs = null,
            durationSecs = null,
            volume = null,
            subtitle = null,
            error = null,
        )
        ContextCompat.startForegroundService(app, Intent(app, MediaCastService::class.java))
        pollJob?.cancel()
        pollJob = scope.launch {
            stopScreenCastTo(app, renderer.ip)
            val json = runCatching {
                CorpetiNative.nativeBoostChromecast(renderer.json)
            }.getOrDefault("")
            _boostingId.value = null
            if (json.isBlank()) {
                _boostError.value = CorpetiNative.nativeGetLastError()
                    .ifBlank { "Could not boost stream on ${renderer.name}" }
                finish(app)
                return@launch
            }
            _boostable.value = _boostable.value.filter { it.rendererId != renderer.id }
            if (!isActive) {
                CorpetiNative.nativeMediaControl("stop", 0)
                finish(app)
                return@launch
            }
            current = null
            currentRenderer = renderer
            currentSubtitle = null
            poll(app, resumeAt = null, isImage = false)
        }
    }

    /**
     * Plays [media] on [renderer]. [subtitle] is an external subtitle file; [resumeAt] seeks
     * once it plays (TVs resume at the keyframe before it).
     */
    fun play(
        context: Context,
        media: PickedMedia,
        renderer: MediaRenderer,
        subtitle: PickedMedia? = null,
        resumeAt: Long? = null,
    ) {
        val app = context.applicationContext
        _error.value = null
        _playback.value = MediaPlayback(
            active = true, rendererId = renderer.id, rendererName = renderer.name, title = media.name.substringBeforeLast('.'),
            mime = media.mime, state = "transitioning", positionSecs = null, durationSecs = null,
            volume = null, subtitle = subtitle?.name, error = null,
        )
        // Start the foreground service now, while the app is in the foreground.
        ContextCompat.startForegroundService(app, Intent(app, MediaCastService::class.java))
        pollJob?.cancel()
        pollJob = scope.launch {
            stopScreenCastTo(app, renderer.ip)
            val ok = runCatching {
                val fd = app.contentResolver.openFileDescriptor(media.uri, "r")?.detachFd()
                    ?: error("cannot open ${media.name}")
                val subFd = subtitle?.let { app.contentResolver.openFileDescriptor(it.uri, "r")?.detachFd() } ?: -1
                CorpetiNative.nativePlayMedia(renderer.json, fd, media.mime, media.name, subFd, subtitle?.name ?: "")
            }.getOrElse {
                _error.value = when (it) {
                    is SecurityException -> "Corpeti Cast was not allowed to read ${media.name}. Choose it with \"Choose a video, song or photo\" instead."
                    is java.io.FileNotFoundException -> "${media.name} is no longer there"
                    else -> it.message ?: "Cannot open ${media.name}"
                }
                null
            }
            if (ok == false) {
                _error.value = CorpetiNative.nativeGetLastError().ifBlank { "${renderer.name} did not start playback" }
            }
            if (ok != true) {
                finish(app)
                return@launch
            }
            // Stop was pressed while the TV was still loading.
            if (!isActive) {
                CorpetiNative.nativeMediaControl("stop", 0)
                finish(app)
                return@launch
            }
            current = media
            currentRenderer = renderer
            currentSubtitle = subtitle
            poll(app, resumeAt, isImage = media.mime.startsWith("image/"))
        }
    }

    /** Restarts the current file with [subtitle] (null = none) near the same position. */
    fun changeSubtitle(context: Context, subtitle: PickedMedia?) {
        val media = current ?: return
        val renderer = currentRenderer ?: return
        play(context, media, renderer, subtitle, _playback.value?.positionSecs)
    }

    fun pause() = control("pause")
    fun resume() = control("resume")
    fun seek(secs: Long) = control("seek", secs)

    fun stop(context: Context) {
        val app = context.applicationContext
        pollJob?.cancel()
        scope.launch {
            CorpetiNative.nativeMediaControl("stop", 0)
            finish(app)
        }
    }

    private fun control(action: String, value: Long = 0) {
        scope.launch {
            if (!CorpetiNative.nativeMediaControl(action, value)) {
                _error.value = CorpetiNative.nativeGetLastError()
            }
            refresh()
        }
    }

    private fun refresh(): MediaPlayback {
        val st = CorpetiNative.mediaStatus()
        if (st.active) _playback.value = st
        return st
    }

    private suspend fun poll(app: Context, resumeAt: Long?, isImage: Boolean) {
        var seenPlaying = false
        var resumePending = resumeAt?.takeIf { it > 0 }
        var stoppedPolls = 0
        var errorPolls = 0
        val started = System.currentTimeMillis()
        while (scope.isActive) {
            val st = refresh()
            if (!st.active) break
            if (st.state == "playing") {
                seenPlaying = true
                resumePending?.let {
                    resumePending = null
                    CorpetiNative.nativeMediaControl("seek", it)
                }
            }
            // The player finished the file, or something else took over the TV.
            // Photos: players differ in what they report while showing one, so never end it here.
            val idle = !isImage && (st.state == "stopped" || st.state == "no_media_present")
            val settled = seenPlaying || System.currentTimeMillis() - started > 30_000
            stoppedPolls = if (idle && settled) stoppedPolls + 1 else 0
            errorPolls = if (st.error != null) errorPolls + 1 else 0
            if (stoppedPolls >= 3 || errorPolls >= 15) {
                if (errorPolls >= 15) _error.value = "${st.rendererName ?: "The TV"} stopped answering"
                CorpetiNative.nativeMediaControl("stop", 0)
                break
            }
            MediaCastService.update(app)
            delay(1000)
        }
        finish(app)
    }

    private fun finish(app: Context) {
        _playback.value = null
        _boostingId.value = null
        current = null
        currentRenderer = null
        currentSubtitle = null
        MediaCastService.update(app)
    }

    /** Playing a file replaces screen casting on that TV: end the Miracast session first. */
    private suspend fun stopScreenCastTo(app: Context, ip: String) {
        val st = CastForegroundService.state.value
        val castIp = (st as? CastUiState.Streaming)?.targetIp
        if (castIp != ip) return
        Log.i(TAG, "Stopping the screen cast to $ip to play a file on it")
        app.startService(Intent(app, CastForegroundService::class.java).setAction(CastForegroundService.ACTION_STOP))
        withTimeoutOrNull(5000) {
            while (CastForegroundService.state.value !is CastUiState.Idle) delay(100)
        }
    }
}

/**
 * Keeps the phone serving the file while the TV plays it, screen off included: a
 * mediaPlayback foreground service with a partial wake lock and a Wi-Fi lock.
 */
class MediaCastService : Service() {

    companion object {
        private const val CHANNEL_ID = "corpeti_media_playback"
        private const val NOTIF_ID = 4202
        private const val ACTION_PAUSE = "dev.corpeti.cast.media.PAUSE"
        private const val ACTION_RESUME = "dev.corpeti.cast.media.RESUME"
        private const val ACTION_STOP = "dev.corpeti.cast.media.STOP"

        @Volatile
        private var running: MediaCastService? = null

        /** Refreshes the notification, or stops the service when nothing plays. */
        fun update(context: Context) {
            running?.let { svc -> ContextCompat.getMainExecutor(context).execute { svc.sync() } }
        }
    }

    private var wakeLock: PowerManager.WakeLock? = null
    private var wifiLock: WifiManager.WifiLock? = null
    private var lastText: String? = null

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        running = this
        val nm = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        nm.createNotificationChannel(
            NotificationChannel(CHANNEL_ID, "Playing on TV", NotificationManager.IMPORTANCE_LOW).apply {
                description = "A video, song or photo playing on a TV or speaker"
                setShowBadge(false)
            }
        )
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val notif = buildNotification(MediaCastController.playback.value)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            startForeground(NOTIF_ID, notif, ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PLAYBACK)
        } else {
            startForeground(NOTIF_ID, notif)
        }
        acquireLocks()
        when (intent?.action) {
            ACTION_PAUSE -> MediaCastController.pause()
            ACTION_RESUME -> MediaCastController.resume()
            ACTION_STOP -> MediaCastController.stop(this)
        }
        sync()
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        running = null
        releaseLocks()
        super.onDestroy()
    }

    private fun sync() {
        val pb = MediaCastController.playback.value
        if (pb == null) {
            stopForeground(STOP_FOREGROUND_REMOVE)
            stopSelf()
            return
        }
        val text = "${pb.title}|${pb.rendererName}|${pb.state}"
        if (text != lastText) {
            lastText = text
            val nm = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
            nm.notify(NOTIF_ID, buildNotification(pb))
        }
    }

    private fun buildNotification(pb: MediaPlayback?): Notification {
        fun action(name: String, req: Int) = PendingIntent.getService(
            this, req, Intent(this, MediaCastService::class.java).setAction(name),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        val open = PendingIntent.getActivity(
            this, 0, Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        val where = pb?.rendererName ?: "TV"
        val status = when (pb?.state) {
            "paused" -> "Paused on $where"
            "playing" -> "Playing on $where"
            else -> "Starting on $where…"
        }
        val b = NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(R.drawable.ic_corpeti_cast)
            .setContentTitle(pb?.title ?: "Corpeti Cast")
            .setContentText(status)
            .setOngoing(true)
            .setSilent(true)
            .setContentIntent(open)
        if (pb?.state == "paused") {
            b.addAction(R.drawable.ic_media_play, "Play", action(ACTION_RESUME, 11))
        } else {
            b.addAction(R.drawable.ic_media_pause, "Pause", action(ACTION_PAUSE, 12))
        }
        b.addAction(R.drawable.ic_media_stop, "Stop", action(ACTION_STOP, 13))
        return b.build()
    }

    private fun acquireLocks() {
        if (wakeLock == null) runCatching {
            val pm = getSystemService(Context.POWER_SERVICE) as PowerManager
            wakeLock = pm.newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "CorpetiCast:MediaServe").apply {
                setReferenceCounted(false)
                acquire(6 * 60 * 60 * 1000L) // 6h safety timeout
            }
        }
        if (wifiLock == null) runCatching {
            val wm = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
            @Suppress("DEPRECATION")
            wifiLock = wm.createWifiLock(WifiManager.WIFI_MODE_FULL_HIGH_PERF, "CorpetiCast:MediaServe").apply {
                setReferenceCounted(false)
                acquire()
            }
        }
    }

    private fun releaseLocks() {
        runCatching { wakeLock?.takeIf { it.isHeld }?.release() }
        wakeLock = null
        runCatching { wifiLock?.takeIf { it.isHeld }?.release() }
        wifiLock = null
    }
}
