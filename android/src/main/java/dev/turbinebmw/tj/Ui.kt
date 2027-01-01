package dev.turbinebmw.tj

import androidx.compose.foundation.background
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.List
import androidx.compose.material.icons.filled.*
import androidx.compose.material3.*
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import org.json.JSONObject


fun eventLabel(kind: String) = when (kind) {
    "question" -> "Has a question"
    "approval" -> "Needs approval"
    "plan" -> "Plan ready"
    "input" -> "Needs input"
    "finished" -> "Finished"
    "stopped" -> "Stopped"
    else -> kind.replaceFirstChar { it.uppercase() }
}

/** The colored circle in front of a thread: what it wants, whether it runs, or its agent. */
@Composable
fun ThreadBadge(t: JSONObject, size: Dp = 40.dp) {
    val s = MaterialTheme.colorScheme
    val kind = t.optJSONObject("event")?.optString("kind")
    val (background, foreground) = when {
        kind in waiting -> s.tertiaryContainer to s.onTertiaryContainer
        kind == "stopped" -> s.errorContainer to s.onErrorContainer
        kind == "finished" -> s.primaryContainer to s.onPrimaryContainer
        else -> s.surfaceContainerHighest to s.onSurfaceVariant
    }
    Box(Modifier.size(size).clip(CircleShape).background(background), contentAlignment = Alignment.Center) {
        val icon = when (kind) {
            "approval" -> Icons.Filled.Lock
            "plan" -> Icons.AutoMirrored.Filled.List
            "input" -> Icons.Filled.Edit
            "finished" -> Icons.Filled.Check
            "stopped" -> Icons.Filled.Warning
            else -> null
        }
        when {
            icon != null -> Icon(icon, null, tint = foreground, modifier = Modifier.size(size / 2))
            kind == "question" -> Text("?", color = foreground, fontWeight = FontWeight.Bold,
                style = MaterialTheme.typography.titleMedium)
            t.optBoolean("busy") -> CircularProgressIndicator(Modifier.size(size / 2), strokeWidth = 2.dp, color = s.primary)
            else -> Text(t.optString("agent").take(1).uppercase(), color = foreground,
                style = MaterialTheme.typography.titleSmall, fontWeight = FontWeight.SemiBold)
        }
    }
}

@Composable
fun StatusDot(online: Boolean, connecting: Boolean = false) {
    if (connecting) { CircularProgressIndicator(Modifier.size(14.dp), strokeWidth = 2.dp); return }
    val color = if (online) Color(0xFF2E9E5B) else MaterialTheme.colorScheme.error
    Box(Modifier.size(10.dp).clip(CircleShape).background(color))
}

@Composable
fun SectionHeader(text: String, modifier: Modifier = Modifier) {
    Text(text, style = MaterialTheme.typography.titleSmall, color = MaterialTheme.colorScheme.primary,
        modifier = modifier.padding(start = 4.dp, top = 16.dp, bottom = 4.dp))
}

/** A square stop glyph; the core icon set has none. */
@Composable
fun StopGlyph(color: Color = LocalContentColor.current) {
    Box(Modifier.size(14.dp).clip(RoundedCornerShape(2.dp)).background(color))
}

@Composable
fun EmptyState(title: String, body: String, modifier: Modifier = Modifier, action: @Composable () -> Unit = {}) {
    Column(modifier.fillMaxWidth().padding(32.dp), horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(12.dp)) {
        Text(title, style = MaterialTheme.typography.titleLarge)
        Text(body, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant,
            textAlign = androidx.compose.ui.text.style.TextAlign.Center)
        action()
    }
}

/** A transparent list item, for use inside cards. */
@Composable
fun listColors() = ListItemDefaults.colors(containerColor = Color.Transparent)
