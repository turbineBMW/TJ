@file:OptIn(ExperimentalMaterial3Api::class)

package dev.turbinebmw.tj

import android.content.ActivityNotFoundException
import android.content.Intent
import android.text.format.DateUtils
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.foundation.background
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import org.json.JSONObject

// ---------------------------------------------------------------- Pure helpers

/** A line comment written on a pull request's diff, sent with the next review. */
data class Draft(val path: String, val side: String, val line: Int, val body: String) {
    fun json(): JSONObject = JSONObject().put("path",path).put("side",side).put("start_line",line).put("line",line).put("body",body)
}

/** A line of a unified diff with its number on each side, or null where it has none. */
data class DiffLine(val text: String, val old: Int?, val new: Int?, val hunk: Boolean = false) {
    /** Where a line comment on it goes: the old side for a removed line, else the new side. Null for headers. */
    val target: Pair<String, Int>? get() = when {
        text.startsWith("-") && old != null -> "LEFT" to old
        new != null -> "RIGHT" to new
        else -> null
    }
}

private val hunkHeader = Regex("""^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@""")

/** Numbers each line of a patch from its `@@ -a,b +c,d @@` headers. */
fun diffLines(patch: String): List<DiffLine> {
    var old = 0
    var new = 0
    var inHunk = false
    return patch.removeSuffix("\n").lines().map { line ->
        val m = hunkHeader.find(line)
        when {
            m != null -> {
                old = m.groupValues[1].toInt(); new = m.groupValues[2].toInt(); inHunk = true
                DiffLine(line, null, null, hunk = true)
            }
            line.startsWith("diff --git ") -> { inHunk = false; DiffLine(line, null, null) }
            !inHunk -> DiffLine(line, null, null)
            line.startsWith("+") -> DiffLine(line, null, new++)
            line.startsWith("-") -> DiffLine(line, old++, null)
            line.startsWith(" ") || line.isEmpty() -> DiffLine(line, old++, new++)
            // "\ No newline at end of file"
            else -> DiffLine(line, null, null)
        }
    }
}

/** Milliseconds since the epoch of an ISO 8601 time from GitHub, or null when empty or unreadable. */
fun isoMillis(iso: String?): Long? =
    if (iso.isNullOrBlank()) null else runCatching { java.time.Instant.parse(iso).toEpochMilli() }.getOrNull()

/** How long something took, like GitHub shows it: `45s`, `3m 12s`, `1h 4m`. */
fun durationText(ms: Long): String {
    val s = (ms / 1000).coerceAtLeast(0)
    return when {
        s < 60 -> "${s}s"
        s < 3600 -> "${s / 60}m ${s % 60}s"
        else -> "${s / 3600}h ${s % 3600 / 60}m"
    }
}

/** The duration between two ISO times, or until [now] while [end] is empty. Empty when it never started. */
fun durationBetween(start: String?, end: String?, now: Long = System.currentTimeMillis()): String {
    val a = isoMillis(start) ?: return ""
    return durationText((isoMillis(end) ?: now) - a)
}

fun JSONObject.str(name: String): String? = if (isNull(name)) null else optString(name).takeIf { it.isNotEmpty() }

fun JSONObject.strings(name: String): List<String> {
    val a = optJSONArray(name) ?: return emptyList()
    return List(a.length()) { a.optString(it) }
}

fun ago(ms: Long?): String =
    if (ms == null || ms <= 0) "" else DateUtils.getRelativeTimeSpanString(ms, System.currentTimeMillis(), DateUtils.MINUTE_IN_MILLIS).toString()

fun agoIso(iso: String?) = ago(isoMillis(iso))
fun agoSeconds(seconds: Long) = ago(if (seconds > 0) seconds * 1000 else null)

fun request(p: Panel, op: String): JSONObject = JSONObject().put("op", op).put("project", p.project)

// ---------------------------------------------------------------- Loading and writing

/** A panel read: the latest reply (or the cached one while loading), its error, and ways to change it. */
class Loaded(val data: JSONObject?, val error: String, val load: Load?, val reload: () -> Unit, val set: (JSONObject) -> Unit)

/**
 * Reads [body] from [h] and again every [every] milliseconds while it returns more than zero.
 * The last reply shows at once when the screen opens again.
 */
