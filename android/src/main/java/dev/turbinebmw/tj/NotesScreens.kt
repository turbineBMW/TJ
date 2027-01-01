@file:OptIn(ExperimentalMaterial3Api::class)

package dev.turbinebmw.tj

import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.KeyboardArrowRight
import androidx.compose.material.icons.filled.*
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import org.json.JSONObject

private val kinds = listOf("deferred" to "Deferred", "bug" to "Bug", "idea" to "Idea", "question" to "Question")

fun kindLabel(kind: String) = kinds.find { it.first == kind }?.second ?: kind.replaceFirstChar { it.uppercase() }

fun noteStatusLabel(status: String) = when (status) {
    "open" -> "Open"
    "doing" -> "In progress"
    "done" -> "Done"
    else -> status.replaceFirstChar { it.uppercase() }
}

private fun kindTone(kind: String) = when (kind) {
    "bug" -> Tone.Bad
    "idea" -> Tone.Good
    "question" -> Tone.Busy
    else -> Tone.Neutral
}

private fun noteTone(status: String) = when (status) {
    "doing" -> Tone.Busy
    "done" -> Tone.Done
    else -> Tone.Neutral
}

// ---------------------------------------------------------------- List

@Composable
internal fun MainActivity.NotesScreen(h: Host, p: Panel) {
    val load = rememberLoad(h, request(p, "notebook"))
    var filter by choice(h, p, "notes-filter", "todo")
    var dialog by remember { mutableStateOf("") }
    val book = load.data
    val enabled = book?.optBoolean("enabled") == true
    val orphans = book?.items("orphans").orEmpty()
    fun send(title: String, body: JSONObject, done: () -> Unit = {}) =
        write(h, title, body) { if (it.has("notes")) load.set(it); done() }
    Screen("Notes", p.name, load = load.load, onBack = { back() }, actions = {
        IconButton(onClick = load.reload) { Icon(Icons.Filled.Refresh, "Reload") }
        if (book != null) Overflow { close ->
            if (orphans.isNotEmpty()) DropdownMenuItem(text = { Text("Notes from removed projects") },
                leadingIcon = { Icon(Icons.Filled.Info, null) }, onClick = { close(); dialog = "orphans" })
            if (enabled) DropdownMenuItem(text = { Text("Turn off notes") }, leadingIcon = { Icon(Icons.Filled.Delete, null) },
                onClick = { close(); dialog = "off" }, enabled = h.online)
        }
    }, fab = {
        if (enabled) ExtendedFloatingActionButton(onClick = { dialog = "new" }, icon = { Icon(Icons.Filled.Add, null) },
            text = { Text("Note") }, expanded = true)
    }) { padding ->
        Loading(h, load, padding) { b ->
            if (!b.optBoolean("enabled")) {
                EmptyState("Notes are off",
                    "Turn on notes to keep follow-ups, bugs, ideas and questions for ${p.name}. Agents in its threads can add and close them too.",
                    Modifier.padding(padding)) {
                    Button(onClick = { send("Turn on notes", request(p, "notes_on").put("enabled", true)) },
                        enabled = h.online && !working) { Text("Turn on notes") }
                    if (orphans.isNotEmpty()) OutlinedButton(onClick = { dialog = "orphans" }) { Text("Notes from removed projects") }
                }
                return@Loading
            }
            val notes = b.items("notes")
            val todo = notes.count { it.optString("status") != "done" }
            val shown = notes.filter {
                when (filter) {
                    "todo" -> it.optString("status") != "done"
                    "done" -> it.optString("status") == "done"
                    else -> true
                }
            }
            LazyColumn(contentPadding = padding.plus(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                item {
                    Row(Modifier.horizontalScroll(rememberScrollState()), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        for ((value, label) in listOf("todo" to "To do ($todo)", "done" to "Done (${notes.size - todo})", "all" to "All (${notes.size})"))
                            FilterChip(filter == value, { filter = value }, { Text(label) })
                    }
                }
                if (orphans.isNotEmpty()) item {
                    Card(onClick = { dialog = "orphans" }, modifier = Modifier.fillMaxWidth(), colors = surfaceCard()) {
                        ListItem(headlineContent = { Text("Notes from removed projects") },
                            supportingContent = { Text("${orphans.size} left behind. Move them here or delete them.") },
                            leadingContent = { Icon(Icons.Filled.Info, null) }, colors = listColors())
                    }
                }
                if (shown.isEmpty()) item {
                    EmptyState(if (notes.isEmpty()) "No notes yet" else "Nothing here",
                        if (notes.isEmpty()) "Add one with the Note button, or ask an agent to note something for later." else "")
                }
                items(shown, key = { it.getInt("number") }) { n ->
                    NoteRow(n) { push(p.copy(op = "note", number = n.getInt("number"))) }
                }
                item { Spacer(Modifier.height(72.dp)) }
            }
        }
    }
    when (dialog) {
        "new" -> NoteEditor("New note", null, onDismiss = { dialog = "" }) { title, body, kind ->
            send("Save note", request(p, "note_add").put("title", title).put("body", body).put("kind", kind)) {
                dialog = ""
                if (filter == "done") filter = "todo"
            }
        }
        "off" -> ConfirmDialog("Turn off notes?",
            "This deletes every note in ${p.name}. Pull requests tracked under Other repos stay.",
            "Delete notes", destructive = true, onDismiss = { dialog = "" }) {
            dialog = ""
            send("Turn off notes", request(p, "notes_on").put("enabled", false))
        }
        "orphans" -> OrphansDialog(h, p, orphans, onDismiss = { dialog = "" }) { title, body -> send(title, body) }
    }
}

@Composable
private fun NoteRow(n: JSONObject, onClick: () -> Unit) {
    val kind = n.optString("kind")
    val status = n.optString("status")
    Card(onClick = onClick, modifier = Modifier.fillMaxWidth(), colors = surfaceCard()) {
        ListItem(
            overlineContent = { Text("#${n.getInt("number")}") },
            headlineContent = { Text(n.optString("title"), maxLines = 2, overflow = TextOverflow.Ellipsis) },
            supportingContent = {
                Row(Modifier.padding(top = 4.dp), horizontalArrangement = Arrangement.spacedBy(6.dp),
                    verticalAlignment = androidx.compose.ui.Alignment.CenterVertically) {
                    Pill(kindLabel(kind), kindTone(kind))
                    Pill(noteStatusLabel(status), noteTone(status))
                    Meta(agoSeconds(n.optLong("updated")))
                }
            },
            trailingContent = { Icon(Icons.AutoMirrored.Filled.KeyboardArrowRight, null) },
            colors = listColors())
    }
}

@Composable
private fun MainActivity.OrphansDialog(h: Host, p: Panel, orphans: List<JSONObject>, onDismiss: () -> Unit,
                                       send: (String, JSONObject) -> Unit) {
    var deleting by remember { mutableStateOf<JSONObject?>(null) }
    AlertDialog(onDismissRequest = onDismiss, title = { Text("Notes from removed projects") },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Text("These belonged to projects removed from TJ on ${shortName(h.name)}.",
                    style = MaterialTheme.typography.bodyMedium)
                if (orphans.isEmpty()) Meta("None left.")
                for (o in orphans) {
                    HorizontalDivider()
                    Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                        Text(o.optString("name"), style = MaterialTheme.typography.titleSmall)
                        Meta(o.optString("path"))
                        Meta("${o.optInt("notes")} notes · ${o.optInt("prs")} pull requests")
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            TextButton(onClick = { send("Move notes here", request(p, "notes_adopt").put("from", o.optString("id"))) },
                                enabled = h.online && !working) { Text("Move here") }
                            TextButton(onClick = { deleting = o }, enabled = h.online && !working) {
                                Text("Delete", color = MaterialTheme.colorScheme.error)
                            }
                        }
                    }
                }
            }
        },
        confirmButton = { TextButton(onClick = onDismiss) { Text("Close") } })
    deleting?.let { o ->
        ConfirmDialog("Delete these notes?", "This deletes ${o.optInt("notes")} notes and ${o.optInt("prs")} tracked pull requests left by ${o.optString("name")}.",
            "Delete", destructive = true, onDismiss = { deleting = null }) {
            deleting = null
            send("Delete old notes", request(p, "notes_discard").put("from", o.optString("id")))
        }
    }
}

