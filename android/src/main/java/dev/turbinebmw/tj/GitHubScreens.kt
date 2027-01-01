@file:OptIn(ExperimentalMaterial3Api::class)

package dev.turbinebmw.tj

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.KeyboardArrowRight
import androidx.compose.material.icons.filled.*
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import org.json.JSONArray
import org.json.JSONObject

fun capitalized(s: String) = s.replace('_', ' ').lowercase().replaceFirstChar { it.uppercase() }

fun checksLabel(state: String) = when (state) {
    "passing" -> "Checks passing"
    "failing" -> "Checks failing"
    "pending" -> "Checks running"
    else -> ""
}

fun reviewLabel(decision: String) = when (decision) {
    "APPROVED" -> "Approved"
    "CHANGES_REQUESTED" -> "Changes requested"
    "REVIEW_REQUIRED" -> "Review required"
    else -> ""
}

fun verdictLabel(review: String?) = when (review) {
    "APPROVED" -> "Approved"
    "CHANGES_REQUESTED" -> "Requested changes"
    "COMMENTED" -> "Reviewed"
    "DISMISSED" -> "Dismissed"
    "PENDING" -> "Pending review"
    else -> ""
}

fun methodLabel(method: String) = when (method) {
    "merge" -> "Create a merge commit"
    "rebase" -> "Rebase and merge"
    else -> "Squash and merge"
}

/** What stands between an open pull request and merging it, and how it reads. */
fun mergeText(mergeable: String, state: String): Pair<String, Tone> = when {
    mergeable == "CONFLICTING" || state == "DIRTY" -> "This branch has conflicts to resolve" to Tone.Bad
    state == "BLOCKED" -> "Merging is blocked by required reviews or checks" to Tone.Busy
    state == "BEHIND" -> "The branch is behind its base" to Tone.Busy
    state == "UNSTABLE" -> "Some checks failed or haven't finished" to Tone.Busy
    state == "DRAFT" -> "Draft: mark it ready for review to merge" to Tone.Neutral
    state == "CLEAN" || state == "HAS_HOOKS" -> "Ready to merge" to Tone.Good
    mergeable == "UNKNOWN" || state == "UNKNOWN" -> "Checking whether it can merge…" to Tone.Neutral
    else -> capitalized(state) to Tone.Neutral
}

private fun JSONObject.active() = optString("state") in setOf("queued", "running")

@Composable
private fun diffColor(text: String): Color? {
    val s = MaterialTheme.colorScheme
    return when {
        text.startsWith("@@") -> s.tertiary
        text.startsWith("+") -> Color(0xFF2E9E5B)
        text.startsWith("-") -> s.error
        else -> null
    }
}

/** Sends the prompt [body] describes (a `fix` request) to a thread the user picks. */
@Composable
private fun MainActivity.FixDialog(h: Host, p: Panel, body: JSONObject, onDismiss: () -> Unit) {
    AgentDialog(h, p.project, "Send to an agent", onDismiss) { to, agent ->
        onDismiss()
        val request = JSONObject(body.toString()).put("to", to)
        if (to.isEmpty() && agent != "Default") request.put("agent", agent)
        write(h, "Send to agent", request)
    }
}

// ---------------------------------------------------------------- GitHub tab

private val ghTabs = listOf("prs" to "Pull requests", "runs" to "Actions", "tracked" to "Other repos")

@Composable
internal fun MainActivity.GitHubScreen(h: Host, p: Panel) {
    var tab by choice(h, p, "gh-tab", "prs")
    val repo = rememberLoad(h, request(p, "gh"))
    var dialog by remember { mutableStateOf("") }
    var revision by remember { mutableIntStateOf(0) }
    val r = repo.data
    Screen("GitHub", r?.str("repo") ?: p.name, load = repo.load, onBack = { back() }, actions = {
        IconButton(onClick = { repo.reload(); revision++ }) { Icon(Icons.Filled.Refresh, "Reload") }
        Overflow { close ->
            DropdownMenuItem(text = { Text("Open on GitHub") }, leadingIcon = { Icon(Icons.Filled.Share, null) },
                onClick = { close(); browse(r?.str("url")) }, enabled = r?.str("url") != null)
            DropdownMenuItem(text = { Text("GitHub account") }, leadingIcon = { Icon(Icons.Filled.AccountCircle, null) },
                onClick = { close(); dialog = "account" }, enabled = r != null && h.online)
        }
    }, fab = {
        if (tab == "tracked") ExtendedFloatingActionButton(onClick = { dialog = "track" }, icon = { Icon(Icons.Filled.Add, null) },
            text = { Text("Track") })
    }) { padding ->
        Column(Modifier.padding(padding).consumeWindowInsets(padding).fillMaxSize()) {
            RepoHeader(h, p, repo, onAccount = { dialog = "account" }, onBranch = { dialog = "branch" })
            SecondaryTabRow(selectedTabIndex = ghTabs.indexOfFirst { it.first == tab }.coerceAtLeast(0),
                containerColor = Color.Transparent, divider = {}) {
                for ((value, label) in ghTabs) Tab(selected = tab == value, onClick = { tab = value }, text = { Text(label, maxLines = 1) })
            }
            key(revision) {
                when (tab) {
                    "prs" -> PullsTab(h, p)
                    "runs" -> RunsTab(h, p)
                    else -> TrackedTab(h, p)
                }
            }
        }
    }
    when (dialog) {
        "account" -> r?.let { AccountDialog(h, p, it, onDismiss = { dialog = "" }) { reply -> repo.set(reply); revision++ } }
        "branch" -> r?.let { BranchDialog(h, p, it, onDismiss = { dialog = "" }) { repo.reload() } }
        "track" -> TrackDialog(onDismiss = { dialog = "" }) { url, note ->
            write(h, "Track pull request", request(p, "track").put("url", url).put("note", note)) {
                dialog = ""
                revision++
            }
        }
    }
}