@Composable
internal fun MainActivity.rememberLoad(h: Host, body: JSONObject, every: (JSONObject) -> Long = { 0L }): Loaded {
    val key = h.name + " " + body
    var data by remember(key) { mutableStateOf(cache[key]) }
    var error by remember(key) { mutableStateOf("") }
    var revision by remember(key) { mutableIntStateOf(0) }
    var load by remember(key) { mutableStateOf<Load?>(null) }
    val online = h.online
    val interval by rememberUpdatedState(every)
    LaunchedEffect(key, revision, online, h.epoch) {
        if (!online) return@LaunchedEffect
        var again = false
        while (isActive) {
            load = Load(android.os.SystemClock.elapsedRealtime(), again)
            again = true
            val reply = try {
                Hosts.panel(h, JSONObject(body.toString()))
            } catch (e: CancellationException) { throw e }
            catch (e: Exception) { error = failure(e, false); break }
            finally { load = null }
            data = reply
            cache[key] = reply
            error = ""
            val wait = interval(reply)
            if (wait <= 0) break
            delay(wait)
        }
    }
    return Loaded(data, error, load, { error = ""; revision++ }, { data = it; cache[key] = it })
}

/** Shows [load]'s data, or its spinner, error or offline state. A failed refresh of shown data says so briefly. */
@Composable
internal fun MainActivity.Loading(h: Host, load: Loaded, padding: PaddingValues, content: @Composable (JSONObject) -> Unit) {
    val d = load.data
    LaunchedEffect(load.error) { if (d != null && load.error.isNotEmpty()) say(load.error) }
    when {
        d != null -> content(d)
        load.error.isNotEmpty() -> EmptyState("Couldn't load", load.error, Modifier.padding(padding)) {
            OutlinedButton(onClick = load.reload) { Text("Try again") }
        }
        !h.online -> Box(Modifier.padding(padding).padding(16.dp)) { Offline(h) }
        else -> Box(Modifier.padding(padding).fillMaxWidth().padding(32.dp), contentAlignment = Alignment.Center) {
            CircularProgressIndicator()
        }
    }
}

/**
 * Sends a write after the identity check. Shows the host's message, hands the reply to [done],
 * and opens the thread when the host started or used one.
 */
internal fun MainActivity.write(h: Host, title: String, body: JSONObject, done: (JSONObject) -> Unit = {}) {
    confirm("$title · ${shortName(h.name)}") {
        val reply = Hosts.panel(h, body)
        reply.str("message")?.let { say(it) }
        done(reply)
        val target = reply.str("thread")
        if (target != null) {
            Hosts.open(h, target)
            host = h.name
            panels = emptyList()
            thread = target
            wake()
        }
    }
}

/** Opens [url] in the browser. */
internal fun MainActivity.browse(url: String?) {
    if (url.isNullOrBlank()) return
    try { startActivity(Intent(Intent.ACTION_VIEW, android.net.Uri.parse(url))) }
    catch (e: ActivityNotFoundException) { say("No app can open links") }
}

/** Opens a thread of the computer on screen. */
internal fun MainActivity.openThread(id: String) {
    panels = emptyList()
    thread = id
    wake()
}

/** A remembered choice, such as a tab or filter, per computer and project. */
@Composable
internal fun MainActivity.choice(h: Host, p: Panel, name: String, default: String): MutableState<String> {
    val key = "${h.name}:${p.project}:$name"
    return remember(key) {
        object : MutableState<String> {
            override var value: String
                get() = choices[key] ?: default
                set(v) { choices[key] = v }
            override fun component1() = value
            override fun component2(): (String) -> Unit = { value = it }
        }
    }
}

// ---------------------------------------------------------------- Small pieces

enum class Tone { Good, Bad, Busy, Done, Neutral }

/** How a state from the host reads at a glance. */
fun tone(state: String?): Tone = when (state?.lowercase()) {
    "passing", "passed", "success", "approved", "open", "clean", "mergeable" -> Tone.Good
    "failing", "failed", "failure", "closed", "changes_requested", "conflicting", "dirty" -> Tone.Bad
    "pending", "running", "queued", "in progress", "review_required", "required", "blocked", "behind", "unstable" -> Tone.Busy
    "merged", "done" -> Tone.Done
    else -> Tone.Neutral
}

private val green = Color(0xFF2E9E5B)

@Composable
fun toneColors(t: Tone): Pair<Color, Color> {
    val s = MaterialTheme.colorScheme
    return when (t) {
        Tone.Good -> green.copy(alpha = 0.18f) to green
        Tone.Bad -> s.errorContainer to s.onErrorContainer
        Tone.Busy -> s.tertiaryContainer to s.onTertiaryContainer
        Tone.Done -> s.primaryContainer to s.onPrimaryContainer
        Tone.Neutral -> s.surfaceContainerHighest to s.onSurfaceVariant
    }
}

@Composable
fun Pill(text: String, t: Tone = Tone.Neutral) {
    if (text.isBlank()) return
    val (bg, fg) = toneColors(t)
    Surface(color = bg, contentColor = fg, shape = RoundedCornerShape(50)) {
        Text(text, style = MaterialTheme.typography.labelSmall, fontWeight = FontWeight.Medium, maxLines = 1,
            modifier = Modifier.padding(horizontal = 8.dp, vertical = 2.dp))
    }
}

