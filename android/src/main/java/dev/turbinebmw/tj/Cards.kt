package dev.turbinebmw.tj

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.text.format.DateUtils
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.luminance
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextDecoration
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import org.json.JSONObject

// ---------------------------------------------------------------- What a card says

/** The lines of a card's part that fit in the conversation, and whether that leaves any out. */
fun preview(part: JSONObject): Pair<List<String>, Boolean> {
    val lines = part.optString("text").lines()
    // How a command ended is in its last lines; anything else reads from the top.
    val end = part.optBoolean("end")
    val count = when (part.optString("type")) { "command" -> 6; "diff" -> 14; else -> 10 }
    val some = if (end) lines.takeLast(count) else lines.take(count)
    var room = 1200
    val short = (if (end) some.asReversed() else some).map { line -> line.take(room).also { room -= it.length } }
    val shown = if (end) short.asReversed() else short
    return shown to (shown != lines || part.optInt("more") > 0)
}

/** The card's text, to copy. */
fun cardText(card: JSONObject): String = card.items("parts").joinToString("\n\n") { p ->
    when (p.optString("type")) {
        "command" -> "$ " + p.optString("text")
        "todos" -> p.items("items").joinToString("\n") { (if (it.optString("status") == "completed") "[x] " else "[ ] ") + it.optString("text") }
        "finding" -> listOfNotNull(p.str("place"), p.str("text"), p.str("why")).joinToString("\n")
        else -> p.optString("text")
    }
}

/** What a message starts with to ask about a card, as the desktop's button adds it. */
fun cardQuote(card: JSONObject): String {
    val about = "About your earlier ${card.optString("title")} call" + (card.str("summary")?.let { " ($it)" } ?: "") + ":"
    val command = card.items("parts").firstOrNull { it.optString("type") == "command" }?.optString("text") ?: return "$about\n"
    val lines = command.lines()
    return "$about\n```\n$ ${lines.take(12).joinToString("\n")}${if (lines.size > 12) "\n…" else ""}\n```\n"
}

// ---------------------------------------------------------------- Colors

@Composable
private fun dark() = MaterialTheme.colorScheme.surface.luminance() < 0.5f

/** The color of each state, as the desktop's sidebar has them. */
@Composable
fun warningColor() = if (dark()) Color(0xFFE8B45A) else Color(0xFF8F5B00)

@Composable
fun successColor() = if (dark()) Color(0xFF6CCB8B) else Color(0xFF1F7A43)

@Composable
private fun questionColor() = familyColor("agents")

/** One color for each kind of work, like the desktop's terminal palette. */
@Composable
private fun familyColor(family: String): Color {
    val (light, dark) = when (family) {
        "read" -> 0xFF2A62B8 to 0xFF8AB4F8
        "write" -> 0xFF8A5A00 to 0xFFE6C06A
        "web" -> 0xFF00707A to 0xFF6FD3DC
        "agents" -> 0xFF93388F to 0xFFE39BDD
        "planning" -> 0xFF6444B8 to 0xFFBFA6FF
        "scheduling" -> 0xFFA24510 to 0xFFF2A97C
        "workspace" -> 0xFF4353B5 to 0xFFA9B5FF
        else -> 0xFF18705A to 0xFF7FD1B9
    }
    return Color(if (dark()) dark else light)
}

/** What a card is drawn in. Commands look like a small terminal in either theme. */
private class Look(val accent: Color, val header: Color, val body: Color, val border: Color, val text: Color, val dim: Color,
    val added: Color, val removed: Color)

@Composable
private fun look(family: String): Look {
    val s = MaterialTheme.colorScheme
    if (family == "shell") {
        val text = Color(0xFFD6D6D6)
        return Look(text, Color(0xFF1E1F22), Color(0xFF131416), text.copy(alpha = 0.2f), text, text.copy(alpha = 0.72f),
            Color(0xFF6CCB8B), Color(0xFFFF8A80))
    }
    val accent = familyColor(family)
    return Look(accent, accent.copy(alpha = 0.1f), s.surfaceContainerLow, accent.copy(alpha = 0.35f), s.onSurface, s.onSurfaceVariant,
        successColor(), s.error)
}

// ---------------------------------------------------------------- Tool cards

private val corner = RoundedCornerShape(12.dp)

