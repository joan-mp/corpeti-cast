package dev.corpeti.cast

import android.Manifest
import android.app.Activity
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.lifecycleScope
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.launch
import dev.corpeti.cast.data.CastSettings
import dev.corpeti.cast.data.CastSettingsStore
import dev.corpeti.cast.discovery.TvDiscoveryManager
import dev.corpeti.cast.nativebridge.DiscoveredTv
import dev.corpeti.cast.service.CastForegroundService
import dev.corpeti.cast.service.CastUiState
import dev.corpeti.cast.service.MediaCastController
import dev.corpeti.cast.service.PickedMedia
import dev.corpeti.cast.nativebridge.CorpetiNative
import dev.corpeti.cast.nativebridge.MediaRenderer
import dev.corpeti.cast.ui.MediaActions
import dev.corpeti.cast.ui.MediaUiState
import android.net.Uri
import androidx.compose.runtime.remember
import dev.corpeti.cast.ui.CastScreen
import dev.corpeti.cast.ui.theme.CorpetiCastTheme

class MainActivity : ComponentActivity() {

    private lateinit var settingsStore: CastSettingsStore
    private lateinit var discovery: TvDiscoveryManager

    private var settings by mutableStateOf(CastSettings())
    private var selectedDeviceId by mutableStateOf<String?>(null)
    private var pendingTarget: DiscoveredTv? = null
    private var startingCast = false

    /** Media player chosen in "Play on" (null = automatic). */
    private var selectedRendererId by mutableStateOf<String?>(null)
    /** A file shared/opened/picked that waits for a player. */
    private var pendingMedia by mutableStateOf<PickedMedia?>(null)
    private var localMediaError by mutableStateOf<String?>(null)

    private val pickMediaLauncher = registerForActivityResult(
        ActivityResultContracts.OpenDocument()
    ) { uri -> uri?.let { onMediaPicked(it, fromPicker = true) } }

    private val pickSubtitleLauncher = registerForActivityResult(
        ActivityResultContracts.OpenDocument()
    ) { uri -> uri?.let { onSubtitlePicked(it) } }

    private val notificationPermissionLauncher = registerForActivityResult(
        ActivityResultContracts.RequestPermission()
    ) { }