@Composable
fun ToneDot(t: Tone, size: androidx.compose.ui.unit.Dp = 10.dp) {
    val color = when (t) {
        Tone.Good -> green
        Tone.Bad -> MaterialTheme.colorScheme.error
        Tone.Busy -> MaterialTheme.colorScheme.tertiary
        Tone.Done -> MaterialTheme.colorScheme.primary
        Tone.Neutral -> MaterialTheme.colorScheme.outline
    }
    Box(Modifier.size(size).clip(CircleShape).background(color))
}

@Composable
fun Meta(text: String, modifier: Modifier = Modifier, color: Color = MaterialTheme.colorScheme.onSurfaceVariant) {
    if (text.isBlank()) return
    Text(text, style = MaterialTheme.typography.bodySmall, color = color, modifier = modifier,
        maxLines = 2, overflow = TextOverflow.Ellipsis)
}

@Composable
fun surfaceCard() = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow)

/** A dialog with a multi-line field and optional controls above it. */
@Composable
fun LongTextDialog(
    title: String, label: String, confirm: String, initial: String = "", allowEmpty: Boolean = false,
    enabled: Boolean = true, destructive: Boolean = false, onDismiss: () -> Unit,
    above: @Composable ColumnScope.() -> Unit = {}, onConfirm: (String) -> Unit,
) {
    var value by rememberSaveable { mutableStateOf(initial) }
    val ok = enabled && (allowEmpty || value.isNotBlank())
    AlertDialog(onDismissRequest = onDismiss, title = { Text(title) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                above()
                OutlinedTextField(value, { value = it }, label = { Text(label) }, minLines = 3, maxLines = 10,
                    modifier = Modifier.fillMaxWidth(),
                    keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.Sentences))
            }
        },
        confirmButton = {
            TextButton(onClick = { onConfirm(value.trim()) }, enabled = ok) {
                Text(confirm, color = if (destructive && ok) MaterialTheme.colorScheme.error else Color.Unspecified)
            }
        },
        dismissButton = { TextButton(onClick = onDismiss) { Text("Cancel") } })
}

@Composable
fun ConfirmDialog(title: String, body: String, confirm: String, destructive: Boolean = false,
                  onDismiss: () -> Unit, onConfirm: () -> Unit) {
    AlertDialog(onDismissRequest = onDismiss, title = { Text(title) }, text = { Text(body) },
        confirmButton = {
            TextButton(onClick = onConfirm) {
                Text(confirm, color = if (destructive) MaterialTheme.colorScheme.error else Color.Unspecified)
            }
        },
        dismissButton = { TextButton(onClick = onDismiss) { Text("Cancel") } })
}

@Composable
fun RadioRow(label: String, selected: Boolean, supporting: String? = null, onClick: () -> Unit) {
    Row(Modifier.fillMaxWidth().clip(MaterialTheme.shapes.small).selectable(selected, onClick = onClick).padding(vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically) {
        RadioButton(selected, null)
        Spacer(Modifier.width(12.dp))
        Column(Modifier.weight(1f)) {
            Text(label, maxLines = 2, overflow = TextOverflow.Ellipsis)
            if (!supporting.isNullOrBlank()) Meta(supporting)
        }
    }
}

/**
 * Picks where a prompt goes: a new thread with a chosen agent, or an existing thread of the
 * project. Calls [onPick] with the thread ID (empty for a new one) and the agent.
 */
@Composable
internal fun AgentDialog(h: Host, project: String, title: String, onDismiss: () -> Unit, onPick: (String, String) -> Unit) {
    val threads = h.projects.find { it.getString("id") == project }?.items("threads").orEmpty().filter { !it.optBoolean("archived") }
    var to by rememberSaveable { mutableStateOf("") }
    var agent by rememberSaveable { mutableStateOf("Default") }
    AlertDialog(onDismissRequest = onDismiss, title = { Text(title) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState())) {
                SectionHeader("New thread", Modifier.padding(bottom = 0.dp))
                for (a in listOf("Default", "Claude", "Codex", "Antigravity"))
                    RadioRow(if (a == "Default") "Project default" else a, to.isEmpty() && agent == a) { to = ""; agent = a }
                if (threads.isNotEmpty()) {
                    SectionHeader("Existing thread")
                    for (t in threads) {
                        val id = t.getString("id")
                        RadioRow(t.getString("title"), to == id,
                            t.optString("agent") + if (t.optBoolean("busy")) " · Running" else "") { to = id }
                    }
                }
            }
        },
        confirmButton = { TextButton(onClick = { onPick(to, agent) }) { Text("Send") } },
        dismissButton = { TextButton(onClick = onDismiss) { Text("Cancel") } })
}