@Composable
private fun MainActivity.RepoHeader(h: Host, p: Panel, repo: Loaded, onAccount: () -> Unit, onBranch: () -> Unit) {
    val r = repo.data
    Card(Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 12.dp), colors = surfaceCard()) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            when {
                r == null && repo.error.isNotEmpty() -> Row(verticalAlignment = Alignment.CenterVertically) {
                    Icon(Icons.Filled.Warning, null, tint = MaterialTheme.colorScheme.error, modifier = Modifier.size(18.dp))
                    Spacer(Modifier.width(8.dp))
                    Text(repo.error, style = MaterialTheme.typography.bodySmall, modifier = Modifier.weight(1f))
                    TextButton(onClick = repo.reload) { Text("Retry") }
                }
                r == null -> LinearProgressIndicator(Modifier.fillMaxWidth())
                else -> {
                    val local = r.optJSONObject("local") ?: JSONObject()
                    val branch = local.str("branch")
                    Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        AssistChip(onClick = onBranch, enabled = h.online, modifier = Modifier.weight(1f, fill = false),
                            label = { Text(branch ?: "Detached HEAD", maxLines = 1, overflow = TextOverflow.Ellipsis,
                                fontFamily = FontFamily.Monospace) },
                            trailingIcon = { Icon(Icons.Filled.ArrowDropDown, "Switch branch") })
                        Spacer(Modifier.weight(1f))
                        AssistChip(onClick = onAccount, enabled = h.online,
                            label = { Text(r.str("account") ?: "No account", maxLines = 1) },
                            leadingIcon = { Icon(Icons.Filled.AccountCircle, null, Modifier.size(18.dp)) })
                    }
                    val ahead = local.optInt("ahead")
                    val behind = local.optInt("behind")
                    val dirty = local.optInt("dirty")
                    Meta(listOfNotNull(
                        "↑$ahead".takeIf { ahead > 0 }, "↓$behind".takeIf { behind > 0 },
                        (if (dirty == 1) "1 changed file" else "$dirty changed files").takeIf { dirty > 0 },
                        "No upstream yet".takeIf { branch != null && local.str("upstream") == null },
                        "Up to date".takeIf { ahead == 0 && behind == 0 && local.str("upstream") != null },
                    ).joinToString(" · "))
                    val can = h.online && !working
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        for ((op, label) in listOf("git_fetch" to "Fetch", "git_pull" to "Pull", "git_push" to "Push")) {
                            FilledTonalButton(onClick = { write(h, label, request(p, op)) { repo.reload() } },
                                enabled = can && (op != "git_push" || branch != null),
                                contentPadding = PaddingValues(horizontal = 14.dp)) {
                                Text(if (op == "git_pull" && behind > 0) "Pull $behind" else if (op == "git_push" && ahead > 0) "Push $ahead" else label)
                            }
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun MainActivity.AccountDialog(h: Host, p: Panel, r: JSONObject, onDismiss: () -> Unit, done: (JSONObject) -> Unit) {
    val chosen = r.str("chosen")
    fun pick(login: String?) {
        onDismiss()
        write(h, "Switch GitHub account", request(p, "gh_account").put("login", login ?: JSONObject.NULL)) { done(it) }
    }
    AlertDialog(onDismissRequest = onDismiss, title = { Text("GitHub account") },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState())) {
                RadioRow("Automatic", chosen == null, "Uses an account that can see ${r.str("repo") ?: "the repository"}") { pick(null) }
                for (a in r.strings("accounts")) RadioRow(a, chosen == a) { pick(a) }
            }
        },
        confirmButton = { TextButton(onClick = onDismiss) { Text("Close") } })
}

@Composable
private fun MainActivity.BranchDialog(h: Host, p: Panel, r: JSONObject, onDismiss: () -> Unit, done: () -> Unit) {
    val branches = r.items("branches")
    AlertDialog(onDismissRequest = onDismiss, title = { Text("Switch branch") },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState())) {
                if (branches.isEmpty()) Meta("No branches")
                for (b in branches) {
                    val current = b.optBoolean("current")
                    RadioRow(b.optString("name"), current, if (b.optBoolean("remote_only")) "Only on the remote" else null) {
                        onDismiss()
                        if (!current) write(h, "Switch to ${b.optString("name")}", request(p, "git_switch")
                            .put("branch", b.optString("name")).put("remote_only", b.optBoolean("remote_only"))) { done() }
                    }
                }
            }
        },
        confirmButton = { TextButton(onClick = onDismiss) { Text("Close") } })
}

@Composable
private fun TrackDialog(onDismiss: () -> Unit, onSave: (String, String) -> Unit) {
    var url by rememberSaveable { mutableStateOf("") }
    var note by rememberSaveable { mutableStateOf("") }
    val ok = url.trim().startsWith("http")
    AlertDialog(onDismissRequest = onDismiss, title = { Text("Track a pull request") },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                OutlinedTextField(url, { url = it.trim() }, label = { Text("Web address") }, singleLine = true,
                    placeholder = { Text("https://github.com/owner/repo/pull/12") }, modifier = Modifier.fillMaxWidth(),
                    keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Uri, autoCorrectEnabled = false, imeAction = ImeAction.Next))
                OutlinedTextField(note, { note = it }, label = { Text("What it's for (optional)") }, maxLines = 4,
                    modifier = Modifier.fillMaxWidth(), keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.Sentences))
            }
        },
        confirmButton = { TextButton(onClick = { onSave(url.trim(), note.trim()) }, enabled = ok) { Text("Track") } },
        dismissButton = { TextButton(onClick = onDismiss) { Text("Cancel") } })
}

// ---------------------------------------------------------------- Pull requests

@Composable
private fun MainActivity.PullsTab(h: Host, p: Panel) {
    var filter by choice(h, p, "pr-filter", "open")
    val load = rememberLoad(h, request(p, "pulls").put("filter", filter)) { d ->
        if (d.items("prs").any { it.optString("checks_state") == "pending" }) 30000L else 0L
    }
    Column {
        Row(Modifier.horizontalScroll(rememberScrollState()).padding(horizontal = 16.dp, vertical = 8.dp),
            horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            for ((value, label) in listOf("open" to "Open", "merged" to "Merged", "closed" to "Closed"))
                FilterChip(filter == value, { filter = value }, { Text(label) })
        }
        Loading(h, load, PaddingValues(0.dp)) { d ->
            val prs = d.items("prs")
            LazyColumn(contentPadding = PaddingValues(start = 16.dp, end = 16.dp, bottom = 16.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp)) {
                if (prs.isEmpty()) item { EmptyState("No $filter pull requests", "") }
                items(prs, key = { it.optInt("number") }) { pr ->
                    PrRow(pr) { push(p.copy(op = "pull", number = pr.optInt("number"))) }
                }
            }
        }
    }
}

@Composable
private fun PrRow(pr: JSONObject, onClick: () -> Unit) {
    val state = pr.optString("state")
    Card(onClick = onClick, modifier = Modifier.fillMaxWidth(), colors = surfaceCard()) {
        Column(Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
            Row(verticalAlignment = Alignment.Top) {
                Text("#${pr.optInt("number")}", style = MaterialTheme.typography.titleSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant)
                Spacer(Modifier.width(8.dp))
                Text(pr.optString("title"), style = MaterialTheme.typography.titleSmall, modifier = Modifier.weight(1f),
                    maxLines = 3, overflow = TextOverflow.Ellipsis)
            }
            Meta("${pr.optString("author")} · ${pr.optString("head")} → ${pr.optString("base")}")
            Row(Modifier.horizontalScroll(rememberScrollState()), horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                Pill(capitalized(state), tone(state))
                pr.optString("checks_state").let { Pill(checksLabel(it), tone(it)) }
                pr.optString("review_decision").let { Pill(reviewLabel(it), tone(it)) }
                Pill("+${pr.optInt("additions")} −${pr.optInt("deletions")}")
                if (pr.optInt("comments") > 0) Pill("${pr.optInt("comments")} comments")
                for (label in pr.strings("labels")) Pill(label, Tone.Done)
            }
            Meta("Updated ${agoIso(pr.str("updated_at"))}")
        }
    }
}

// ---------------------------------------------------------------- Actions

