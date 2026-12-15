package dev.corpeti.cast.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Check
import androidx.compose.material.icons.outlined.Refresh
import androidx.compose.material.icons.outlined.Settings
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SegmentedButton
import androidx.compose.material3.SegmentedButtonDefaults
import androidx.compose.material3.SingleChoiceSegmentedButtonRow
import androidx.compose.material3.Slider
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import dev.corpeti.cast.R
import dev.corpeti.cast.data.AudioCodecOption
import dev.corpeti.cast.data.CastSettings
import dev.corpeti.cast.data.EncoderOption
import dev.corpeti.cast.data.LatencyPreset
import dev.corpeti.cast.data.ResolutionPreset
import dev.corpeti.cast.nativebridge.DiscoveredTv
import dev.corpeti.cast.service.CastUiState
import dev.corpeti.cast.ui.theme.CorpetiAcidLime
import dev.corpeti.cast.ui.theme.CorpetiLiveGreenLight
import kotlin.math.roundToInt

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun CastScreen(
    castState: CastUiState,
    devices: List<DiscoveredTv>,
    selectedDeviceId: String?,
    scanning: Boolean,
    settings: CastSettings,
    onSelectDevice: (DiscoveredTv) -> Unit,
    onScan: () -> Unit,
    onConnectSelected: () -> Unit,
    onConnectDirectIp: (String) -> Unit,
    onDisconnect: () -> Unit,
    onDismissError: () -> Unit,
    onUpdateSettings: (CastSettings) -> Unit,
    mediaState: MediaUiState = MediaUiState(),
    mediaActions: MediaActions = MediaActions(),
) {
    var showSettingsSheet by remember { mutableStateOf(false) }

    val selectedTv = remember(devices, selectedDeviceId) {
        devices.firstOrNull { it.id == selectedDeviceId } ?: devices.firstOrNull()
    }
    val isBusyOrStreaming = castState is CastUiState.Connecting || castState is CastUiState.Streaming

    Scaffold(
        containerColor = MaterialTheme.colorScheme.background,
        topBar = {
            TopAppBar(
                colors = TopAppBarDefaults.topAppBarColors(
                    containerColor = MaterialTheme.colorScheme.background,
                ),
                title = {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Image(
                            painter = painterResource(id = R.drawable.ic_corpeti_cast),
                            contentDescription = "Corpeti Cast",
                            modifier = Modifier.size(28.dp),
                        )
                        Spacer(Modifier.width(10.dp))
                        Text(
                            text = "Corpeti Cast",
                            style = MaterialTheme.typography.titleMedium.copy(
                                fontWeight = FontWeight.SemiBold,
                            ),
                        )
                    }
                },
                actions = {
                    IconButton(onClick = onScan, enabled = !scanning) {
                        if (scanning) {
                            CircularProgressIndicator(
                                modifier = Modifier.size(18.dp),
                                strokeWidth = 2.dp,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        } else {
                            Icon(
                                imageVector = Icons.Outlined.Refresh,
                                contentDescription = "Scan for TVs",
                            )
                        }
                    }
                    IconButton(onClick = { showSettingsSheet = true }) {
                        Icon(
                            imageVector = Icons.Outlined.Settings,
                            contentDescription = "Advanced settings",
                        )
                    }
                },
            )
        },
        bottomBar = {
            Surface(
                color = MaterialTheme.colorScheme.background,
            ) {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .navigationBarsPadding()
                        .padding(horizontal = 20.dp, vertical = 16.dp),
                ) {
                    if (isBusyOrStreaming) {
                        OutlinedButton(
                            onClick = onDisconnect,
                            modifier = Modifier
                                .fillMaxWidth()
                                .height(50.dp),
                            shape = RoundedCornerShape(12.dp),
                            border = BorderStroke(1.dp, MaterialTheme.colorScheme.outline),
                        ) {
                            Text(
                                text = if (castState is CastUiState.Connecting) "Cancel" else "Disconnect",
                                fontWeight = FontWeight.SemiBold,
                            )
                        }
                    } else {
                        Button(
                            onClick = onConnectSelected,
                            enabled = selectedTv != null,
                            modifier = Modifier
                                .fillMaxWidth()
                                .height(50.dp),
                            shape = RoundedCornerShape(12.dp),
                            colors = ButtonDefaults.buttonColors(
                                containerColor = MaterialTheme.colorScheme.primary,
                                contentColor = MaterialTheme.colorScheme.onPrimary,
                            ),
                        ) {
                            Text(
                                text = "Connect",
                                fontWeight = FontWeight.SemiBold,
                            )
                        }
                    }
                }
            }
        },
    ) { innerPadding ->
        Column(
            modifier = Modifier
                .fillMaxSize()
                .padding(innerPadding)
                .verticalScroll(rememberScrollState())
                .padding(horizontal = 20.dp),
        ) {
            mediaState.playback?.let { pb ->
                NowPlayingCard(pb, mediaActions)
                Spacer(Modifier.height(16.dp))
            }

            // Active status card (only shown when connecting, streaming, or error)
            when (castState) {
                is CastUiState.Idle -> Unit
                is CastUiState.Connecting -> {
                    StatusCard(
                        title = castState.deviceName,
                        subtitle = castState.detail,
                        isConnecting = true,
                        isError = false,
                        onDismiss = null,
                    )
                    Spacer(Modifier.height(16.dp))
                }

                is CastUiState.Streaming -> {
                    val liveLine = buildString {
                        append(castState.resolutionLabel)
                        append(" · ")
                        append(castState.codecLabel)
                        val st = castState.stats
                        if (st != null && st.fps > 0.5) {
                            append(String.format(" · %.0f fps · %.1f Mbps", st.fps, st.videoBitrateKbps / 1000.0))
                            if (castState.audioActive && st.audioBitrateKbps > 1.0) {
                                append(String.format(" · Audio %.0f kbps", st.audioBitrateKbps))
                            }
                        }
                    }
                    StatusCard(
                        title = castState.deviceName,
                        subtitle = liveLine,
                        isConnecting = false,
                        isError = false,
                        onDismiss = null,
                    )
                    Spacer(Modifier.height(16.dp))
                }

                is CastUiState.Error -> {
                    StatusCard(
                        title = "Connection error",
                        subtitle = castState.message,
                        isConnecting = false,
                        isError = true,
                        onDismiss = onDismissError,
                    )
                    Spacer(Modifier.height(16.dp))
                }
            }

            // Section header
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = 4.dp, vertical = 6.dp),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text(
                    text = "DEVICES",
                    style = MaterialTheme.typography.labelSmall.copy(
                        letterSpacing = 0.8.sp,
                        fontWeight = FontWeight.Medium,
                    ),
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                Text(
                    text = "${settings.resolution.label} · ${settings.latency.shortLabel} · ${settings.bitrateMbps} Mbps",
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }

            // Discovered TVs card
            Surface(
                modifier = Modifier.fillMaxWidth(),
                shape = RoundedCornerShape(14.dp),
                color = MaterialTheme.colorScheme.surface,
                border = BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
            ) {
                if (devices.isEmpty()) {
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(horizontal = 24.dp, vertical = 36.dp),
                        horizontalAlignment = Alignment.CenterHorizontally,
                    ) {
                        Icon(
                            painter = painterResource(id = R.drawable.ic_tv_outline),
                            contentDescription = null,
                            modifier = Modifier.size(32.dp),
                            tint = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                        Spacer(Modifier.height(12.dp))
                        Text(
                            text = if (scanning) "Searching Wi-Fi for TVs…" else "No TVs found on Wi-Fi",
                            style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.Medium),
                            color = MaterialTheme.colorScheme.onSurface,
                        )
                        Spacer(Modifier.height(4.dp))
                        Text(
                            text = "Make sure your TV is on the same Wi-Fi network, or connect directly by IP.",
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                        Spacer(Modifier.height(14.dp))
                        TextButton(onClick = { showSettingsSheet = true }) {
                            Text("Enter IP manually")
                        }
                    }
                } else {
                    Column(modifier = Modifier.fillMaxWidth()) {
                        devices.forEachIndexed { index, tv ->
                            val isSelected = selectedTv?.id == tv.id
                            DeviceRow(
                                tv = tv,
                                selected = isSelected,
                                onClick = { onSelectDevice(tv) },
                            )
                            if (index < devices.lastIndex) {
                                HorizontalDivider(
                                    modifier = Modifier.padding(start = 56.dp),
                                    color = MaterialTheme.colorScheme.outlineVariant,
                                )
                            }
                        }
                    }
                }
            }

            Spacer(Modifier.height(20.dp))
            PlayFileSection(mediaState, mediaActions, scanning)
            Spacer(Modifier.height(16.dp))
            BoostStreamSection(mediaState, mediaActions)
        }
    }

    if (showSettingsSheet) {
        val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
        ModalBottomSheet(
            onDismissRequest = { showSettingsSheet = false },
            sheetState = sheetState,
            containerColor = MaterialTheme.colorScheme.surface,
        ) {
            AdvancedSettingsSheet(
                settings = settings,
                onUpdateSettings = onUpdateSettings,
                onConnectDirectIp = { ip ->
                    showSettingsSheet = false
                    onConnectDirectIp(ip)
                },
            )
        }
    }
}