/** A tool call as the desktop draws it. The header folds it; the body opens [onFull] with all of it. */
@Composable
fun ToolCard(card: JSONObject, open: Boolean, onFold: () -> Unit, onFull: () -> Unit) {
    val look = look(card.optString("family"))
    val parts = card.items("parts")
    val pictures = card.optInt("pictures")
    Surface(Modifier.fillMaxWidth(), shape = corner, color = look.body, contentColor = look.text,
        border = BorderStroke(1.dp, look.border)) {
        Column {
            Column(Modifier.fillMaxWidth().background(look.header)
                .clickable(onClickLabel = if (open) "Fold" else "Unfold", onClick = onFold)
                .padding(horizontal = 12.dp, vertical = 8.dp), verticalArrangement = Arrangement.spacedBy(3.dp)) {
                ToolTitle(card, look)
                CardNotes(card, look)
            }
            if (open && (parts.isNotEmpty() || pictures > 0)) {
                HorizontalDivider(color = look.border)
                Column(Modifier.fillMaxWidth().clickable(onClickLabel = "Show all of it", onClick = onFull)
                    .padding(horizontal = 12.dp, vertical = 8.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    // A long review or a large multi-file edit opens in full, rather than fill the conversation.
                    val shown = parts.take(4)
                    var more = parts.size > shown.size || card.optInt("left_out") > 0
                    for (part in shown) more = Part(part, look, whole = false) || more
                    Pictures(pictures, look.dim)
                    if (more) Row(Modifier.align(Alignment.CenterHorizontally), verticalAlignment = Alignment.CenterVertically) {
                        Icon(Lucide["maximize-2"], null, Modifier.size(12.dp), tint = look.dim)
                        Spacer(Modifier.width(6.dp))
                        Text("Show all", style = MaterialTheme.typography.labelMedium, color = look.dim)
                    }
                }
            }
        }
    }
}

@Composable
private fun ToolTitle(card: JSONObject, look: Look, modifier: Modifier = Modifier) {
    Row(modifier, verticalAlignment = Alignment.CenterVertically) {
        Icon(Lucide[card.optString("icon")], null, Modifier.size(16.dp), tint = look.accent)
        Spacer(Modifier.width(8.dp))
        Text(card.optString("title"), Modifier.weight(1f), style = MaterialTheme.typography.labelLarge, fontWeight = FontWeight.SemiBold,
            color = look.text, maxLines = 1, overflow = TextOverflow.Ellipsis)
        val failed = card.optString("status") == "failed"
        card.str("badge")?.let { Chip(it, if (failed) look.removed else look.accent) }
        when (card.optString("status")) {
            "running" -> Dots(look.dim, Modifier.padding(start = 8.dp))
            "done" -> Icon(Lucide["check"], "Done", Modifier.padding(start = 8.dp).size(14.dp), tint = look.added)
            "failed" -> Icon(Lucide["x"], "Failed", Modifier.padding(start = 8.dp).size(14.dp), tint = look.removed)
        }
    }
}

/** The lines under a card's title, which show even when it's folded. */
@Composable
private fun CardNotes(card: JSONObject, look: Look) {
    val small = MaterialTheme.typography.bodySmall
    card.str("summary")?.let {
        Text(it, style = small, color = look.dim, maxLines = 2, overflow = TextOverflow.Ellipsis,
            fontFamily = if (card.optString("family") == "shell") FontFamily.Monospace else null)
    }
    card.str("label")?.let { Text(it, style = MaterialTheme.typography.labelSmall, color = look.dim) }
    card.str("now")?.let { Text("↳ $it", style = small, color = look.dim, maxLines = 1, overflow = TextOverflow.Ellipsis) }
    card.str("why")?.let { Text(it, style = small, color = look.text) }
    card.str("warning")?.let {
        Row {
            Icon(Lucide["triangle-alert"], null, Modifier.padding(top = 2.dp).size(13.dp), tint = warningColor())
            Spacer(Modifier.width(6.dp))
            Text(it, style = small, color = look.text)
        }
    }
}

@Composable
private fun Chip(text: String, color: Color) {
    Text(text, Modifier.padding(start = 8.dp).background(color.copy(alpha = 0.14f), RoundedCornerShape(6.dp)).padding(horizontal = 6.dp, vertical = 1.dp),
        style = MaterialTheme.typography.labelSmall, color = color, maxLines = 1)
}

@Composable
internal fun Pictures(count: Int, color: Color) {
    if (count > 0) Row(verticalAlignment = Alignment.CenterVertically) {
        Icon(Lucide["image"], null, Modifier.size(14.dp), tint = color)
        Spacer(Modifier.width(6.dp))
        Text(if (count == 1) "1 picture, on the computer" else "$count pictures, on the computer",
            style = MaterialTheme.typography.labelSmall, color = color)
    }
}

/** One part of a card's body. Returns whether it left something out. */
@Composable
private fun Part(part: JSONObject, look: Look, whole: Boolean): Boolean {
    val mono = MaterialTheme.typography.bodySmall.copy(fontFamily = FontFamily.Monospace)
    val (lines, cut) = remember(part, whole) { if (whole) part.optString("text").lines() to false else preview(part) }
    when (part.optString("type")) {
        "command" -> Row {
            Text("$ ", style = mono, color = look.dim)
            Text(lines.joinToString("\n"), style = mono, color = look.text)
        }
        "diff" -> Column { for (line in lines) DiffLine(line, look) }
        "code" -> Column {
            val width = part.optString("text").lines().size.toString().length
            lines.forEachIndexed { i, line -> NumberedLine(i, width, line, look) }
        }
        "todos" -> Column(verticalArrangement = Arrangement.spacedBy(4.dp)) { for (item in part.items("items")) Todo(item, look) }
        "finding" -> Finding(part, look)
        "prose" -> Markdown(lines.joinToString("\n"), color = look.text)
        else -> Text(lines.joinToString("\n"), style = mono, color = when (part.optString("tone")) {
            "error" -> look.removed
            "dim" -> look.dim
            else -> look.text
        })
    }
    return cut
}

@Composable
private fun DiffLine(line: String, look: Look) {
    val color = when (line.firstOrNull()) { '+' -> look.added; '-' -> look.removed; else -> null }
    val style = MaterialTheme.typography.bodySmall.copy(fontFamily = FontFamily.Monospace)
    Row(Modifier.fillMaxWidth().then(if (color == null) Modifier else Modifier.background(color.copy(alpha = 0.1f))).padding(horizontal = 4.dp)) {
        Text(line.take(1).ifEmpty { " " }, style = style, color = color ?: look.dim)
        Spacer(Modifier.width(8.dp))
        Text(line.drop(1), Modifier.weight(1f), style = style, color = color ?: look.dim)
    }
}

@Composable
private fun NumberedLine(index: Int, width: Int, line: String, look: Look) {
    val style = MaterialTheme.typography.bodySmall.copy(fontFamily = FontFamily.Monospace)
    Row {
        Text("${index + 1}".padStart(width), style = style, color = look.dim.copy(alpha = 0.6f))
        Spacer(Modifier.width(10.dp))
        Text(line, Modifier.weight(1f), style = style, color = look.text)
    }
}

@Composable
private fun Todo(item: JSONObject, look: Look) {
    val status = item.optString("status")
    val color = when (status) { "completed" -> look.dim; "in_progress" -> look.accent; else -> look.text }
    Row {
        Text(when (status) { "completed" -> "☑"; "in_progress" -> "◐"; else -> "☐" }, color = color, style = MaterialTheme.typography.bodyMedium)
        Spacer(Modifier.width(8.dp))
        Text(item.optString("text"), color = color, style = MaterialTheme.typography.bodyMedium,
            textDecoration = if (status == "completed") TextDecoration.LineThrough else null)
    }
}

@Composable
private fun Finding(f: JSONObject, look: Look) {
    Column(verticalArrangement = Arrangement.spacedBy(3.dp)) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            val (word, color) = when (val severity = f.str("severity")) {
                "important" -> "Important" to look.removed
                "pre_existing" -> "Pre-existing" to warningColor()
                "nit" -> "Nit" to look.dim
                else -> severity to look.dim
            }
            f.str("place")?.let {
                Text(it, Modifier.weight(1f, fill = false), style = MaterialTheme.typography.labelSmall, fontFamily = FontFamily.Monospace, color = look.accent)
            }
            word?.let { Chip(it, color) }
        }
        f.str("tags")?.let { Text(it, style = MaterialTheme.typography.labelSmall, color = look.dim) }
        Text(f.optString("text"), style = MaterialTheme.typography.bodyMedium, color = look.text)
        f.str("why")?.let { Text("Fails when: $it", style = MaterialTheme.typography.bodySmall, color = look.dim) }
    }
}