@Composable
private fun MainActivity.RunsTab(h: Host, p: Panel) {
    var filter by choice(h, p, "run-filter", "all")
    val load = rememberLoad(h, request(p, "runs").put("filter", filter)) { d ->
        if (d.items("runs").any { it.optBoolean("active") }) 10000L else 0L
    }
    Column {
        Row(Modifier.horizontalScroll(rememberScrollState()).padding(horizontal = 16.dp, vertical = 8.dp),
            horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            for ((value, label) in listOf("all" to "All", "running" to "Running", "failed" to "Failed"))
                FilterChip(filter == value, { filter = value }, { Text(label) })
        }
        Loading(h, load, PaddingValues(0.dp)) { d ->
            val runs = d.items("runs")
            LazyColumn(contentPadding = PaddingValues(start = 16.dp, end = 16.dp, bottom = 16.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp)) {
                if (runs.isEmpty()) item {
                    EmptyState(when (filter) { "running" -> "Nothing running"; "failed" -> "No failed runs"; else -> "No workflow runs" }, "")
                }
                items(runs, key = { it.optLong("id") }) { run ->
                    Card(onClick = { push(p.copy(op = "run", id = run.optLong("id"), extra = run.toString())) },
                        modifier = Modifier.fillMaxWidth(), colors = surfaceCard()) {
                        ListItem(
                            overlineContent = { Text("${run.optString("workflow")} #${run.optInt("number")}") },
                            headlineContent = { Text(run.optString("title"), maxLines = 2, overflow = TextOverflow.Ellipsis) },
                            supportingContent = {
                                Text(listOf(run.optString("branch"), run.optString("event"), run.optString("actor"),
                                    agoIso(run.str("started_at"))).filter { it.isNotBlank() }.joinToString(" · "),
                                    maxLines = 2, overflow = TextOverflow.Ellipsis)
                            },
                            leadingContent = { StateIcon(run.optString("state")) },
                            colors = listColors())
                    }
                }
            }
        }
    }
}

@Composable
private fun StateIcon(state: String, size: androidx.compose.ui.unit.Dp = 20.dp) {
    val s = MaterialTheme.colorScheme
    when (state) {
        "running" -> CircularProgressIndicator(Modifier.size(size), strokeWidth = 2.dp, color = s.tertiary)
        "queued" -> Icon(Icons.Filled.DateRange, "Queued", Modifier.size(size), tint = s.tertiary)
        "passed" -> Icon(Icons.Filled.CheckCircle, "Passed", Modifier.size(size), tint = Color(0xFF2E9E5B))
        "failed" -> Icon(Icons.Filled.Warning, "Failed", Modifier.size(size), tint = s.error)
        "cancelled" -> Icon(Icons.Filled.Clear, "Cancelled", Modifier.size(size), tint = s.outline)
        else -> Icon(Icons.AutoMirrored.Filled.KeyboardArrowRight, capitalized(state), Modifier.size(size), tint = s.outline)
    }
}

@Composable
internal fun MainActivity.RunScreen(h: Host, p: Panel) {
    val runId = p.id
    val initial = remember(p.extra) { runCatching { JSONObject(p.extra) }.getOrNull() }
    val runs = rememberLoad(h, request(p, "runs").put("filter", "all")) { d ->
        if (d.items("runs").find { it.optLong("id") == runId }?.optBoolean("active") == true) 5000L else 0L
    }
    val run = runs.data?.items("runs")?.find { it.optLong("id") == runId } ?: initial
    val active = run?.optBoolean("active") == true
    val jobs = rememberLoad(h, request(p, "jobs").put("run", runId)) { d ->
        if (active || d.items("jobs").any { it.active() }) 5000L else 0L
    }
    var fix by remember { mutableStateOf<JSONObject?>(null) }
    fun reload() { runs.reload(); jobs.reload() }
    val title = run?.let { "${it.optString("workflow")} #${it.optInt("number")}" } ?: "Workflow run"
    Screen(title, run?.optString("title"), load = jobs.load ?: runs.load, onBack = { back() }, actions = {
        IconButton(onClick = { reload() }) { Icon(Icons.Filled.Refresh, "Reload") }
        Overflow { close ->
            DropdownMenuItem(text = { Text("Open on GitHub") }, leadingIcon = { Icon(Icons.Filled.Share, null) },
                onClick = { close(); browse(run?.str("url")) }, enabled = run?.str("url") != null)
        }
    }) { padding ->
        Loading(h, jobs, padding) { d ->
            val list = d.items("jobs")
            val failed = list.any { it.optString("state") == "failed" }
            val can = h.online && !working
            LazyColumn(contentPadding = padding.plus(16.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                if (run != null) item {
                    Card(Modifier.fillMaxWidth(), colors = surfaceCard()) {
                        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                            Row(horizontalArrangement = Arrangement.spacedBy(6.dp), verticalAlignment = Alignment.CenterVertically) {
                                StateIcon(run.optString("state"), 18.dp)
                                Pill(run.optString("state_label"), tone(run.optString("state")))
                                if (run.optInt("attempt") > 1) Pill("Attempt ${run.optInt("attempt")}")
                            }
                            Text(run.optString("title"), style = MaterialTheme.typography.titleMedium)
                            Meta(listOf(run.optString("branch"), run.optString("event"), run.optString("actor"))
                                .filter { it.isNotBlank() }.joinToString(" · "))
                            Meta(listOf("Started " + agoIso(run.str("started_at")),
                                durationBetween(run.str("started_at"), if (active) null else run.str("updated_at")))
                                .filter { it.isNotBlank() && it != "Started " }.joinToString(" · "))
                            Row(Modifier.horizontalScroll(rememberScrollState()).padding(top = 4.dp),
                                horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                if (active) OutlinedButton(onClick = {
                                    write(h, "Cancel run", request(p, "run_cancel").put("run", runId)) { reload() }
                                }, enabled = can) { Text("Cancel") }
                                else {
                                    if (failed) FilledTonalButton(onClick = {
                                        write(h, "Rerun failed jobs", request(p, "run_rerun").put("run", runId).put("failed_only", true)) { reload() }
                                    }, enabled = can) { Text("Rerun failed") }
                                    FilledTonalButton(onClick = {
                                        write(h, "Rerun all jobs", request(p, "run_rerun").put("run", runId).put("failed_only", false)) { reload() }
                                    }, enabled = can) { Text("Rerun all") }
                                }
                                if (failed) Button(onClick = { fix = request(p, "fix").put("kind", "run").put("run", runId) }, enabled = can) {
                                    Icon(Icons.Filled.Build, null, Modifier.size(18.dp)); Spacer(Modifier.width(6.dp)); Text("Fix with agent")
                                }
                            }
                        }
                    }
                }
                if (list.isEmpty()) item { EmptyState(if (active) "Waiting for jobs…" else "No jobs", "") }
                items(list, key = { it.optLong("id") }) { job ->
                    JobCard(job, can,
                        onLog = { push(p.copy(op = "log", id = job.optLong("id"), run = runId, extra = job.toString())) },
                        onFix = { fix = request(p, "fix").put("kind", "job").put("run", runId).put("job", job.optLong("id")) })
                }
            }
        }
    }
    fix?.let { FixDialog(h, p, it) { fix = null } }
}

