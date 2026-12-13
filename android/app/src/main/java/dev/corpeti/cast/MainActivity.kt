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
import androidx.lifecycle.lifecycleScope
import dev.corpeti.cast.data.CastSettings
import dev.corpeti.cast.data.CastSettingsStore
import dev.corpeti.cast.discovery.TvDiscoveryManager
import dev.corpeti.cast.nativebridge.DiscoveredTv
import dev.corpeti.cast.service.CastForegroundService
import dev.corpeti.cast.service.CastUiState
import dev.corpeti.cast.ui.CastScreen
import dev.corpeti.cast.ui.theme.CorpetiCastTheme

class MainActivity : ComponentActivity() {

    private lateinit var settingsStore: CastSettingsStore
    private lateinit var discovery: TvDiscoveryManager

    private var settings by mutableStateOf(CastSettings())
    private var selectedDeviceId by mutableStateOf<String?>(null)
    private var pendingTarget: DiscoveredTv? = null
    private var startingCast = false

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

        setContent {
            CorpetiCastTheme {
                val castState by CastForegroundService.state.collectAsState()
                val devices by discovery.devices.collectAsState()
                val scanning by discovery.scanning.collectAsState()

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
                )
            }
        }

        discovery.startScan()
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
