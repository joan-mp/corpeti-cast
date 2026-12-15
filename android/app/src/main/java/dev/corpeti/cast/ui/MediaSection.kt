package dev.corpeti.cast.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.ArrowDropDown
import androidx.compose.material.icons.outlined.Check
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Slider
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import dev.corpeti.cast.R
import dev.corpeti.cast.nativebridge.BoostableStream
import dev.corpeti.cast.nativebridge.MediaPlayback
import dev.corpeti.cast.nativebridge.MediaRenderer
import dev.corpeti.cast.service.PickedMedia

/** Everything the media cards show. */
data class MediaUiState(
    val playback: MediaPlayback? = null,
    val renderers: List<MediaRenderer> = emptyList(),
    val selectedRenderer: MediaRenderer? = null,
    val pending: PickedMedia? = null,
    val error: String? = null,
    /** Id of the Chromecast being boosted right now, if any. */
    val boostingId: String? = null,
    /** Chromecasts another app is casting a stream to that a boost would improve. */
    val boostable: List<BoostableStream> = emptyList(),
    val boostError: String? = null,
)

class MediaActions(
    val onPickFile: () -> Unit = {},
    val onPlayPending: () -> Unit = {},
    val onDismissPending: () -> Unit = {},
    val onSelectRenderer: (MediaRenderer) -> Unit = {},
    val onPause: () -> Unit = {},
    val onResume: () -> Unit = {},
    val onStop: () -> Unit = {},
    val onSeek: (Long) -> Unit = {},
    val onChooseSubtitles: () -> Unit = {},
    val onRemoveSubtitles: () -> Unit = {},
    val onBoostChromecast: (MediaRenderer) -> Unit = {},
    val onDismissBoostError: () -> Unit = {},
    val onDismissError: () -> Unit = {},
)

private fun fmtTime(secs: Long?): String {
    val s = secs ?: return "--:--"
    val h = s / 3600
    val m = (s % 3600) / 60
    val sec = s % 60
    return if (h > 0) "%d:%02d:%02d".format(h, m, sec) else "%d:%02d".format(m, sec)
}

@Composable
private fun CardSurface(content: @Composable () -> Unit) {
    Surface(
        modifier = Modifier.fillMaxWidth(),
        shape = RoundedCornerShape(14.dp),
        color = MaterialTheme.colorScheme.surface,
        border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
        content = content,
    )
}