@Composable
private fun JobCard(job: JSONObject, can: Boolean, onLog: () -> Unit, onFix: () -> Unit) {
    val state = job.optString("state")
    val steps = job.items("steps")
    var open by rememberSaveable(job.optLong("id")) { mutableStateOf(state == "failed" || job.active()) }
    Card(Modifier.fillMaxWidth(), colors = surfaceCard()) {
        Column(Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
            Row(Modifier.fillMaxWidth().clickable { open = !open }, verticalAlignment = Alignment.CenterVertically) {
                StateIcon(state)
                Spacer(Modifier.width(10.dp))
                Text(job.optString("name"), style = MaterialTheme.typography.titleSmall, modifier = Modifier.weight(1f))
                Meta(durationBetween(job.str("started_at"), job.str("completed_at")))
                Icon(if (open) Icons.Filled.KeyboardArrowUp else Icons.Filled.KeyboardArrowDown, if (open) "Hide steps" else "Show steps")
            }
            if (open) for ((i, step) in steps.withIndex()) {
                val st = step.optString("state")
                Row(verticalAlignment = Alignment.CenterVertically) {
                    ToneDot(tone(st), 8.dp)
                    Spacer(Modifier.width(8.dp))
                    Text("${i + 1}. ${step.optString("name")}", style = MaterialTheme.typography.bodySmall, modifier = Modifier.weight(1f),
                        color = if (st == "skipped") MaterialTheme.colorScheme.outline else Color.Unspecified)
                    Meta(if (st == "passed") durationBetween(step.str("started_at"), step.str("completed_at")) else step.optString("state_label"))
                }
            }
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                TextButton(onClick = onLog) { Text("Log") }
                if (state == "failed") TextButton(onClick = onFix, enabled = can) { Text("Fix with agent") }
            }
        }
    }
}

@Composable
internal fun MainActivity.LogScreen(h: Host, p: Panel) {
    val job = remember(p.extra) { runCatching { JSONObject(p.extra) }.getOrNull() }
    val load = rememberLoad(h, request(p, "log").put("job", p.id))
    var fix by remember { mutableStateOf(false) }
    Screen(job?.optString("name") ?: "Job log", "Log", load = load.load, onBack = { back() }, actions = {
        IconButton(onClick = load.reload) { Icon(Icons.Filled.Refresh, "Reload") }
        if (job?.optString("state") == "failed") IconButton(onClick = { fix = true }, enabled = h.online && !working) {
            Icon(Icons.Filled.Build, "Fix with agent")
        }
        Overflow { close ->
            DropdownMenuItem(text = { Text("Open on GitHub") }, leadingIcon = { Icon(Icons.Filled.Share, null) },
                onClick = { close(); browse(job?.str("url")) }, enabled = job?.str("url") != null)
        }
    }) { padding ->
        Loading(h, load, padding) { d ->
            val lines = d.strings("lines")
            Surface(color = Color(0xFF101114), contentColor = Color(0xFFE3E3E6), modifier = Modifier.fillMaxSize().padding(padding)) {
                Column(Modifier.verticalScroll(rememberScrollState()).horizontalScroll(rememberScrollState()).padding(12.dp)) {
                    if (lines.isEmpty()) Text("No log yet.", color = Color(0xFF9AA0A6))
                    SelectionContainer {
                        Text(lines.joinToString("\n"), fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall, softWrap = false)
                    }
                }
            }
        }
    }
    if (fix) FixDialog(h, p, request(p, "fix").put("kind", "job").put("run", p.run).put("job", p.id)) { fix = false }
}

// ---------------------------------------------------------------- Other repos

@Composable
private fun MainActivity.TrackedTab(h: Host, p: Panel) {
    val load = rememberLoad(h, request(p, "tracked"))
    var selected by remember { mutableStateOf<String?>(null) }
    fun send(title: String, body: JSONObject, done: () -> Unit = {}) =
        write(h, title, body) { if (it.has("prs")) load.set(it); done() }
    Loading(h, load, PaddingValues(0.dp)) { d ->
        val prs = d.items("prs")
        LazyColumn(contentPadding = PaddingValues(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            item {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Meta("Pull requests and patches this project's threads sent to other repositories.", Modifier.weight(1f))
                    TextButton(onClick = { send("Check pull requests", request(p, "tracked_refresh")) },
                        enabled = h.online && !working && prs.isNotEmpty()) { Text("Check all") }
                }
            }
            if (prs.isEmpty()) item {
                EmptyState("Nothing tracked", "Pull requests that agents open elsewhere show up here. Track one yourself with the Track button.")
            }
            items(prs, key = { it.optString("url") }) { pr -> TrackedRow(pr) { selected = pr.optString("url") } }
            item { Spacer(Modifier.height(72.dp)) }
        }
        val pr = prs.find { it.optString("url") == selected }
        if (pr != null) TrackedSheet(h, p, pr, onDismiss = { selected = null }) { title, body, done -> send(title, body, done) }
    }
}

@Composable
private fun TrackedRow(pr: JSONObject, onClick: () -> Unit) {
    Card(onClick = onClick, modifier = Modifier.fillMaxWidth(), colors = surfaceCard()) {
        Column(Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
            Text("${pr.optString("forge_label")} · ${pr.optString("reference")}", style = MaterialTheme.typography.labelMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant, maxLines = 1, overflow = TextOverflow.Ellipsis)
            Text(pr.str("title") ?: pr.optString("url"), style = MaterialTheme.typography.titleSmall, maxLines = 3,
                overflow = TextOverflow.Ellipsis)
            Row(Modifier.horizontalScroll(rememberScrollState()), horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                Pill(pr.optString("status_label"), tone(pr.optString("status")))
                if (pr.optString("checks") != "none") Pill(pr.optString("checks_label"), tone(pr.optString("checks")))
                if (pr.optString("review") != "none") Pill(pr.optString("review_label"), tone(pr.optString("review")))
            }
            pr.str("note")?.let { Text(it, style = MaterialTheme.typography.bodyMedium) }
            pr.str("error")?.let { Meta(it, color = MaterialTheme.colorScheme.error) }
            val checked = pr.optLong("checked")
            if (checked > 0) Meta("Checked ${agoSeconds(checked)}")
        }
    }
}

