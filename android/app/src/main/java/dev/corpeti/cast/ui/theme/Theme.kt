package dev.corpeti.cast.ui.theme

import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color

val CorpetiAcidLime = Color(0xFFD4F238)
val CorpetiLiveGreenLight = Color(0xFF1F7A4C)

private val DarkPalette = darkColorScheme(
    primary = Color(0xFFF2F2EE),
    onPrimary = Color(0xFF141413),
    primaryContainer = Color(0xFF2B2B28),
    onPrimaryContainer = Color(0xFFF2F2EE),
    secondary = Color(0xFFD4F238),
    onSecondary = Color(0xFF161615),
    secondaryContainer = Color(0xFF2A2D1E),
    onSecondaryContainer = Color(0xFFD4F238),
    background = Color(0xFF121211),
    onBackground = Color(0xFFF2F2EE),
    surface = Color(0xFF1B1B19),
    onSurface = Color(0xFFF2F2EE),
    surfaceVariant = Color(0xFF242421),
    onSurfaceVariant = Color(0xFFA0A098),
    outline = Color(0xFF33332F),
    outlineVariant = Color(0xFF282825),
    error = Color(0xFFE5534B),
    onError = Color(0xFFFFFFFF),
)

private val LightPalette = lightColorScheme(
    primary = Color(0xFF1F1F1D),
    onPrimary = Color(0xFFF7F7F4),
    primaryContainer = Color(0xFFEAEAE4),
    onPrimaryContainer = Color(0xFF181816),
    secondary = Color(0xFF2E3314),
    onSecondary = Color(0xFFFFFFFF),
    secondaryContainer = Color(0xFFEBF5B8),
    onSecondaryContainer = Color(0xFF1F2408),
    background = Color(0xFFF6F6F3),
    onBackground = Color(0xFF181816),
    surface = Color(0xFFFFFFFF),
    onSurface = Color(0xFF181816),
    surfaceVariant = Color(0xFFEEEEEC),
    onSurfaceVariant = Color(0xFF66665E),
    outline = Color(0xFFD5D5CE),
    outlineVariant = Color(0xFFE6E6E0),
    error = Color(0xFFC9342C),
    onError = Color(0xFFFFFFFF),
)

@Composable
fun CorpetiCastTheme(
    darkTheme: Boolean = isSystemInDarkTheme(),
    content: @Composable () -> Unit,
) {
    MaterialTheme(
        colorScheme = if (darkTheme) DarkPalette else LightPalette,
        content = content,
    )
}