/** Writes a new note or changes one: title, kind and details. */
@Composable
private fun MainActivity.NoteEditor(title: String, note: JSONObject?, onDismiss: () -> Unit, onSave: (String, String, String) -> Unit) {
    var name by rememberSaveable { mutableStateOf(note?.optString("title").orEmpty()) }
    var body by rememberSaveable { mutableStateOf(note?.optString("body").orEmpty()) }
    var kind by rememberSaveable { mutableStateOf(note?.optString("kind")?.takeIf { it.isNotEmpty() } ?: "deferred") }
    AlertDialog(onDismissRequest = onDismiss, title = { Text(title) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                OutlinedTextField(name, { name = it.replace('\n', ' ') }, label = { Text("Title") }, singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                    keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.Sentences, imeAction = ImeAction.Next))
                Row(Modifier.horizontalScroll(rememberScrollState()), horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                    for ((value, label) in kinds) FilterChip(kind == value, { kind = value }, { Text(label) })
                }
                OutlinedTextField(body, { body = it }, label = { Text("Details (optional)") }, minLines = 3, maxLines = 10,
                    modifier = Modifier.fillMaxWidth(),
                    keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.Sentences))
            }
        },
        confirmButton = {
            TextButton(onClick = { onSave(name.trim(), body.trim(), kind) }, enabled = name.isNotBlank() && !working) { Text("Save") }
        },
        dismissButton = { TextButton(onClick = onDismiss) { Text("Cancel") } })
}

// ---------------------------------------------------------------- One note