@Composable
private fun MainActivity.TrackedSheet(h: Host, p: Panel, pr: JSONObject, onDismiss: () -> Unit,
                                      send: (String, JSONObject, () -> Unit) -> Unit) {
    val url = pr.optString("url")
    var dialog by remember { mutableStateOf("") }
    val can = h.online && !working
    ModalBottomSheet(onDismissRequest = onDismiss) {
        Column(Modifier.padding(horizontal = 16.dp).padding(bottom = 24.dp).verticalScroll(rememberScrollState()),
            verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Text(pr.str("title") ?: pr.optString("reference"), style = MaterialTheme.typography.titleMedium)
            Meta(url)
            listOfNotNull(pr.str("author")?.let { "By $it" },
                if (pr.str("head") != null && pr.str("base") != null) "${pr.optString("head")} → ${pr.optString("base")}" else null,
                pr.str("folder")).forEach { Meta(it) }
            Spacer(Modifier.height(8.dp))
            Text("Status", style = MaterialTheme.typography.labelLarge)
            Row(Modifier.horizontalScroll(rememberScrollState()), horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                for (s in listOf("open", "draft", "merged", "closed"))
                    FilterChip(pr.optString("status") == s, {
                        if (pr.optString("status") != s) send("Set status", request(p, "tracked_status").put("url", url).put("status", s)) {}
                    }, { Text(capitalized(s)) }, enabled = can)
            }
            ListItem(headlineContent = { Text("Open in browser") }, leadingContent = { Icon(Icons.Filled.Share, null) },
                colors = listColors(), modifier = Modifier.clickable { browse(url) })
            pr.str("thread_title")?.let { title ->
                ListItem(headlineContent = { Text("Open thread") }, supportingContent = { Text(title, maxLines = 1, overflow = TextOverflow.Ellipsis) },
                    leadingContent = { Icon(Icons.AutoMirrored.Filled.KeyboardArrowRight, null) },
                    colors = listColors(), modifier = Modifier.clickable { onDismiss(); openThread(pr.optString("thread")) })
            }
            if (pr.optString("forge") in setOf("github", "gitlab")) ListItem(headlineContent = { Text("Check status now") },
                leadingContent = { Icon(Icons.Filled.Refresh, null) }, colors = listColors(),
                modifier = Modifier.clickable(enabled = can) { send("Check pull request", request(p, "tracked_refresh").put("url", url)) {} })
            ListItem(headlineContent = { Text(if (pr.str("note") == null) "Add a note" else "Edit note") },
                leadingContent = { Icon(Icons.Filled.Edit, null) }, colors = listColors(),
                modifier = Modifier.clickable(enabled = can) { dialog = "note" })
            ListItem(headlineContent = { Text("Stop tracking", color = MaterialTheme.colorScheme.error) },
                leadingContent = { Icon(Icons.Filled.Delete, null, tint = MaterialTheme.colorScheme.error) }, colors = listColors(),
                modifier = Modifier.clickable(enabled = can) { dialog = "untrack" })
        }
    }
    when (dialog) {
        "note" -> LongTextDialog("Note", "What it's for", "Save", initial = pr.optString("note"), allowEmpty = true,
            enabled = !working, onDismiss = { dialog = "" }) { text ->
            send("Save note", request(p, "tracked_note").put("url", url).put("text", text)) { dialog = "" }
        }
        "untrack" -> ConfirmDialog("Stop tracking?", "${pr.optString("reference")} leaves this list. Nothing changes on the forge.",
            "Stop tracking", destructive = true, onDismiss = { dialog = "" }) {
            dialog = ""
            send("Stop tracking", request(p, "untrack").put("url", url)) { onDismiss() }
        }
    }
}

// ---------------------------------------------------------------- One pull request

private val sections = listOf("conversation" to "Conversation", "files" to "Files", "commits" to "Commits")