    private val permissionsLauncher = registerForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions()
    ) {
        // Proceed with MediaProjection prompt regardless of whether optional audio/notification perms were granted.
        launchScreenCapturePrompt()
    }

    private val screenCaptureLauncher = registerForActivityResult(
        ActivityResultContracts.StartActivityForResult()
    ) { result ->
        val target = pendingTarget
        pendingTarget = null
        val data = result.data
        if (result.resultCode != Activity.RESULT_OK || data == null || target == null) {
            startingCast = false
            return@registerForActivityResult
        }
        startingCast = true
        discovery.stopScan()
        startCastService(target, result.resultCode, data)
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()

        settingsStore = CastSettingsStore(this)
        settings = settingsStore.load()
        discovery = TvDiscoveryManager(this, lifecycleScope)

        // Show "Boost" only for streams that can be boosted: check while the app is visible.
        lifecycleScope.launch {
            repeatOnLifecycle(Lifecycle.State.STARTED) { MediaCastController.watchBoostable() }
        }

        setContent {
            CorpetiCastTheme {
                val castState by CastForegroundService.state.collectAsState()
                val devices by discovery.devices.collectAsState()
                val scanning by discovery.scanning.collectAsState()
                val renderers by MediaCastController.renderers.collectAsState()
                val playback by MediaCastController.playback.collectAsState()
                val mediaError by MediaCastController.error.collectAsState()
                val mediaBoostingId by MediaCastController.boostingId.collectAsState()
                val mediaBoostable by MediaCastController.boostable.collectAsState()
                val mediaBoostError by MediaCastController.boostError.collectAsState()
                val selectedRenderer = defaultRenderer(renderers, devices.firstOrNull { it.id == selectedDeviceId }?.ip)

                LaunchedEffect(renderers, pendingMedia) {
                    maybePlayPending(renderers)
                }

                LaunchedEffect(castState) {
                    if (castState !is CastUiState.Idle) {
                        startingCast = false
                        discovery.stopScan()
                    }
                }

                CastScreen(
                    castState = castState,
                    devices = devices,
                    selectedDeviceId = selectedDeviceId,
                    scanning = scanning,
                    settings = settings,
                    onSelectDevice = { tv -> selectedDeviceId = tv.id },
                    onScan = { discovery.startScan() },
                    onConnectSelected = {
                        val tv = devices.firstOrNull { it.id == selectedDeviceId } ?: devices.firstOrNull()
                        if (tv != null) {
                            beginConnect(tv)
                        }
                    },
                    onConnectDirectIp = { address ->
                        val updated = settings.copy(lastDirectAddress = address)
                        settings = updated
                        settingsStore.save(updated)
                        val tv = discovery.addManualDevice(address)
                        if (tv != null) {
                            selectedDeviceId = tv.id
                            beginConnect(tv)
                        }
                    },
                    onDisconnect = {
                        startingCast = false
                        val stopIntent = Intent(this, CastForegroundService::class.java).apply {
                            action = CastForegroundService.ACTION_STOP
                        }
                        startService(stopIntent)
                    },
                    onDismissError = { CastForegroundService.clearError() },
                    onUpdateSettings = { updated ->
                        settings = updated
                        settingsStore.save(updated)
                    },
                    mediaState = MediaUiState(
                        playback = playback,
                        renderers = renderers,
                        selectedRenderer = selectedRenderer,
                        pending = pendingMedia,
                        error = localMediaError ?: mediaError,
                        boostingId = mediaBoostingId,
                        boostable = mediaBoostable,
                        boostError = mediaBoostError,
                    ),
                    mediaActions = remember {
                        MediaActions(
                            onPickFile = { pickMediaLauncher.launch(arrayOf("video/*", "audio/*", "image/*")) },
                            onPlayPending = {
                                val media = pendingMedia
                                val r = currentRenderer()
                                if (media != null && r != null) playOn(media, r)
                            },
                            onDismissPending = { pendingMedia = null },
                            onSelectRenderer = { selectedRendererId = it.id },
                            onPause = { MediaCastController.pause() },
                            onResume = { MediaCastController.resume() },
                            onStop = { MediaCastController.stop(this@MainActivity) },
                            onSeek = { MediaCastController.seek(it) },
                            // Subtitle MIME types are inconsistent (text/plain, application/x-subrip...).
                            onChooseSubtitles = { pickSubtitleLauncher.launch(arrayOf("*/*")) },
                            onRemoveSubtitles = { MediaCastController.changeSubtitle(this@MainActivity, null) },
                            onBoostChromecast = { r ->
                                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
                                    ContextCompat.checkSelfPermission(
                                        this@MainActivity,
                                        Manifest.permission.POST_NOTIFICATIONS,
                                    ) != PackageManager.PERMISSION_GRANTED
                                ) {
                                    notificationPermissionLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
                                }
                                MediaCastController.boost(this@MainActivity, r)
                            },
                            onDismissBoostError = { MediaCastController.clearBoostError() },
                            onDismissError = {
                                localMediaError = null
                                MediaCastController.clearError()
                            },
                        )
                    },
                )
            }
        }

        discovery.startScan()
        handleMediaIntent(intent)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handleMediaIntent(intent)
    }

    /** "Share" or "Open with" a video, song or photo. */
    private fun handleMediaIntent(intent: Intent?) {
        val uri: Uri? = when (intent?.action) {
            Intent.ACTION_SEND -> if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                intent.getParcelableExtra(Intent.EXTRA_STREAM, Uri::class.java)
            } else {
                @Suppress("DEPRECATION")
                intent.getParcelableExtra(Intent.EXTRA_STREAM)
            }
            Intent.ACTION_VIEW -> intent.data
            else -> null
        }
        if (uri != null) {
            onMediaPicked(uri, fromPicker = false, typeHint = intent?.type)
            // Handled: a configuration change must not play it again.
            intent?.action = Intent.ACTION_MAIN
        }
    }

    private fun onMediaPicked(uri: Uri, fromPicker: Boolean, typeHint: String? = null) {
        localMediaError = null
        if (fromPicker) {
            runCatching { contentResolver.takePersistableUriPermission(uri, Intent.FLAG_GRANT_READ_URI_PERMISSION) }
        }
        val media = MediaCastController.describe(this, uri, typeHint)
        val renderer = currentRenderer()
        // Chosen from the app with a player already shown: play there right away.
        if (fromPicker && renderer != null && renderer.playsKindOf(media.mime)) {
            playOn(media, renderer)
        } else {
            pendingMedia = media
            maybePlayPending(MediaCastController.renderers.value)
        }
    }

    private fun onSubtitlePicked(uri: Uri) {
        val sub = MediaCastController.describe(this, uri)
        val mime = runCatching { CorpetiNative.nativeMimeForName(sub.name) }.getOrDefault("")
        if (!mime.startsWith("text/") && mime != "smi/caption") {
            localMediaError = "${sub.name} is not a subtitle file (.srt, .vtt, .ass, .ssa, .smi)"
            return
        }
        localMediaError = null
        MediaCastController.changeSubtitle(this, sub)
    }

    /** Plays a shared file by itself only when exactly one player can play it. */
    private fun maybePlayPending(renderers: List<MediaRenderer>) {
        val media = pendingMedia ?: return
        val capable = renderers.filter { it.playsKindOf(media.mime) }
        val chosen = renderers.firstOrNull { it.id == selectedRendererId }
        val target = when {
            chosen != null -> null // the user picks: they press Play
            capable.size == 1 -> capable[0]
            else -> null
        }
        if (target != null) playOn(media, target)
    }

    private fun currentRenderer(): MediaRenderer? = defaultRenderer(
        MediaCastController.renderers.value,
        discovery.devices.value.firstOrNull { it.id == selectedDeviceId }?.ip,
    )

    /** The player chosen in "Play on"; else the TV selected for screen casting; else the first that plays video. */
    private fun defaultRenderer(renderers: List<MediaRenderer>, selectedTvIp: String?): MediaRenderer? =
        renderers.firstOrNull { it.id == selectedRendererId }
            ?: renderers.firstOrNull { it.ip == selectedTvIp }
            ?: renderers.firstOrNull { it.playsVideo }
            ?: renderers.firstOrNull()

    private fun playOn(media: PickedMedia, renderer: MediaRenderer) {
        pendingMedia = null
        localMediaError = null
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            notificationPermissionLauncher.launch(Manifest.permission.POST_NOTIFICATIONS)
        }
        MediaCastController.play(this, media, renderer)
    }

    override fun onResume() {
        super.onResume()
        val state = CastForegroundService.state.value
        if (state !is CastUiState.Idle) {
            startingCast = false
            discovery.stopScan()
            return
        }
        if (pendingTarget == null && !startingCast && !discovery.scanning.value) {
            discovery.startScan()
        }
    }

    override fun onDestroy() {
        discovery.stopScan()
        super.onDestroy()
    }

    private fun beginConnect(target: DiscoveredTv) {
        pendingTarget = target
        startingCast = true
        // Stop mDNS + MulticastLock BEFORE connecting so the Wi-Fi radio stays dedicated to RTP!
        discovery.stopScan()
        val missing = mutableListOf<String>()
        if (settings.includeAudio &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.RECORD_AUDIO) != PackageManager.PERMISSION_GRANTED
        ) {
            missing.add(Manifest.permission.RECORD_AUDIO)
        }
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU &&
            ContextCompat.checkSelfPermission(this, Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
        ) {
            missing.add(Manifest.permission.POST_NOTIFICATIONS)
        }
        if (missing.isNotEmpty()) {
            permissionsLauncher.launch(missing.toTypedArray())
        } else {
            launchScreenCapturePrompt()
        }
    }

    private fun launchScreenCapturePrompt() {
        val mgr = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
        screenCaptureLauncher.launch(mgr.createScreenCaptureIntent())
    }

    private fun startCastService(target: DiscoveredTv, resultCode: Int, data: Intent) {
        val intent = Intent(this, CastForegroundService::class.java).apply {
            action = CastForegroundService.ACTION_START
            putExtra(CastForegroundService.EXTRA_RESULT_CODE, resultCode)
            putExtra(CastForegroundService.EXTRA_RESULT_DATA, data)
            putExtra(CastForegroundService.EXTRA_TARGET_IP, target.ip)
            putExtra(CastForegroundService.EXTRA_MICE_PORT, target.port)
            putExtra(CastForegroundService.EXTRA_PROTOCOL, target.protocol)
            putExtra(CastForegroundService.EXTRA_DEVICE_NAME, target.name)
            putExtra(CastForegroundService.EXTRA_WIDTH, settings.resolution.width)
            putExtra(CastForegroundService.EXTRA_HEIGHT, settings.resolution.height)
            putExtra(CastForegroundService.EXTRA_FPS, settings.resolution.fps)
            putExtra(CastForegroundService.EXTRA_HEVC, settings.videoCodec.isHevc)
            putExtra(CastForegroundService.EXTRA_COMPAT_ENCODER, settings.encoder.useCompatSoftware)
            putExtra(CastForegroundService.EXTRA_BITRATE_MBPS, settings.bitrateMbps)
            putExtra(CastForegroundService.EXTRA_PLAYOUT_MS, settings.latency.playoutMs)
            putExtra(CastForegroundService.EXTRA_SINK_LATENCY, settings.latency.sinkMode)
            putExtra(CastForegroundService.EXTRA_INCLUDE_AUDIO, settings.includeAudio)
            putExtra(CastForegroundService.EXTRA_AUDIO_AAC, settings.audioCodec.preferAac)
        }
        ContextCompat.startForegroundService(this, intent)
    }
}