@Composable
internal fun MainActivity.NoteScreen(h: Host, p: Panel) {
    val load = rememberLoad(h, request(p, "notebook"))
    val note = load.data?.items("notes")?.find { it.optInt("number") == p.number }
    var dialog by remember { mutableStateOf("") }
    val number = p.number
    fun send(title: String, body: JSONObject, done: () -> Unit = {}) =
        write(h, title, body.put("number", number)) { if (it.has("notes")) load.set(it); done() }
    val canWrite = note != null && h.online && !working
    Screen("Note #$number", p.name, load = load.load, onBack = { back() }, actions = {
        IconButton(onClick = { dialog = "edit" }, enabled = canWrite) { Icon(Icons.Filled.Edit, "Edit") }
        Overflow { close ->
            DropdownMenuItem(text = { Text("Reload") }, leadingIcon = { Icon(Icons.Filled.Refresh, null) },
                onClick = { close(); load.reload() })
            DropdownMenuItem(text = { Text("Delete") }, leadingIcon = { Icon(Icons.Filled.Delete, null) },
                onClick = { close(); dialog = "delete" }, enabled = canWrite)
        }
    }) { padding ->
        Loading(h, load, padding) {
            if (note == null) {
                EmptyState("Note not found", "It may have been deleted on ${shortName(h.name)}.", Modifier.padding(padding))
                return@Loading
            }
            val status = note.optString("status")
            val kind = note.optString("kind")
            Column(Modifier.padding(padding).verticalScroll(rememberScrollState()).padding(16.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Text(note.optString("title"), style = MaterialTheme.typography.headlineSmall)
                Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                    Pill(kindLabel(kind), kindTone(kind))
                    Pill(noteStatusLabel(status), noteTone(status))
                    if (note.optString("author") == "agent") Pill("By agent")
                }
                val body = note.optString("body")
                if (body.isNotBlank()) Markdown(body) else Meta("No details")
                note.str("resolution")?.let {
                    Card(Modifier.fillMaxWidth(), colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.primaryContainer)) {
                        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                            Text("Resolution", style = MaterialTheme.typography.labelLarge)
                            Text(it)
                        }
                    }
                }
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    if (status != "done") {
                        Button(onClick = { send("Work on note #$number", request(p, "note_work")) }, enabled = canWrite) {
                            Icon(Icons.Filled.PlayArrow, null, Modifier.size(18.dp)); Spacer(Modifier.width(6.dp)); Text("Work on it")
                        }
                        FilledTonalButton(onClick = { dialog = "done" }, enabled = canWrite) { Text("Mark done") }
                    } else FilledTonalButton(onClick = { send("Reopen note", request(p, "note_status").put("status", "open")) },
                        enabled = canWrite) { Text("Reopen") }
                }
                Card(Modifier.fillMaxWidth(), colors = surfaceCard()) {
                    Column(Modifier.padding(vertical = 4.dp)) {
                        Detail("Created", agoSeconds(note.optLong("created")))
                        Detail("Updated", agoSeconds(note.optLong("updated")))
                        val source = note.optJSONObject("source")
                        source?.str("thread")?.let { id ->
                            val title = source.str("thread_title")
                            Detail("Written in", title ?: "A removed thread", if (title != null) { { openThread(id) } } else null)
                        }
                        note.str("work_thread")?.let { id ->
                            val title = note.str("work_thread_title")
                            Detail("Worked on in", title ?: "A removed thread", if (title != null) { { openThread(id) } } else null)
                        }
                        source?.str("branch")?.let { Detail("Branch", it) }
                        source?.str("commit")?.let { Detail("Commit", it.take(10), mono = true) }
                    }
                }
            }
        }
    }
    when (dialog) {
        "edit" -> note?.let {
            NoteEditor("Edit note", it, onDismiss = { dialog = "" }) { title, body, kind ->
                send("Save note", request(p, "note_edit").put("title", title).put("body", body).put("kind", kind)) { dialog = "" }
            }
        }
        "done" -> LongTextDialog("Mark #$number done", "Resolution (optional)", "Mark done", allowEmpty = true,
            enabled = !working, onDismiss = { dialog = "" }) { text ->
            val body = request(p, "note_status").put("status", "done")
            if (text.isNotEmpty()) body.put("resolution", text)
            send("Close note", body) { dialog = "" }
        }
        "delete" -> ConfirmDialog("Delete note #$number?", "This can't be undone.", "Delete", destructive = true,
            onDismiss = { dialog = "" }) {
            dialog = ""
            send("Delete note", request(p, "note_delete")) { back() }
        }
    }
}

@Composable
internal fun Detail(label: String, value: String, onClick: (() -> Unit)? = null, mono: Boolean = false) {
    if (value.isBlank()) return
    ListItem(overlineContent = { Text(label) },
        headlineContent = { Text(value, fontFamily = if (mono) FontFamily.Monospace else null, maxLines = 2, overflow = TextOverflow.Ellipsis) },
        trailingContent = { if (onClick != null) Icon(Icons.AutoMirrored.Filled.KeyboardArrowRight, null) },
        colors = listColors(), modifier = if (onClick != null) Modifier.clickable(onClick = onClick) else Modifier)
}