@Composable
internal fun MainActivity.PullScreen(h: Host, p: Panel) {
    val n = p.number
    val load = rememberLoad(h, request(p, "pull").put("number", n))
    val repo = rememberLoad(h, request(p, "gh"))
    var live by remember { mutableStateOf<JSONObject?>(null) }
    var section by choice(h, p, "pr-section", "conversation")
    var dialog by remember { mutableStateOf("") }
    var fix by remember { mutableStateOf<JSONObject?>(null) }
    var replyTo by remember { mutableLongStateOf(0L) }
    var commentOn by remember { mutableStateOf<Pair<String, DiffLine>?>(null) }
    val draftKey = "${h.name}:${p.project}:$n"
    val pending = drafts[draftKey].orEmpty()
    val d = load.data
    val pr = d?.optJSONObject("pr") ?: JSONObject()
    // The checks poll overrides the detail's state until the detail loads again.
    LaunchedEffect(d) { live = null }
    val checksState = live?.optString("checks_state") ?: pr.optString("checks_state")
    val mergeable = live?.optString("mergeable") ?: d?.optString("mergeable").orEmpty()
    val waiting = d != null && (checksState == "pending" || mergeable == "UNKNOWN")
    // Keyed on the detail too, so polling starts again after a reload for a new head.
    LaunchedEffect(d, waiting, h.online) {
        if (!waiting || !h.online) return@LaunchedEffect
        while (isActive) {
            delay(10000)
            val status = try { Hosts.panel(h, request(p, "checks").put("number", n)) }
            catch (e: CancellationException) { throw e }
            catch (e: Exception) { break }
            if (status.optString("head_sha") != d?.optString("head_sha")) { load.reload(); break }
            live = status
        }
    }
    val state = live?.optString("state") ?: pr.optString("state")
    val headSha = live?.optString("head_sha") ?: d?.optString("head_sha").orEmpty()
    val open = state == "open" || state == "draft"
    val can = h.online && !working && d != null
    fun send(title: String, op: String, extra: JSONObject.() -> Unit = {}, done: () -> Unit = {}) {
        val body = request(p, op).put("number", n)
        body.extra()
        write(h, title, body) { done(); load.reload() }
    }
    Screen(pr.str("title") ?: "Pull request #$n", "#$n · ${repo.data?.str("repo") ?: p.name}", load = load.load, onBack = { back() }, actions = {
        IconButton(onClick = load.reload) { Icon(Icons.Filled.Refresh, "Reload") }
        Overflow { close ->
            DropdownMenuItem(text = { Text("Open in browser") }, leadingIcon = { Icon(Icons.Filled.Share, null) },
                onClick = { close(); browse(pr.str("url")) }, enabled = pr.str("url") != null)
            if (d != null && !d.optBoolean("checked_out") && open) DropdownMenuItem(text = { Text("Check out") },
                leadingIcon = { Icon(Icons.Filled.Check, null) }, enabled = can,
                onClick = { close(); send("Check out #$n", "pr_checkout") { repo.reload() } })
            if (state == "draft") DropdownMenuItem(text = { Text("Ready for review") }, leadingIcon = { Icon(Icons.Filled.Done, null) },
                enabled = can, onClick = { close(); send("Mark #$n ready", "pr_ready") })
            if (open && (d?.optInt("behind_by") ?: 0) > 0) DropdownMenuItem(text = { Text("Update branch") },
                leadingIcon = { Icon(Icons.Filled.Refresh, null) }, enabled = can,
                onClick = { close(); send("Update branch", "pr_update_branch", { put("sha", headSha) }) })
            DropdownMenuItem(text = { Text("Address all feedback") }, leadingIcon = { Icon(Icons.Filled.Build, null) },
                enabled = can, onClick = { close(); fix = request(p, "fix").put("kind", "feedback").put("number", n) })
            if (open) DropdownMenuItem(text = { Text("Close pull request") }, leadingIcon = { Icon(Icons.Filled.Close, null) },
                enabled = can, onClick = { close(); dialog = "close" })
            else if (state == "closed") DropdownMenuItem(text = { Text("Reopen") }, leadingIcon = { Icon(Icons.Filled.Refresh, null) },
                enabled = can, onClick = { close(); send("Reopen #$n", "pr_open", { put("open", true) }) })
        }
    }, bottom = {
        if (d != null) Box(Modifier.fillMaxWidth().windowInsetsPadding(WindowInsets.navigationBars).padding(horizontal = 12.dp, vertical = 8.dp)) {
            Row(Modifier.align(Alignment.CenterEnd).floating().padding(horizontal = 12.dp, vertical = 4.dp),
                verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                if (pending.isNotEmpty()) AssistChip(onClick = { dialog = "drafts" },
                    label = { Text("${pending.size} pending") }, leadingIcon = { Icon(Icons.Filled.Edit, null, Modifier.size(18.dp)) })
                OutlinedButton(onClick = { dialog = "comment" }, enabled = can) { Text("Comment") }
                Button(onClick = { dialog = "review" }, enabled = can && open) { Text("Review") }
            }
        }
    }) { padding ->
        Loading(h, load, padding) { detail ->
            val files = detail.items("files")
            val parsed = remember(detail) {
                files.associate { f -> f.optString("path") to diffLines(f.optString("patch")).filter { it.hunk || it.old != null || it.new != null } }
            }
            val openFiles = remember(n) { mutableStateMapOf<String, Boolean>() }
            LazyColumn(contentPadding = padding.plus(16.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                item("header") {
                    PrHeader(detail, live, state, checksState, mergeable, open, can,
                        onUpdate = { send("Update branch", "pr_update_branch", { put("sha", headSha) }) })
                }
                item("sections") {
                    SecondaryTabRow(selectedTabIndex = sections.indexOfFirst { it.first == section }.coerceAtLeast(0),
                        containerColor = Color.Transparent, divider = {}) {
                        for ((value, label) in sections) Tab(selected = section == value, onClick = { section = value }, text = {
                            Text(when (value) {
                                "files" -> "$label (${files.size})"
                                "commits" -> "$label (${detail.items("commits").size})"
                                else -> label
                            }, maxLines = 1)
                        })
                    }
                }
                when (section) {
                    "files" -> {
                        if (files.isEmpty()) item { EmptyState("No changes", "") }
                        for (f in files) {
                            val path = f.optString("path")
                            val shown = openFiles[path] ?: (files.size <= 3)
                            item("f:$path") {
                                FileHeader(f, shown, pending.count { it.path == path }) { openFiles[path] = !shown }
                            }
                            if (shown) {
                                val lines = parsed[path].orEmpty()
                                if (lines.isEmpty()) item("e:$path") { Meta("No text changes (binary, or only renamed).", Modifier.padding(start = 8.dp)) }
                                val cap = minOf(lines.size, 4000)
                                items(cap, key = { "l:$path:$it" }) { i ->
                                    val line = lines[i]
                                    val target = line.target
                                    DiffRow(line, pending.any { it.path == path && target != null && it.side == target.first && it.line == target.second },
                                        onClick = if (target != null && open) { { commentOn = path to line } } else null)
                                }
                                if (lines.size > cap) item("more:$path") { Meta("${lines.size - cap} more lines. Open the pull request in the browser to see them.") }
                            }
                        }
                    }
                    "commits" -> {
                        val commits = detail.items("commits")
                        if (commits.isEmpty()) item { EmptyState("No commits", "") }
                        items(commits, key = { "c:" + it.optString("sha") }) { c ->
                            Card(Modifier.fillMaxWidth(), colors = surfaceCard()) {
                                ListItem(overlineContent = { Text(c.optString("sha").take(7), fontFamily = FontFamily.Monospace) },
                                    headlineContent = { Text(c.optString("headline"), maxLines = 3, overflow = TextOverflow.Ellipsis) },
                                    supportingContent = { Text("${c.optString("author")} · ${agoIso(c.str("at"))}") },
                                    colors = listColors())
                            }
                        }
                    }
                    else -> conversation(detail, can, open, state, repo.data,
                        onReply = { replyTo = it; dialog = "reply" },
                        onResolve = { node, resolved -> send(if (resolved) "Resolve conversation" else "Unresolve conversation", "pr_resolve",
                            { put("thread", node).put("resolved", resolved) }) },
                        onFix = { fix = request(p, "fix").put("number", n).apply(it) },
                        onReady = { send("Mark #$n ready", "pr_ready") },
                        onMerge = { method, delete, tidy ->
                            send("Merge #$n", "pr_merge", {
                                put("method", method).put("delete_branch", delete).put("tidy", tidy).put("sha", headSha)
                            }) { repo.reload() }
                        })
                }
            }
        }
    }
    val me = d?.str("me")
    val own = me != null && me == pr.optString("author")
    when (dialog) {
        "comment" -> LongTextDialog("Comment on #$n", "Comment", "Comment", enabled = !working, onDismiss = { dialog = "" }) { text ->
            send("Comment", "pr_comment", { put("text", text) }) { dialog = "" }
        }
        "reply" -> LongTextDialog("Reply", "Reply", "Reply", enabled = !working, onDismiss = { dialog = "" }) { text ->
            send("Reply", "pr_reply", { put("to", replyTo).put("text", text) }) { dialog = "" }
        }
        "close" -> LongTextDialog("Close #$n?", "Comment (optional)", "Close pull request", allowEmpty = true, enabled = !working,
            destructive = true, onDismiss = { dialog = "" }) { text ->
            send("Close #$n", "pr_open", { put("open", false); if (text.isNotEmpty()) put("text", text) }) { dialog = "" }
        }
        "review" -> ReviewDialog(pending.size, own, !working, onDismiss = { dialog = "" }) { event, text ->
            val sent = pending
            send(when (event) { "approve" -> "Approve #$n"; "request_changes" -> "Request changes"; else -> "Send review" }, "pr_review", {
                // The commit the user saw, so line comments land on the diff they were written against.
                put("event", event).put("text", text).put("sha", d?.optString("head_sha").orEmpty())
                    .put("drafts", JSONArray(sent.map { it.json() }))
            }) {
                dialog = ""
                drafts[draftKey] = drafts[draftKey].orEmpty() - sent.toSet()
            }
        }
        "drafts" -> DraftsDialog(pending, onDismiss = { dialog = "" }) { removed -> drafts[draftKey] = pending - removed }
    }
    commentOn?.let { (path, line) ->
        val target = line.target ?: return@let
        LongTextDialog("Comment on ${path.substringAfterLast('/')}:${target.second}", "Comment", "Add to review",
            onDismiss = { commentOn = null }, above = { CodeBlock(line.text) }) { text ->
            drafts[draftKey] = pending + Draft(path, target.first, target.second, text)
            commentOn = null
            say("Added. It goes with your next review.")
        }
    }
    fix?.let { FixDialog(h, p, it) { fix = null } }
}

@Composable
private fun MainActivity.PrHeader(d: JSONObject, live: JSONObject?, state: String, checksState: String, mergeable: String,
                                  open: Boolean, can: Boolean, onUpdate: () -> Unit) {
    val pr = d.getJSONObject("pr")
    val checks = live?.items("checks") ?: pr.items("checks")
    val review = live?.optString("review_decision") ?: pr.optString("review_decision")
    val mergeState = live?.optString("merge_state") ?: d.optString("merge_state")
    var showChecks by rememberSaveable { mutableStateOf(checksState == "failing") }
    Card(Modifier.fillMaxWidth(), colors = surfaceCard()) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                Pill(capitalized(state), tone(state))
                Pill(reviewLabel(review), tone(review))
                if (d.optBoolean("checked_out")) Pill("Checked out", Tone.Done)
            }
            Text(pr.optString("title"), style = MaterialTheme.typography.titleLarge)
            Meta("${pr.optString("author")} wants to merge ${pr.optString("head")} into ${pr.optString("base")}")
            Meta("+${pr.optInt("additions")} −${pr.optInt("deletions")} in ${pr.optInt("changed_files")} files · opened ${agoIso(d.str("created_at"))}")
            val labels = pr.strings("labels")
            if (labels.isNotEmpty()) Row(Modifier.horizontalScroll(rememberScrollState()), horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                for (l in labels) Pill(l, Tone.Done)
            }
            if (checks.isNotEmpty()) {
                HorizontalDivider()
                Row(Modifier.fillMaxWidth().clickable { showChecks = !showChecks }.padding(vertical = 4.dp),
                    verticalAlignment = Alignment.CenterVertically) {
                    ToneDot(tone(checksState))
                    Spacer(Modifier.width(8.dp))
                    val failing = checks.count { it.optString("state") == "failing" }
                    val running = checks.count { it.optString("state") == "pending" }
                    Text(listOfNotNull(checksLabel(checksState).ifEmpty { "Checks" },
                        "$failing failing".takeIf { failing > 0 }, "$running running".takeIf { running > 0 },
                        "${checks.size} total").joinToString(" · "), style = MaterialTheme.typography.bodyMedium, modifier = Modifier.weight(1f))
                    Icon(if (showChecks) Icons.Filled.KeyboardArrowUp else Icons.Filled.KeyboardArrowDown, if (showChecks) "Hide checks" else "Show checks")
                }
                if (showChecks) for (c in checks) {
                    Row(Modifier.fillMaxWidth().clickable(enabled = c.str("url") != null) { browse(c.str("url")) }.padding(vertical = 4.dp, horizontal = 4.dp),
                        verticalAlignment = Alignment.CenterVertically) {
                        ToneDot(tone(c.optString("state")), 8.dp)
                        Spacer(Modifier.width(8.dp))
                        Text(c.optString("name"), style = MaterialTheme.typography.bodySmall, modifier = Modifier.weight(1f),
                            maxLines = 2, overflow = TextOverflow.Ellipsis)
                        Meta(c.optString("status"))
                    }
                }
            }
            if (open) {
                HorizontalDivider()
                val (text, t) = mergeText(mergeable, mergeState)
                Row(verticalAlignment = Alignment.CenterVertically) {
                    ToneDot(t)
                    Spacer(Modifier.width(8.dp))
                    Text(text, style = MaterialTheme.typography.bodyMedium)
                }
                val behind = d.optInt("behind_by")
                if (behind > 0) Row(verticalAlignment = Alignment.CenterVertically) {
                    Meta("${if (behind == 1) "1 commit" else "$behind commits"} behind ${pr.optString("base")}", Modifier.weight(1f))
                    TextButton(onClick = onUpdate, enabled = can) { Text("Update branch") }
                }
            }
        }
    }
}

