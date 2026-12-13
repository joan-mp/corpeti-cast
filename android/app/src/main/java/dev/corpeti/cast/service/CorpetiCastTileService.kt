package dev.corpeti.cast.service

import android.annotation.SuppressLint
import android.app.PendingIntent
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.os.Build
import android.service.quicksettings.Tile
import android.service.quicksettings.TileService
import dev.corpeti.cast.MainActivity

/**
 * Android Quick Settings tile ("Corpeti Cast") providing one-tap status and disconnect
 * from the notification shade while using any app (mirroring the Linux GNOME Quick Settings toggle).
 */
class CorpetiCastTileService : TileService() {

    override fun onStartListening() {
        super.onStartListening()
        syncTile()
    }

    @SuppressLint("StartActivityAndCollapseDeprecated")
    override fun onClick() {
        super.onClick()
        when (CastForegroundService.state.value) {
            is CastUiState.Connecting, is CastUiState.Streaming -> {
                val stopIntent = Intent(this, CastForegroundService::class.java).apply {
                    action = CastForegroundService.ACTION_STOP
                }
                startService(stopIntent)
                syncTile()
            }

            else -> {
                val launch = Intent(this, MainActivity::class.java).apply {
                    addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP)
                }
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
                    val pi = PendingIntent.getActivity(
                        this,
                        2042,
                        launch,
                        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
                    )
                    startActivityAndCollapse(pi)
                } else {
                    @Suppress("DEPRECATION")
                    startActivityAndCollapse(launch)
                }
            }
        }
    }

    private fun syncTile() {
        val tile = qsTile ?: return
        when (val st = CastForegroundService.state.value) {
            is CastUiState.Streaming -> {
                tile.state = Tile.STATE_ACTIVE
                tile.label = "Corpeti Cast"
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    tile.subtitle = st.deviceName
                }
            }

            is CastUiState.Connecting -> {
                tile.state = Tile.STATE_ACTIVE
                tile.label = "Corpeti Cast"
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    tile.subtitle = "Connecting…"
                }
            }

            else -> {
                tile.state = Tile.STATE_INACTIVE
                tile.label = "Corpeti Cast"
                if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                    tile.subtitle = "Off"
                }
            }
        }
        tile.updateTile()
    }

    companion object {
        fun requestUpdate(context: Context) {
            runCatching {
                requestListeningState(
                    context.applicationContext,
                    ComponentName(context.applicationContext, CorpetiCastTileService::class.java),
                )
            }
        }
    }
}