@Composable
fun NowPlayingCard(pb: MediaPlayback, actions: MediaActions) {
    val where = pb.rendererName ?: "TV"
    val starting = pb.state == null || pb.state == "transitioning" || pb.state == "stopped" ||
        pb.state == "no_media_present" || pb.state == "unknown"
    val isVideo = pb.mime?.startsWith("video/") == true
    val isStream = pb.mime?.contains("mpegurl", ignoreCase = true) == true
    CardSurface {
        Column(Modifier.padding(horizontal = 16.dp, vertical = 12.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                Icon(
                    painter = painterResource(R.drawable.ic_media_file),
                    contentDescription = null,
                    modifier = Modifier.size(22.dp),
                    tint = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Spacer(Modifier.width(12.dp))
                Column(Modifier.weight(1f)) {
                    Text(
                        text = pb.title ?: "Playing",
                        style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.SemiBold),
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    Text(
                        text = when {
                            pb.error != null -> "$where is not answering"
                            pb.state == "paused" -> "Paused on $where"
                            starting -> "Starting on $where…"
                            isStream && pb.durationSecs == null -> "Live on $where"
                            else -> "Playing on $where"
                        },
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
                if (starting) {
                    CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp)
                    Spacer(Modifier.width(8.dp))
                } else {
                    IconButton(onClick = if (pb.state == "paused") actions.onResume else actions.onPause) {
                        Icon(
                            painter = painterResource(
                                if (pb.state == "paused") R.drawable.ic_media_play else R.drawable.ic_media_pause
                            ),
                            contentDescription = if (pb.state == "paused") "Play" else "Pause",
                        )
                    }
                }
                IconButton(onClick = actions.onStop) {
                    Icon(painter = painterResource(R.drawable.ic_media_stop), contentDescription = "Stop")
                }
            }

            val duration = pb.durationSecs ?: 0
            if (duration > 0) {
                var dragging by remember { mutableStateOf<Float?>(null) }
                val position = (pb.positionSecs ?: 0).coerceIn(0, duration).toFloat()
                Slider(
                    value = dragging ?: position,
                    onValueChange = { dragging = it },
                    onValueChangeFinished = {
                        dragging?.let { actions.onSeek(it.toLong()) }
                        dragging = null
                    },
                    valueRange = 0f..duration.toFloat(),
                    enabled = !starting,
                )
                Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
                    Text(
                        fmtTime((dragging ?: position).toLong()),
                        style = MaterialTheme.typography.labelSmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    Text(
                        fmtTime(duration),
                        style = MaterialTheme.typography.labelSmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }

            if (isVideo) {
                HorizontalDivider(Modifier.padding(vertical = 8.dp), color = MaterialTheme.colorScheme.outlineVariant)
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Icon(
                        painter = painterResource(R.drawable.ic_media_subtitles),
                        contentDescription = null,
                        modifier = Modifier.size(20.dp),
                        tint = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                    Spacer(Modifier.width(12.dp))
                    Text(
                        text = pb.subtitle ?: "No subtitle file",
                        style = MaterialTheme.typography.bodySmall,
                        modifier = Modifier.weight(1f),
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                    if (pb.subtitle != null) {
                        TextButton(onClick = actions.onRemoveSubtitles, enabled = !starting) { Text("Remove") }
                    }
                    TextButton(onClick = actions.onChooseSubtitles, enabled = !starting) {
                        Text(if (pb.subtitle != null) "Change" else "Add…")
                    }
                }
                Text(
                    text = "Audio and subtitle tracks inside the file: choose them with the TV remote.",
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
    }
}

@Composable
fun PlayFileSection(state: MediaUiState, actions: MediaActions, scanning: Boolean) {
    Text(
        text = "PLAY A FILE",
        modifier = Modifier.padding(horizontal = 4.dp, vertical = 6.dp),
        style = MaterialTheme.typography.labelSmall.copy(letterSpacing = 0.8.sp, fontWeight = FontWeight.Medium),
        color = MaterialTheme.colorScheme.onSurfaceVariant,
    )
    CardSurface {
        Column(Modifier.padding(horizontal = 16.dp, vertical = 12.dp)) {
            Text(
                text = "Videos, music and photos play on the TV or speaker itself, at full quality. Its remote works too.",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            Spacer(Modifier.height(10.dp))
            val selected = state.selectedRenderer
            if (state.renderers.isEmpty()) {
                Text(
                    text = if (scanning) "Searching for TVs and speakers…" else "No TVs or speakers that play files found",
                    style = MaterialTheme.typography.bodyMedium,
                )
            } else {
                var open by remember { mutableStateOf(false) }
                Box {
                    Row(
                        Modifier.fillMaxWidth(),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Column(Modifier.weight(1f)) {
                            Text("Play on", style = MaterialTheme.typography.labelSmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                            Text(
                                selected?.name ?: "Choose…",
                                style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.Medium),
                                maxLines = 1,
                                overflow = TextOverflow.Ellipsis,
                            )
                            selected?.let {
                                Text(it.capabilities, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                            }
                        }
                        if (state.renderers.size > 1) {
                            IconButton(onClick = { open = true }) {
                                Icon(Icons.Outlined.ArrowDropDown, contentDescription = "Choose where to play")
                            }
                        }
                    }
                    DropdownMenu(expanded = open, onDismissRequest = { open = false }) {
                        state.renderers.forEach { r ->
                            DropdownMenuItem(
                                text = {
                                    Column {
                                        Text(r.name)
                                        Text(r.capabilities, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                                    }
                                },
                                trailingIcon = {
                                    if (r.id == selected?.id) Icon(Icons.Outlined.Check, contentDescription = null)
                                },
                                onClick = {
                                    open = false
                                    actions.onSelectRenderer(r)
                                },
                            )
                        }
                    }
                }
            }

            state.pending?.let { p ->
                Spacer(Modifier.height(10.dp))
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Text(
                        p.name,
                        style = MaterialTheme.typography.bodySmall,
                        modifier = Modifier.weight(1f),
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                    TextButton(onClick = actions.onDismissPending) { Text("Cancel") }
                    Button(
                        onClick = actions.onPlayPending,
                        enabled = selected?.playsKindOf(p.mime) == true,
                    ) { Text("Play") }
                }
                if (selected != null && !selected.playsKindOf(p.mime)) {
                    Text(
                        "${selected.name} cannot play this kind of file. Choose another player above.",
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.error,
                    )
                }
            }

            Spacer(Modifier.height(10.dp))
            OutlinedButton(
                onClick = actions.onPickFile,
                enabled = state.renderers.isNotEmpty(),
                modifier = Modifier.fillMaxWidth(),
                shape = RoundedCornerShape(12.dp),
            ) {
                Text("Choose a video, song or photo")
            }

            state.error?.let { err ->
                Spacer(Modifier.height(8.dp))
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Text(
                        err,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.error,
                        modifier = Modifier.weight(1f),
                    )
                    TextButton(onClick = actions.onDismissError) { Text("Dismiss") }
                }
            }
        }
    }
}

/**
 * Boosts what another app (3Cat, live TV...) is casting to a Chromecast: the Chromecast is
 * locked to the best quality the stream offers. Shown only while there is such a stream
 * that is not boosted yet (or a boost is running or just failed).
 */
@Composable
fun BoostStreamSection(state: MediaUiState, actions: MediaActions) {
    val chromecasts = state.renderers.filter { it.isChromecast && it.playsVideo }
    val boostingRenderer = chromecasts.firstOrNull { it.id == state.boostingId }
    val rows = state.boostable.mapNotNull { b -> chromecasts.firstOrNull { it.id == b.rendererId }?.let { it to b } }
    if (rows.isEmpty() && boostingRenderer == null && state.boostError == null) return
    Text(
        text = "BOOST A STREAM",
        modifier = Modifier.padding(horizontal = 4.dp, vertical = 6.dp),
        style = MaterialTheme.typography.labelSmall.copy(letterSpacing = 0.8.sp, fontWeight = FontWeight.Medium),
        color = MaterialTheme.colorScheme.onSurfaceVariant,
    )
    CardSurface {
        Column(Modifier.padding(horizontal = 16.dp, vertical = 12.dp)) {
            Text(
                text = "Plays what another app is casting at the best quality the stream offers.",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            boostingRenderer?.takeIf { r -> rows.none { it.first.id == r.id } }?.let { r ->
                Spacer(Modifier.height(10.dp))
                OutlinedButton(
                    onClick = {},
                    enabled = false,
                    modifier = Modifier.fillMaxWidth(),
                    shape = RoundedCornerShape(12.dp),
                ) {
                    CircularProgressIndicator(Modifier.size(16.dp), strokeWidth = 2.dp)
                    Spacer(Modifier.width(8.dp))
                    Text("Boosting ${r.name} stream…")
                }
            }
            rows.forEach { (r, b) ->
                Spacer(Modifier.height(10.dp))
                OutlinedButton(
                    onClick = { actions.onBoostChromecast(r) },
                    enabled = state.boostingId == null,
                    modifier = Modifier.fillMaxWidth(),
                    shape = RoundedCornerShape(12.dp),
                ) {
                    if (state.boostingId == r.id) {
                        CircularProgressIndicator(Modifier.size(16.dp), strokeWidth = 2.dp)
                        Spacer(Modifier.width(8.dp))
                        Text("Boosting ${r.name} stream…")
                    } else {
                        Text("Boost ${r.name} stream")
                    }
                }
                Text(
                    text = listOfNotNull(
                        b.title,
                        b.currentResolution?.let { "now $it" },
                        "best ${b.bestResolution}",
                    ).joinToString(" · "),
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.padding(top = 4.dp, start = 2.dp),
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            state.boostError?.let { err ->
                Spacer(Modifier.height(8.dp))
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Text(
                        err,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.error,
                        modifier = Modifier.weight(1f),
                    )
                    TextButton(onClick = actions.onDismissBoostError) { Text("Dismiss") }
                }
            }
        }
    }
    Spacer(Modifier.height(16.dp))
}