/** The conversation section: description, reviews and comments, line comment threads and the merge box. */
private fun androidx.compose.foundation.lazy.LazyListScope.conversation(
    d: JSONObject, can: Boolean, open: Boolean, state: String, repo: JSONObject?,
    onReply: (Long) -> Unit, onResolve: (String, Boolean) -> Unit, onFix: (JSONObject.() -> Unit) -> Unit,
    onReady: () -> Unit, onMerge: (String, Boolean, Boolean) -> Unit,
) {
    item("body") {
        Card(Modifier.fillMaxWidth(), colors = surfaceCard()) {
            Column(Modifier.padding(16.dp)) {
                val body = d.optString("body")
                if (body.isNotBlank()) Markdown(body) else Meta("No description provided.")
            }
        }
    }
    val timeline = d.items("timeline")
    items(timeline, key = { "t:" + it.optInt("index") }) { item ->
        Card(Modifier.fillMaxWidth(), colors = surfaceCard()) {
            Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                    Text(item.optString("author"), style = MaterialTheme.typography.titleSmall)
                    val review = item.str("review")
                    Pill(verdictLabel(review), tone(review))
                    Spacer(Modifier.weight(1f))
                    Meta(agoIso(item.str("at")))
                }
                val body = item.optString("body")
                if (body.isNotBlank()) {
                    Markdown(body)
                    TextButton(onClick = { onFix { put("kind", "review").put("index", item.optInt("index")) } }, enabled = can,
                        contentPadding = PaddingValues(horizontal = 0.dp)) { Text("Address with agent") }
                }
            }
        }
    }
    val threads = d.items("threads")
    if (threads.isNotEmpty()) item("threads") {
        SectionHeader("Line comments · ${threads.count { !it.optBoolean("resolved") }} open of ${threads.size}")
    }
    items(threads, key = { "r:" + it.optLong("root") }) { t -> ReviewThread(t, can, onReply, onResolve, onFix) }
    if (open) item("merge") { MergeBox(repo, d.optJSONObject("stacked_notes"), state, can, onReady, onMerge) }
}

@Composable
private fun ReviewThread(t: JSONObject, can: Boolean, onReply: (Long) -> Unit, onResolve: (String, Boolean) -> Unit,
                         onFix: (JSONObject.() -> Unit) -> Unit) {
    val resolved = t.optBoolean("resolved")
    var shown by rememberSaveable(t.optLong("root")) { mutableStateOf(!resolved) }
    val s = MaterialTheme.colorScheme
    Card(Modifier.fillMaxWidth(), colors = surfaceCard()) {
        Column(Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
            Row(Modifier.fillMaxWidth().clickable { shown = !shown }, verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                val line = if (t.isNull("line")) null else t.optInt("line")
                Text(t.optString("path") + (line?.let { ":$it" } ?: ""), fontFamily = FontFamily.Monospace,
                    style = MaterialTheme.typography.labelMedium, modifier = Modifier.weight(1f), maxLines = 2, overflow = TextOverflow.Ellipsis)
                if (line == null) Pill("Outdated")
                if (resolved) Pill("Resolved", Tone.Done)
                Icon(if (shown) Icons.Filled.KeyboardArrowUp else Icons.Filled.KeyboardArrowDown, null)
            }
            if (!shown) return@Column
            val hunk = t.optString("diff_hunk").lines().takeLast(8).joinToString("\n")
            if (hunk.isNotBlank()) CodeBlock(hunk, annotated = remember(hunk) { diff(hunk, Color(0xFF2E9E5B), s.error, s.tertiary) })
            for (c in t.items("comments")) {
                Column(Modifier.padding(top = 4.dp), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Text(c.optString("author"), style = MaterialTheme.typography.labelLarge, fontWeight = FontWeight.SemiBold,
                            modifier = Modifier.weight(1f))
                        Meta(agoIso(c.str("at")))
                    }
                    Markdown(c.optString("body"))
                }
            }
            Row(Modifier.horizontalScroll(rememberScrollState()), horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                TextButton(onClick = { onReply(t.optLong("root")) }, enabled = can) { Text("Reply") }
                t.str("node")?.let { node ->
                    TextButton(onClick = { onResolve(node, !resolved) }, enabled = can) { Text(if (resolved) "Unresolve" else "Resolve") }
                }
                TextButton(onClick = { onFix { put("kind", "thread").put("root", t.optLong("root")) } }, enabled = can) { Text("Address with agent") }
            }
        }
    }
}

