package dev.turbinebmw.tj

import android.provider.Settings
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ColorFilter
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.delay
import org.json.JSONObject

/** What the thread is up to. News that was looked at, here or on the computer, is none. */
fun poseOf(t: JSONObject, seen: Set<String>): Pose {
    val event = t.optJSONObject("event")
    val kind = event?.optString("kind")
    val news = event != null && event.optString("key") !in seen && t.optBoolean("unseen", true)
    return when {
        kind in waiting -> Pose.Asking
        t.optBoolean("busy") -> Pose.Working
        kind == "finished" && news -> Pose.Done
        kind == "stopped" && news -> Pose.Stopped
        t.optBoolean("background") -> Pose.Background
        else -> Pose.Idle
    }
}

/** The state in words, or null for a thread with nothing going on. */
fun poseLabel(pose: Pose, t: JSONObject): String? = when (pose) {
    Pose.Idle -> null
    Pose.Working -> "Running"
    Pose.Background -> "Running in the background"
    else -> t.optJSONObject("event")?.optString("kind")?.let(::eventLabel)
}

@Composable
fun poseColor(pose: Pose): Color = when (pose) {
    Pose.Working -> MaterialTheme.colorScheme.primary
    Pose.Asking -> warningColor()
    Pose.Done -> successColor()
    Pose.Stopped -> MaterialTheme.colorScheme.error
    else -> MaterialTheme.colorScheme.onSurfaceVariant
}

/** Each agent's mark, and whether it is drawn in the text's color. */
private fun mark(agent: String): Pair<Int, Boolean>? = when (agent) {
    "Claude" -> R.drawable.agent_claude to false
    "Codex" -> R.drawable.agent_codex to true
    "OpenCode" -> R.drawable.agent_opencode to true
    "Cursor" -> R.drawable.agent_cursor to true
    "Grok" -> R.drawable.agent_grok to true
    "Pi" -> R.drawable.agent_pi to true
    "Kiro" -> R.drawable.agent_kiro to false
    "Muse Code" -> R.drawable.agent_muse to false
    "fx" -> R.drawable.agent_fx to true
    "Antigravity" -> R.drawable.agent_antigravity to false
    else -> null
}

/** Counts seconds while [on], in step everywhere. Stays at 0 when animations are turned off. */
@Composable
private fun beat(on: Boolean): Long {
    val context = LocalContext.current
    val moving = on && remember { Settings.Global.getFloat(context.contentResolver, Settings.Global.ANIMATOR_DURATION_SCALE, 1f) > 0f }
    val step by produceState(0L, moving) {
        if (!moving) value = 0
        while (moving) {
            val now = System.currentTimeMillis()
            value = now / 1000
            delay(1000 - now % 1000)
        }
    }
    return step
}

/** An agent's logo; its first letter for one this version of the app doesn't know. */
@Composable
fun AgentLogo(agent: String, size: Dp, tint: Color = MaterialTheme.colorScheme.onSurface, modifier: Modifier = Modifier) {
    val (picture, mono) = mark(agent) ?: return Text(agent.take(1).uppercase(), modifier, color = tint,
        style = MaterialTheme.typography.titleSmall, fontWeight = FontWeight.SemiBold)
    Image(painterResource(picture), null, modifier.size(size), colorFilter = if (mono) ColorFilter.tint(tint) else null)
}

/** The thread's agent and what it is up to. Clawd acts it out for Claude; other logos pulse or get a badge. */
@Composable
fun ThreadBadge(t: JSONObject, size: Dp = 40.dp) {
    val seen by Hosts.seen.collectAsState()
    val pose = poseOf(t, seen)
    val agent = t.optString("agent")
    val color = poseColor(pose)
    val says = listOfNotNull(agent, poseLabel(pose, t)).joinToString(", ")
    Box(Modifier.size(size).semantics { contentDescription = says }, contentAlignment = Alignment.Center) {
        val step = beat(pose.moves)
        if (agent == "Claude") return@Box Clawd(pose, step, color, Modifier.size(size))
        val working = pose == Pose.Working
        AgentLogo(agent, size * 0.65f, if (working) color else MaterialTheme.colorScheme.onSurface,
            Modifier.alpha(if (working && step % 2 == 1L) 0.52f else 1f))
        val sign = when (pose) { Pose.Asking -> "?"; Pose.Done -> ""; Pose.Stopped -> "!"; else -> return@Box }
        Box(Modifier.align(Alignment.BottomEnd).size(size * 0.4f).clip(CircleShape).background(color), contentAlignment = Alignment.Center) {
            val ink = MaterialTheme.colorScheme.surface
            if (pose == Pose.Done) Icon(Lucide["check"], null, Modifier.size(size * 0.28f), tint = ink)
            // Sized by the badge, whatever the phone's font size.
            else Text(sign, color = ink, fontWeight = FontWeight.Bold, style = with(LocalDensity.current) {
                TextStyle(fontSize = (size * 0.28f).toSp(), lineHeight = (size * 0.28f).toSp())
            })
        }
    }
}

/** Three dots, a different one big each second, for a call that runs. */
@Composable
fun Dots(color: Color, modifier: Modifier = Modifier) {
    val big = (beat(true) % 3).toInt()
    Row(modifier.semantics { contentDescription = "Running" }, verticalAlignment = Alignment.CenterVertically) {
        for (i in 0..2) Box(Modifier.size(7.dp), contentAlignment = Alignment.Center) {
            Box(Modifier.size(if (i == big) 6.dp else 3.5.dp).clip(CircleShape).background(color))
        }
    }
}
