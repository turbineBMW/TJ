package dev.turbinebmw.tj

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Lock
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.DialogWindowProvider
import androidx.compose.ui.window.SecureFlagPolicy
import kotlinx.coroutines.CancellationException
import org.json.JSONObject

/** Whether only the relay's word of this prompt has arrived, without what it says. */
private val JSONObject.bare get() = !has("kind")

/** A password, PIN or permission the computer asks for: sudo, pkexec, SSH or Vord. */
@Composable
internal fun MainActivity.PromptCard(h: Host, p: JSONObject) {
    val s = MaterialTheme.colorScheme
    Card(onClick = { asked = h.name to p.getString("id") }, enabled = h.online && !p.bare, modifier = Modifier.fillMaxWidth(),
        colors = CardDefaults.cardColors(containerColor = s.surfaceContainerHigh), border = BorderStroke(1.dp, s.tertiary)) {
        ListItem(overlineContent = { Text(shortName(h.name)) },
            headlineContent = { Text(p.str("title") ?: "Password or permission needed") },
            supportingContent = {
                Text(when {
                    p.bare -> "Loading…"
                    p.optBoolean("retry") -> "That was wrong. Try again."
                    else -> p.str("command") ?: p.optString("subtitle")
                }, maxLines = 2, overflow = TextOverflow.Ellipsis)
            },
            leadingContent = { Icon(Icons.Filled.Lock, null, tint = s.tertiary) },
            trailingContent = { Text("Review", color = s.primary) }, colors = listColors())
    }
}

/**
 * Answers a prompt. It can't be captured in screenshots, what is typed is kept only while it's
 * open, and every approval asks for a biometric or the device PIN, even right after another.
 */
@Composable
internal fun MainActivity.PromptDialog(h: Host, p: JSONObject) {
    val id = p.getString("id")
    val kind = p.getString("kind")
    val s = MaterialTheme.colorScheme
    var value by remember(id) { mutableStateOf("") }
    var keep by remember(id) { mutableStateOf("") }
    var error by remember(id) { mutableStateOf("") }
    val close = { asked = null }
    fun answer(ok: Boolean) {
        val text = if (!ok) "" else if (kind == "yesno") "yes" else value
        error = ""
        confirm((if (ok) "Approve on " else "Decline on ") + shortName(h.name), fresh = ok, detail = p.str("command") ?: p.str("reason") ?: p.str("subtitle")) {
            try {
                Hosts.command(h, "", JSONObject().put("op", "askpass").put("prompt", id).put("ok", ok).put("value", text).put("keep", keep)
                    // Says which prompt this is the answer to: the one on screen now, word for word.
                    .put("challenge", p.str("challenge")))
                value = ""
                if (asked?.second == id) close()
            } catch (e: CancellationException) { throw e }
            catch (e: Exception) { error = failure(e, true) }
            wake()
        }
    }
    val ready = h.online && !working && (kind != "password" || value.isNotEmpty())
    LaunchedEffect(id) { getSystemService(android.app.NotificationManager::class.java).cancel(h.name + ":" + id, 4) }
    // Not an AlertDialog: on a folded phone the keyboard would cover its buttons.
    Dialog(close, DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, usePlatformDefaultWidth = false, decorFitsSystemWindows = false)) {
        // No other app may draw over what is being approved.
        val view = LocalView.current
        SideEffect { (view.parent as? DialogWindowProvider)?.window?.setHideOverlayWindows(true) }
        Box(Modifier.fillMaxSize().safeDrawingPadding().padding(16.dp), contentAlignment = Alignment.Center) {
            Surface(Modifier.widthIn(max = 480.dp).fillMaxWidth(), shape = MaterialTheme.shapes.extraLarge, color = s.surfaceContainerHigh) {
                Column(Modifier.padding(20.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Icon(Icons.Filled.Lock, null, tint = s.primary)
                        Spacer(Modifier.width(12.dp))
                        Text(p.optString("title"), style = MaterialTheme.typography.titleLarge)
                    }
                    Column(Modifier.weight(1f, fill = false).verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                        Text(p.optString("subtitle") + " · " + shortName(h.name), color = s.onSurfaceVariant)
                        // Anyone who asks can write the reason, so it says whose words these are.
                        p.str("command")?.let { Text("Command", style = MaterialTheme.typography.labelLarge); CodeBlock(it) }
                        p.str("reason")?.let { Text("The reason it gave", style = MaterialTheme.typography.labelLarge); Text(it) }
                        if (kind != "password" || p.str("command") == null) p.str("prompt")?.let {
                            Text(it, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall)
                        }
                        val offers = p.items("keep")
                        if (offers.isNotEmpty()) {
                            p.str("keepLabel")?.let { Text(it, style = MaterialTheme.typography.labelLarge) }
                            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                FilterChip(keep.isEmpty(), { keep = "" }, { Text("Just once") })
                                for (o in offers) FilterChip(keep == o.getString("value"), { keep = o.getString("value") }, { Text(o.getString("label")) })
                            }
                        }
                    }
                    if (kind == "password") {
                        // Not focused at once: the keyboard would push the command out of sight on a folded phone.
                        OutlinedTextField(value, { value = it }, Modifier.fillMaxWidth(), singleLine = true,
                            label = { Text(if (p.optString("title").endsWith("PIN")) "PIN" else "Password") },
                            isError = p.optBoolean("retry"),
                            supportingText = if (p.optBoolean("retry")) ({ Text("That was wrong. Try again.") }) else null,
                            visualTransformation = PasswordVisualTransformation(),
                            keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password, autoCorrectEnabled = false, imeAction = ImeAction.Done),
                            keyboardActions = KeyboardActions(onDone = { if (ready) answer(true) }))
                    }
                    if (error.isNotEmpty()) Text(error, color = s.error)
                    if (!h.online) Text(statusLine(h), color = s.error)
                    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.End, verticalAlignment = Alignment.CenterVertically) {
                        TextButton(onClick = close) { Text(if (kind == "info") "Close" else "Later") }
                        if (kind != "info") {
                            TextButton(onClick = { answer(false) }, enabled = h.online && !working) { Text("Decline", color = s.error) }
                            Spacer(Modifier.width(8.dp))
                            Button(onClick = { answer(true) }, enabled = ready) {
                                if (working) CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp)
                                else Text(p.str("action") ?: when (kind) { "yesno" -> "Trust host"; "confirm" -> "Allow"; else -> "Authenticate" })
                            }
                        }
                    }
                }
            }
        }
    }
}

/** Opened from a notification before the computer has sent what the prompt says. */
@Composable
internal fun MainActivity.PromptLoading(name: String) {
    AlertDialog(onDismissRequest = { asked = null }, title = { Text("Password or permission") },
        text = {
            Row(verticalAlignment = Alignment.CenterVertically) {
                CircularProgressIndicator(Modifier.size(24.dp), strokeWidth = 2.dp)
                Spacer(Modifier.width(16.dp))
                Text("Getting the prompt from ${shortName(name)}…")
            }
        },
        confirmButton = { TextButton(onClick = { asked = null }) { Text("Cancel") } })
}