@Composable
private fun StatusCard(
    title: String,
    subtitle: String,
    isConnecting: Boolean,
    isError: Boolean,
    onDismiss: (() -> Unit)?,
) {
    val dotColor = when {
        isError -> MaterialTheme.colorScheme.error
        isSystemInDarkTheme() -> CorpetiAcidLime
        else -> CorpetiLiveGreenLight
    }

    Surface(
        modifier = Modifier.fillMaxWidth(),
        shape = RoundedCornerShape(14.dp),
        color = MaterialTheme.colorScheme.surface,
        border = BorderStroke(
            width = 1.dp,
            color = if (isError) MaterialTheme.colorScheme.error.copy(alpha = 0.5f)
            else MaterialTheme.colorScheme.outlineVariant,
        ),
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(horizontal = 16.dp, vertical = 14.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            if (isConnecting) {
                CircularProgressIndicator(
                    modifier = Modifier.size(16.dp),
                    strokeWidth = 2.dp,
                    color = MaterialTheme.colorScheme.onSurface,
                )
            } else {
                Box(
                    modifier = Modifier
                        .size(10.dp)
                        .clip(CircleShape)
                        .background(dotColor),
                )
            }
            Spacer(Modifier.width(12.dp))
            Column(modifier = Modifier.weight(1f)) {
                Text(
                    text = title,
                    style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.SemiBold),
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                Spacer(Modifier.height(2.dp))
                Text(
                    text = subtitle,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            if (onDismiss != null) {
                TextButton(onClick = onDismiss) {
                    Text("Dismiss")
                }
            }
        }
    }
}

@Composable
private fun DeviceRow(
    tv: DiscoveredTv,
    selected: Boolean,
    onClick: () -> Unit,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .clickable(onClick = onClick)
            .padding(horizontal = 16.dp, vertical = 14.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(
            painter = painterResource(id = R.drawable.ic_tv_outline),
            contentDescription = null,
            modifier = Modifier.size(22.dp),
            tint = if (selected) MaterialTheme.colorScheme.onSurface else MaterialTheme.colorScheme.onSurfaceVariant,
        )
        Spacer(Modifier.width(16.dp))
        Column(modifier = Modifier.weight(1f)) {
            Text(
                text = tv.name,
                style = MaterialTheme.typography.bodyMedium.copy(
                    fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Normal,
                ),
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            Spacer(Modifier.height(2.dp))
            val subtitle = when {
                tv.isChromecast && tv.source == "Saved" -> "${tv.ip} · Chromecast (Saved)"
                else -> "${tv.ip} · ${tv.source}"
            }
            Text(
                text = subtitle,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                maxLines = 1,
            )
        }
        if (selected) {
            Icon(
                imageVector = Icons.Outlined.Check,
                contentDescription = "Selected",
                modifier = Modifier.size(20.dp),
                tint = MaterialTheme.colorScheme.onSurface,
            )
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun AdvancedSettingsSheet(
    settings: CastSettings,
    onUpdateSettings: (CastSettings) -> Unit,
    onConnectDirectIp: (String) -> Unit,
) {
    var directIpText by remember(settings.lastDirectAddress) {
        mutableStateOf(settings.lastDirectAddress)
    }

    Column(
        modifier = Modifier
            .fillMaxWidth()
            .verticalScroll(rememberScrollState())
            .navigationBarsPadding()
            .padding(horizontal = 20.dp)
            .padding(bottom = 24.dp),
    ) {
        Text(
            text = "Advanced Settings",
            style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
        )
        Spacer(Modifier.height(18.dp))

        // Latency preset
        SettingLabel("Latency Mode")
        SingleChoiceSegmentedButtonRow(modifier = Modifier.fillMaxWidth()) {
            LatencyPreset.entries.forEachIndexed { idx, preset ->
                SegmentedButton(
                    selected = settings.latency == preset,
                    onClick = { onUpdateSettings(settings.copy(latency = preset)) },
                    shape = SegmentedButtonDefaults.itemShape(idx, LatencyPreset.entries.size),
                    label = { Text(preset.shortLabel) },
                )
            }
        }
        Spacer(Modifier.height(16.dp))

        // Resolution
        SettingLabel("Resolution")
        SingleChoiceSegmentedButtonRow(modifier = Modifier.fillMaxWidth()) {
            ResolutionPreset.entries.forEachIndexed { idx, preset ->
                SegmentedButton(
                    selected = settings.resolution == preset,
                    onClick = { onUpdateSettings(settings.copy(resolution = preset)) },
                    shape = SegmentedButtonDefaults.itemShape(idx, ResolutionPreset.entries.size),
                    label = { Text(preset.label) },
                )
            }
        }
        Spacer(Modifier.height(16.dp))

        // Video encoder (Hardware vs OpenH264 standard compatibility mode for strict TV decoders)
        SettingLabel("Video Encoder")
        SingleChoiceSegmentedButtonRow(modifier = Modifier.fillMaxWidth()) {
            EncoderOption.entries.forEachIndexed { idx, option ->
                SegmentedButton(
                    selected = settings.encoder == option,
                    onClick = { onUpdateSettings(settings.copy(encoder = option)) },
                    shape = SegmentedButtonDefaults.itemShape(idx, EncoderOption.entries.size),
                    label = { Text(option.label) },
                )
            }
        }
        Spacer(Modifier.height(16.dp))

        // Bitrate
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            SettingLabel("Target Bitrate", bottomPadding = 0)
            Text(
                text = "${settings.bitrateMbps} Mbps",
                style = MaterialTheme.typography.bodySmall.copy(fontWeight = FontWeight.Medium),
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        Slider(
            value = settings.bitrateMbps.toFloat(),
            onValueChange = { onUpdateSettings(settings.copy(bitrateMbps = it.roundToInt())) },
            valueRange = 4f..24f,
            steps = 9,
        )
        Spacer(Modifier.height(8.dp))

        // Audio toggle
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .padding(vertical = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Column(modifier = Modifier.weight(1f)) {
                Text(
                    text = "Include device audio",
                    style = MaterialTheme.typography.bodyMedium.copy(fontWeight = FontWeight.Medium),
                )
                Text(
                    text = if (settings.audioCodec == AudioCodecOption.AAC) "AAC-LC 192 kbps · smooth Wi-Fi" else "48 kHz LPCM · 0 ms uncompressed",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            Switch(
                checked = settings.includeAudio,
                onCheckedChange = { onUpdateSettings(settings.copy(includeAudio = it)) },
            )
        }
        if (settings.includeAudio) {
            Spacer(Modifier.height(10.dp))
            SettingLabel("Audio Codec")
            SingleChoiceSegmentedButtonRow(modifier = Modifier.fillMaxWidth()) {
                AudioCodecOption.entries.forEachIndexed { idx, option ->
                    SegmentedButton(
                        selected = settings.audioCodec == option,
                        onClick = { onUpdateSettings(settings.copy(audioCodec = option)) },
                        shape = SegmentedButtonDefaults.itemShape(idx, AudioCodecOption.entries.size),
                        label = { Text(option.label) },
                    )
                }
            }
        }

        Spacer(Modifier.height(14.dp))
        HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)
        Spacer(Modifier.height(14.dp))

        // Direct IP fallback
        SettingLabel("Direct IP (optional)")
        Row(
            modifier = Modifier.fillMaxWidth(),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            OutlinedTextField(
                value = directIpText,
                onValueChange = { directIpText = it },
                placeholder = { Text("192.168.0.210 or 192.168.0.215:8009") },
                singleLine = true,
                modifier = Modifier.weight(1f),
                shape = RoundedCornerShape(10.dp),
                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Go),
                keyboardActions = KeyboardActions(
                    onGo = {
                        if (directIpText.isNotBlank()) onConnectDirectIp(directIpText.trim())
                    }
                ),
            )
            Spacer(Modifier.width(10.dp))
            Button(
                onClick = { onConnectDirectIp(directIpText.trim()) },
                enabled = directIpText.isNotBlank(),
                modifier = Modifier.height(54.dp),
                shape = RoundedCornerShape(10.dp),
            ) {
                Text("Connect")
            }
        }
    }
}

@Composable
private fun SettingLabel(text: String, bottomPadding: Int = 6) {
    Text(
        text = text,
        style = MaterialTheme.typography.labelMedium.copy(fontWeight = FontWeight.Medium),
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        modifier = Modifier.padding(bottom = bottomPadding.dp),
    )
}