/** The call an approval is about, all of it: nothing that is allowed may hide behind a fold. */
@Composable
fun RequestedCall(card: JSONObject) {
    val look = look(card.optString("family"))
    Surface(Modifier.fillMaxWidth(), shape = corner, color = look.body, contentColor = look.text, border = BorderStroke(1.dp, look.border)) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            ToolTitle(card, look)
            CardNotes(card, look)
            for (part in card.items("parts")) {
                Part(part, look, whole = true)
                LeftOut(part.optInt("more"), "lines")
            }
            LeftOut(card.optInt("left_out"), "parts")
        }
    }
}

@Composable
private fun LeftOut(count: Int, what: String) {
    if (count > 0) Text("$count more $what. See them on the computer.", style = MaterialTheme.typography.labelMedium, color = warningColor())
}

/** All of a card, over the whole screen. [onAsk] gets the start of a message about it. */
@Composable
fun FullCard(card: JSONObject, onClose: () -> Unit, onAsk: (String) -> Unit) {
    val look = look(card.optString("family"))
    val context = LocalContext.current
    Dialog(onClose, DialogProperties(usePlatformDefaultWidth = false, decorFitsSystemWindows = false)) {
        Surface(Modifier.fillMaxSize(), color = MaterialTheme.colorScheme.surface) {
            Column(Modifier.background(look.body).safeDrawingPadding()) {
                Row(Modifier.fillMaxWidth().padding(4.dp), verticalAlignment = Alignment.CenterVertically) {
                    IconButton(onClick = onClose) { Icon(Lucide["x"], "Close", tint = look.text) }
                    ToolTitle(card, look, Modifier.weight(1f))
                    IconButton(onClick = { copy(context, cardText(card)) }) { Icon(Lucide["copy"], "Copy", Modifier.size(20.dp), tint = look.text) }
                    IconButton(onClick = { onAsk(cardQuote(card)) }) {
                        Icon(Lucide["message-square-plus"], "Ask about this", Modifier.size(20.dp), tint = look.text)
                    }
                }
                HorizontalDivider(color = look.border)
                SelectionContainer {
                    LazyColumn(Modifier.fillMaxSize(), contentPadding = PaddingValues(16.dp)) {
                        item { Column(Modifier.padding(bottom = 12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) { CardNotes(card, look) } }
                        for (part in card.items("parts")) {
                            val lines = part.optString("text").lines()
                            when (part.optString("type")) {
                                // Line by line, since a diff or a file can have hundreds.
                                "diff" -> items(lines) { DiffLine(it, look) }
                                "code" -> items(lines.size) { NumberedLine(it, lines.size.toString().length, lines[it], look) }
                                else -> item { Part(part, look, whole = true) }
                            }
                            item { Column(Modifier.padding(bottom = 12.dp)) { LeftOut(part.optInt("more"), "lines") } }
                        }
                        item { LeftOut(card.optInt("left_out"), "parts"); Pictures(card.optInt("pictures"), look.dim) }
                    }
                }
            }
        }
    }
}

fun copy(context: Context, text: String) =
    context.getSystemService(ClipboardManager::class.java).setPrimaryClip(ClipData.newPlainText("TJ", text))

// ---------------------------------------------------------------- The other cards

/** A question, plan, form or approval that was dealt with. */
@Composable
fun AskedCard(asked: JSONObject, open: Boolean, onFold: () -> Unit) {
    val s = MaterialTheme.colorScheme
    val (icon, color) = when (asked.optString("kind")) {
        "question" -> "circle-question-mark" to questionColor()
        "plan" -> "map" to s.primary
        "input" -> "plug" to s.primary
        else -> "key-round" to s.primary
    }
    Surface(Modifier.fillMaxWidth(), shape = corner, color = s.surfaceContainerLow, border = BorderStroke(1.dp, color.copy(alpha = 0.35f))) {
        Column {
            Row(Modifier.fillMaxWidth().background(color.copy(alpha = 0.1f)).padding(horizontal = 12.dp, vertical = 8.dp),
                verticalAlignment = Alignment.CenterVertically) {
                Icon(Lucide[icon], null, Modifier.size(16.dp), tint = color)
                Spacer(Modifier.width(8.dp))
                Text(asked.optString("title"), style = MaterialTheme.typography.labelLarge, fontWeight = FontWeight.SemiBold)
            }
            Column(Modifier.padding(horizontal = 12.dp, vertical = 8.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                for (q in asked.items("questions")) Column {
                    q.str("header")?.let { Text(it, style = MaterialTheme.typography.labelSmall, color = color) }
                    Text(q.optString("question"), style = MaterialTheme.typography.bodyMedium)
                }
                asked.str("text")?.let { text ->
                    val lines = text.lines()
                    val long = asked.optString("kind") == "plan" && lines.size > 8
                    Markdown(if (long && !open) lines.take(8).joinToString("\n") else text)
                    if (long) TextButton(onClick = onFold, contentPadding = PaddingValues(0.dp)) { Text(if (open) "Show less" else "Show the whole plan") }
                }
                asked.str("call")?.let { CodeBlock(it) }
                Text(asked.optString("outcome"), style = MaterialTheme.typography.bodyMedium, color = s.onSurfaceVariant)
            }
        }
    }
}

/** The 80/20 summary at the end of a reply. */
@Composable
fun SummaryCard(summary: JSONObject) {
    val s = MaterialTheme.colorScheme
    val context = LocalContext.current
    Surface(Modifier.fillMaxWidth(), shape = corner, color = s.surfaceContainer, border = BorderStroke(1.dp, s.outlineVariant)) {
        Column {
            Row(Modifier.padding(horizontal = 12.dp, vertical = 8.dp), verticalAlignment = Alignment.CenterVertically) {
                Icon(Lucide["target"], null, Modifier.size(14.dp), tint = s.onSurfaceVariant)
                Spacer(Modifier.width(6.dp))
                Text("80/20", Modifier.weight(1f), style = MaterialTheme.typography.labelMedium, fontWeight = FontWeight.SemiBold, color = s.onSurfaceVariant)
                val at = summary.optLong("at") * 1000
                if (at > 0) Text(DateUtils.formatDateTime(context, at, DateUtils.FORMAT_SHOW_TIME or
                    if (DateUtils.isToday(at)) 0 else DateUtils.FORMAT_SHOW_DATE or DateUtils.FORMAT_ABBREV_MONTH),
                    style = MaterialTheme.typography.labelSmall, color = s.onSurfaceVariant)
            }
            for (item in summary.items("items")) {
                val kind = item.optString("kind")
                val (icon, color) = when (kind) {
                    "Result" -> "circle-check" to successColor()
                    "Next" -> "arrow-right" to s.primary
                    "Decide" -> "circle-question-mark" to questionColor()
                    "Watch out" -> "triangle-alert" to warningColor()
                    "Git" -> "git-branch" to s.onSurfaceVariant
                    else -> "info" to s.onSurfaceVariant
                }
                HorizontalDivider(color = s.outlineVariant)
                Column(Modifier.padding(horizontal = 12.dp, vertical = 8.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                    if (kind.isNotEmpty()) Row(verticalAlignment = Alignment.CenterVertically) {
                        Icon(Lucide[icon], null, Modifier.size(14.dp), tint = color)
                        Spacer(Modifier.width(6.dp))
                        Text(kind, style = MaterialTheme.typography.labelMedium, fontWeight = FontWeight.SemiBold, color = color)
                    }
                    Markdown(item.optString("text"))
                }
            }
        }
    }
}

/** A warning or an error from TJ. */
@Composable
fun NoticeCard(text: String, tone: String) {
    val color = if (tone == "error") MaterialTheme.colorScheme.error else warningColor()
    Surface(Modifier.fillMaxWidth(), shape = corner, color = color.copy(alpha = 0.1f), border = BorderStroke(1.dp, color.copy(alpha = 0.35f))) {
        Row(Modifier.padding(horizontal = 12.dp, vertical = 8.dp)) {
            Icon(Lucide["triangle-alert"], null, Modifier.padding(top = 2.dp).size(16.dp), tint = color)
            Spacer(Modifier.width(8.dp))
            SelectionContainer { Text(text, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurface) }
        }
    }
}

/** A block of code in a reply, with its language and a button that copies it. */
@Composable
fun CodeCard(text: String, language: String) {
    val s = MaterialTheme.colorScheme
    val context = LocalContext.current
    Surface(Modifier.fillMaxWidth(), shape = corner, color = s.surfaceContainerHighest, border = BorderStroke(1.dp, s.outlineVariant)) {
        Column {
            Row(Modifier.fillMaxWidth().padding(start = 12.dp), verticalAlignment = Alignment.CenterVertically) {
                Text(language.ifEmpty { "code" }, Modifier.weight(1f), style = MaterialTheme.typography.labelSmall, color = s.onSurfaceVariant)
                IconButton(onClick = { copy(context, text) }, modifier = Modifier.size(36.dp)) {
                    Icon(Lucide["copy"], "Copy code", Modifier.size(14.dp), tint = s.onSurfaceVariant)
                }
            }
            HorizontalDivider(color = s.outlineVariant)
            CodeBlock(text)
        }
    }
}