@Composable
private fun MergeBox(repo: JSONObject?, stackedNotes: JSONObject?, state: String, can: Boolean, onReady: () -> Unit,
                     onMerge: (String, Boolean, Boolean) -> Unit) {
    val info = repo?.optJSONObject("info") ?: JSONObject()
    val allowed = listOf("squash" to "allow_squash", "merge" to "allow_merge", "rebase" to "allow_rebase")
        .filter { info.optBoolean(it.second, true) }.map { it.first }.ifEmpty { listOf("squash") }
    val preferred = repo?.str("merge_method")?.takeIf { it in allowed } ?: allowed.first()
    var method by remember(preferred) { mutableStateOf(preferred) }
    var delete by rememberSaveable { mutableStateOf(true) }
    var tidy by remember(repo?.optBoolean("pull_after_merge")) { mutableStateOf(repo?.optBoolean("pull_after_merge") ?: true) }
    var confirming by remember { mutableStateOf(false) }
    Card(Modifier.fillMaxWidth(), colors = surfaceCard()) {
        Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
            Text("Merge", style = MaterialTheme.typography.titleMedium)
            if (state == "draft") {
                Meta("This is a draft. Mark it ready for review before merging.")
                FilledTonalButton(onClick = onReady, enabled = can) { Text("Ready for review") }
                return@Column
            }
            Row(Modifier.horizontalScroll(rememberScrollState()), horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                for (m in allowed) FilterChip(method == m, { method = m }, { Text(capitalized(m)) })
            }
            // Pull requests built on this one: what this method does to them.
            stackedNotes?.str(method)?.let {
                Text(it, style = MaterialTheme.typography.bodySmall,
                    color = if (method == "merge") MaterialTheme.colorScheme.onSurfaceVariant else MaterialTheme.colorScheme.error)
            }
            Row(Modifier.fillMaxWidth().clickable { delete = !delete }, verticalAlignment = Alignment.CenterVertically) {
                Checkbox(delete, null); Spacer(Modifier.width(8.dp)); Text("Delete the branch")
            }
            Row(Modifier.fillMaxWidth().clickable { tidy = !tidy }, verticalAlignment = Alignment.CenterVertically) {
                Checkbox(tidy, null); Spacer(Modifier.width(8.dp)); Text("Pull and tidy up the local branch")
            }
            Button(onClick = { confirming = true }, enabled = can && state == "open", modifier = Modifier.fillMaxWidth()) {
                Text(methodLabel(method))
            }
        }
    }
    if (confirming) ConfirmDialog("${methodLabel(method)}?",
        "This merges on GitHub" + (if (delete) " and deletes the branch" else "") + (if (tidy) ", then updates the local checkout." else "."),
        "Merge", onDismiss = { confirming = false }) {
        confirming = false
        onMerge(method, delete, tidy)
    }
}

@Composable
private fun FileHeader(f: JSONObject, shown: Boolean, drafts: Int, onClick: () -> Unit) {
    val kind = f.optString("kind")
    Card(onClick = onClick, modifier = Modifier.fillMaxWidth(), colors = surfaceCard()) {
        Row(Modifier.padding(horizontal = 14.dp, vertical = 10.dp), verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            Column(Modifier.weight(1f)) {
                Text(f.optString("path"), fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall,
                    maxLines = 3, overflow = TextOverflow.Ellipsis)
                Row(horizontalArrangement = Arrangement.spacedBy(6.dp), modifier = Modifier.padding(top = 4.dp)) {
                    if (kind != "modified") Pill(capitalized(kind), when (kind) { "added" -> Tone.Good; "deleted" -> Tone.Bad; else -> Tone.Neutral })
                    Pill("+${f.optInt("additions")} −${f.optInt("deletions")}")
                    if (drafts > 0) Pill("$drafts pending", Tone.Busy)
                }
            }
            Icon(if (shown) Icons.Filled.KeyboardArrowUp else Icons.Filled.KeyboardArrowDown, if (shown) "Collapse" else "Expand")
        }
    }
}

@Composable
private fun DiffRow(line: DiffLine, drafted: Boolean, onClick: (() -> Unit)?) {
    val s = MaterialTheme.colorScheme
    val color = diffColor(line.text)
    val background = when {
        drafted -> s.tertiaryContainer
        line.hunk -> s.surfaceContainerHigh
        line.text.startsWith("+") -> Color(0xFF2E9E5B).copy(alpha = 0.10f)
        line.text.startsWith("-") -> s.error.copy(alpha = 0.10f)
        else -> Color.Transparent
    }
    Row(Modifier.fillMaxWidth().background(background).then(if (onClick != null) Modifier.clickable(onClick = onClick) else Modifier)
        .padding(vertical = 1.dp)) {
        val gutter = MaterialTheme.typography.labelSmall.copy(fontFamily = FontFamily.Monospace)
        Text(line.old?.toString().orEmpty(), style = gutter, color = s.outline, modifier = Modifier.width(34.dp).padding(end = 4.dp),
            textAlign = androidx.compose.ui.text.style.TextAlign.End)
        Text(line.new?.toString().orEmpty(), style = gutter, color = s.outline, modifier = Modifier.width(34.dp).padding(end = 6.dp),
            textAlign = androidx.compose.ui.text.style.TextAlign.End)
        Text(line.text, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall,
            color = color ?: Color.Unspecified, modifier = Modifier.weight(1f))
    }
}

@Composable
private fun ReviewDialog(drafts: Int, own: Boolean, enabled: Boolean, onDismiss: () -> Unit, onSend: (String, String) -> Unit) {
    var event by rememberSaveable { mutableStateOf("comment") }
    var text by rememberSaveable { mutableStateOf("") }
    val ok = enabled && (event == "approve" || text.isNotBlank() || drafts > 0)
    AlertDialog(onDismissRequest = onDismiss, title = { Text("Review") },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                RadioRow("Comment", event == "comment", "General feedback without approving") { event = "comment" }
                RadioRow("Approve", event == "approve", if (own) "You can't approve your own pull request" else "Approve merging these changes") {
                    if (!own) event = "approve"
                }
                RadioRow("Request changes", event == "request_changes",
                    if (own) "You can't request changes on your own pull request" else "Feedback that must be addressed before merging") {
                    if (!own) event = "request_changes"
                }
                OutlinedTextField(text, { text = it }, label = { Text("Review comment") }, minLines = 3, maxLines = 10,
                    modifier = Modifier.fillMaxWidth().padding(top = 8.dp),
                    keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.Sentences))
                if (drafts > 0) Meta(if (drafts == 1) "1 line comment goes with it." else "$drafts line comments go with it.")
            }
        },
        confirmButton = { TextButton(onClick = { onSend(event, text.trim()) }, enabled = ok) { Text("Send review") } },
        dismissButton = { TextButton(onClick = onDismiss) { Text("Cancel") } })
}

@Composable
private fun DraftsDialog(drafts: List<Draft>, onDismiss: () -> Unit, onRemove: (Draft) -> Unit) {
    AlertDialog(onDismissRequest = onDismiss, title = { Text("Pending line comments") },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                if (drafts.isEmpty()) Meta("None. Tap a line under Files to comment on it.")
                else Meta("They're sent with your next review.")
                for (d in drafts) Row(verticalAlignment = Alignment.CenterVertically) {
                    Column(Modifier.weight(1f)) {
                        Text("${d.path}:${d.line}" + if (d.side == "LEFT") " (old)" else "", fontFamily = FontFamily.Monospace,
                            style = MaterialTheme.typography.labelMedium, maxLines = 2, overflow = TextOverflow.Ellipsis)
                        Text(d.body, style = MaterialTheme.typography.bodyMedium)
                    }
                    IconButton(onClick = { onRemove(d) }) { Icon(Icons.Filled.Close, "Remove") }
                }
            }
        },
        confirmButton = { TextButton(onClick = onDismiss) { Text("Close") } })
}
