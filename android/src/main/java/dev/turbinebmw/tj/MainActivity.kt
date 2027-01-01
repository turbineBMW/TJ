package dev.turbinebmw.tj

import android.content.Intent
import android.hardware.biometrics.BiometricManager.Authenticators.*
import android.hardware.biometrics.BiometricPrompt
import android.os.*
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.*
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.*
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.automirrored.filled.KeyboardArrowRight
import androidx.compose.material.icons.automirrored.filled.Send
import androidx.compose.material.icons.filled.*
import androidx.compose.material.icons.outlined.Notifications
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalWindowInfo
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.dp
import androidx.lifecycle.*
import androidx.work.*
import kotlinx.coroutines.*
import kotlinx.coroutines.flow.*
import org.json.JSONObject
import java.util.concurrent.TimeUnit

/**
 * A project tool opened from a computer, one level of the back stack: `diff`, `terminal`, `notes`,
 * `note` ([number] is the note), `github`, `pull` ([number] is the pull request), `run` ([id] is
 * the workflow run) or `log` ([id] is the job, [run] its run). [extra] carries JSON the next screen
 * shows before its own load, such as the run or job picked from a list.
 */
data class Panel(val project: String, val name: String, val op: String, val number: Int = 0,
                 val id: Long = 0, val run: Long = 0, val extra: String = "")

/** Where a screen is shown: alone, or on one side of an unfolded phone. */
enum class Pane { Single, List, Detail }
val LocalPane = staticCompositionLocalOf { Pane.Single }

/**
 * After the user confirms with a biometric or the device PIN, further commands run without
 * another prompt for this long, as long as the app stays in the foreground. Pairing and
 * forgetting a computer always ask again.
 */
private const val TRUST_MS = 5 * 60 * 1000L

/** How long a computer may keep a request waiting for news. */
private const val WAIT_MS = 20000L

@OptIn(ExperimentalMaterial3Api::class)
class MainActivity : ComponentActivity() {
    /** The dock's selection on a computer: `open`, `projects` or `alerts`. */
    internal var tab by mutableStateOf("open")
    /** The computer on screen, or empty for the start screen with all of them. */
    internal var host by mutableStateOf("")
    /** The project open in the projects tab. */
    internal var project by mutableStateOf("")
    internal var thread by mutableStateOf("")
    // These live in Hosts, like message drafts, so they survive rotation and other
    // configuration changes that recreate the activity.
    /** The open project tools, innermost last. Back pops one. */
    internal var panels: List<Panel>
        get() = Hosts.panels.value
        set(v) { Hosts.panels.value = v }
    private val panel get() = panels.lastOrNull()
    /** Tabs and filters per computer and project, kept while the app process lives. */
    internal val choices get() = Hosts.choices
    /** The last reply to each panel read, shown at once when the screen opens again. */
    internal val cache get() = Hosts.cache
    /** Line comments written on a pull request's files, sent with its next review. */
    internal val drafts get() = Hosts.reviewDrafts
    /** The computer and ID of the password prompt being answered. */
    internal var asked by mutableStateOf<Pair<String,String>?>(null)
    private var pairing by mutableStateOf(false)
    private var pairLink by mutableStateOf("")
    private var certificate by mutableStateOf<String?>(null)
    internal var working by mutableStateOf(false)
    private var signal: CancellationSignal? = null
    private var trustedUntil = 0L
    private val snackbar = SnackbarHostState()
    private val kick = MutableStateFlow(0)
    /** Refreshes at once, for a computer that can't say by itself that something changed. */
    internal fun wake() { kick.update { it+1 } }
    /** When the command under way was sent. */
    private var sent by mutableStateOf<Load?>(null)
    private val network = object: android.net.ConnectivityManager.NetworkCallback() {
        private var last: android.net.Network? = null
        override fun onAvailable(n: android.net.Network) { if (last!=null && last!=n) { Link.moved(); wake() }; last=n }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        // The app's own bars reach behind the system's; its scrim would cut them off.
        window.isNavigationBarContrastEnforced = false
        Hosts.init(this)
        certificate = Certificate.alias
        savedInstanceState?.let {
            tab = it.getString("tab") ?: "open"
            project = it.getString("project").orEmpty()
            host = it.getString("host").orEmpty()
            thread = it.getString("thread").orEmpty()
            pairing = it.getBoolean("pairing")
        }
        if (Build.VERSION.SDK_INT>=33 && checkSelfPermission(android.Manifest.permission.POST_NOTIFICATIONS)!=android.content.pm.PackageManager.PERMISSION_GRANTED)
            requestPermissions(arrayOf(android.Manifest.permission.POST_NOTIFICATIONS),1)
        WorkManager.getInstance(this).enqueueUniquePeriodicWork("availability",ExistingPeriodicWorkPolicy.KEEP,
            PeriodicWorkRequestBuilder<CheckHosts>(15,TimeUnit.MINUTES)
                .setConstraints(Constraints.Builder().setRequiredNetworkType(NetworkType.CONNECTED).build()).build())
        // A fresh start opens no project tools; a recreated activity keeps the ones open.
        if (savedInstanceState==null) { panels=emptyList(); host=Hosts.home.value; open(intent) }
        lifecycleScope.launch { repeatOnLifecycle(Lifecycle.State.STARTED) { pollLoop() } }
        Push.renew()
        // For bells on computers that can't push; started here, since Android lets only an app on screen do it.
        lifecycleScope.launch { repeatOnLifecycle(Lifecycle.State.STARTED) { Push.live.collect { live ->
            if (!live.isNullOrEmpty() && !Hosts.monitoring.value) startForegroundService(Intent(this@MainActivity,Monitor::class.java))
        } } }
        setContent {
            val dark = isSystemInDarkTheme()
            val colors = if (dark) dynamicDarkColorScheme(this) else dynamicLightColorScheme(this)
            MaterialTheme(colorScheme=colors) {
                Surface(Modifier.fillMaxSize(),color=MaterialTheme.colorScheme.surface) { App() }
            }
        }
    }

    /** What is on screen of one computer: nothing of it, its lists, or those and a [thread]. */
    private data class Aim(val near: Boolean,val thread: String)

    /** Keeps every computer up to date while the app is on screen, each on its own. */
    private suspend fun pollLoop() {
        Hosts.foreground = true
        try {
            Hosts.all.map { it.keys }.distinctUntilChanged().collectLatest { names ->
                coroutineScope { for (name in names) launch { follow(name) } }
            }
        } finally { Hosts.foreground = false }
    }

    /**
     * A computer on screen gets a request that it answers as soon as something changes, over and
     * over. An older TJ can't, and is asked every few seconds. Others are asked every 30 seconds.
     */
    private suspend fun follow(name: String) = snapshotFlow {
        Aim(host.isEmpty() || host==name,if (host==name && panels.isEmpty()) thread else "")
    }.distinctUntilChanged().collectLatest { aim ->
        // The first one doesn't wait, so the screen knows soon whether what it shows is current.
        var fresh=false
        while (true) {
            val seen=kick.value
            val before=Hosts.all.value[name] ?: return@collectLatest
            val waits=aim.near && fresh && before.live && before.online
            val worked=Hosts.refresh(name,aim.thread,if (waits) WAIT_MS else 0L,quiet=fresh || !aim.near)
            fresh=worked
            // The connection went while it waited. Find out at once what is left.
            if (waits && !worked) continue
            val now=Hosts.all.value[name] ?: return@collectLatest
            val pause=when {
                !aim.near -> 30000L
                // A reply that streams in changes all the time. A few updates a second are plenty.
                worked && now.live -> 200L
                else -> pollDelay(aim.thread.isNotEmpty(),Hosts.lively(listOf(now)))
            }
            withTimeoutOrNull(pause) { kick.first { it!=seen } }
        }
    }

    override fun onStart() {
        super.onStart()
        getSystemService(android.net.ConnectivityManager::class.java).registerDefaultNetworkCallback(network)
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        outState.putString("tab",tab)
        outState.putString("host",host)
        outState.putString("thread",thread)
        outState.putString("project",project)
        outState.putBoolean("pairing",pairing)
    }

    override fun onStop() {
        // Leaving the app ends the confirmation window.
        trustedUntil = 0L
        getSystemService(android.net.ConnectivityManager::class.java).unregisterNetworkCallback(network)
        lifecycleScope.launch(Dispatchers.IO) { Hosts.flush() }
        super.onStop()
    }

    override fun onNewIntent(intent: Intent) { super.onNewIntent(intent); open(intent) }
    override fun onDestroy() { signal?.cancel(); super.onDestroy() }
    private fun open(intent: Intent) {
        val data = intent.data ?: return
        if (data.scheme=="tj" && data.host=="pair") {
            // A pairing QR code scanned with the camera app: fill in the form, but let the user
            // look at the address and tap Pair, since any app or web page can send such a link.
            if (pairingLink(data.toString())!=null) pairLink = data.toString()
            panels = emptyList()
            pairing = true
            return
        }
        val path = data.pathSegments ?: return
        tab = "open"
        project = ""
        host = path.getOrNull(0).orEmpty().takeIf { it in Hosts.all.value }.orEmpty()
        thread = if (host.isEmpty()) "" else path.getOrNull(1).orEmpty()
        asked = if (host.isEmpty()) null else data.getQueryParameter("prompt")?.let { host to it }
        panels = emptyList()
        pairing = false
    }

    internal fun say(s: String) { lifecycleScope.launch { snackbar.showSnackbar(s,withDismissAction=true) } }

    internal fun failure(e: Exception, write: Boolean) = when (e) {
        is java.io.IOException -> if (write) "No reply from the computer. Refresh and check before trying again."
            else "Can't reach the relay. Check your connection."
        else -> e.message?.let { if (it=="Unsupported operation") "Update TJ on the computer to use this." else it } ?: "Request failed"
    }

    /** Runs [action] after a biometric or PIN check, or at once inside the confirmation window. */
    internal fun confirm(title: String, fresh: Boolean=false, write: Boolean=true, detail: String?=null, action: suspend () -> Unit) {
        if (working) return
        fun run() {
            working=true
            sent=Load(android.os.SystemClock.elapsedRealtime())
            lifecycleScope.launch {
                try { action() }
                catch (e: CancellationException) { throw e }
                catch (e: Exception) { say(failure(e,write)) }
                finally { working=false; sent=null }
            }
        }
        if (!fresh && android.os.SystemClock.elapsedRealtime()<trustedUntil) { run(); return }
        working=true
        signal=CancellationSignal()
        BiometricPrompt.Builder(this).setTitle(title).setSubtitle("Confirm it's you")
            .apply { if (detail!=null) setDescription(detail) }
            .setAllowedAuthenticators(BIOMETRIC_STRONG or DEVICE_CREDENTIAL).build()
            .authenticate(signal!!,mainExecutor,object: BiometricPrompt.AuthenticationCallback() {
                override fun onAuthenticationError(code: Int,reason: CharSequence) {
                    working=false
                    if (code!=BiometricPrompt.BIOMETRIC_ERROR_USER_CANCELED && code!=BiometricPrompt.BIOMETRIC_ERROR_CANCELED)
                        say(reason.toString())
                }
                override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult) {
                    // One that always asks is about that one thing, such as a password, and unlocks nothing else.
                    if (!fresh) trustedUntil=android.os.SystemClock.elapsedRealtime()+TRUST_MS
                    working=false
                    run()
                }
            })
    }

    private fun act(h: Host,op: String,text: String="",body: JSONObject=JSONObject(),done: ()->Unit={}) {
        val target=thread
        confirm(op.replaceFirstChar { it.uppercase() }+" · "+shortName(h.name)) {
            val result=Hosts.command(h,target,body.put("op",op).put("text",text))
            if (host==h.name && thread==target) { thread=result; done() }
            wake()
        }
    }

    /** Sends [text] to a thread. It stands in the conversation at once, and comes back as a draft if it fails. */
    private fun send(h: Host,id: String,text: String) {
        val key=h.name+":"+id
        confirm("Send · "+shortName(h.name)) {
            Hosts.sending[key]=text
            Hosts.drafts.remove(key)
            try { Hosts.command(h,id,JSONObject().put("op","send").put("text",text)); wake() }
            catch (e: Exception) {
                if (Hosts.drafts[key].isNullOrBlank()) Hosts.drafts[key]=text
                throw e
            } finally { Hosts.sending.remove(key) }
        }
    }

    internal fun push(p: Panel) { panels=panels+p }

    internal fun show(h: String,id: String) {
        if (host!=h) { tab="open"; project="" }
        panels=emptyList(); host=h; thread=id
    }

    /** Shows [tool] of a project, or the open thread for an empty one. */
    private fun use(t: Tools,tool: String) {
        val target=if (tool.isEmpty()) emptyList() else listOf(Panel(t.project,t.name,tool))
        if (tool=="terminal") confirm("View terminal on ${shortName(t.host.name)}",write=false) { panels=target } else panels=target
    }

    internal fun back() {
        when {
            pairing -> pairing=false
            panels.isNotEmpty() -> panels=panels.dropLast(1)
            thread.isNotEmpty() -> thread=""
            project.isNotEmpty() -> project=""
            tab!="open" -> tab="open"
            else -> host=""
        }
    }

    private fun select(name: String) {
        project=""
        tab=name
    }

    @Composable private fun App() {
        val hosts by Hosts.all.collectAsState()
        val h=hosts[host]
        BackHandler(pairing || host.isNotEmpty()) { back() }
        LaunchedEffect(h==null) { if (h==null) { host=""; thread=""; project=""; tab="open"; panels=emptyList() } }
        asked?.let { (name,id) ->
            val from=hosts[name]
            val prompt=from?.prompts?.find { it.getString("id")==id }
            // Answered on the computer, or timed out. While only the relay has reported it, or
            // the app was just opened from its notification, its text is still on the way.
            if (from!=null && prompt!=null && prompt.has("kind")) PromptDialog(from,prompt)
            else {
                PromptLoading(name)
                if (from==null || (from.online && prompt==null)) LaunchedEffect(id) {
                    delay(4000)
                    if (asked?.second==id) { asked=null; say("That prompt is gone. It was answered on the computer, or it timed out.") }
                }
            }
        }
        val fold by remember { androidx.window.layout.WindowInfoTracker.getOrCreate(this).windowLayoutInfo(this) }.collectAsState(null)
        val (width,height)=with(LocalDensity.current) { LocalWindowInfo.current.containerSize.let { it.width.toDp() to it.height.toDp() } }
        // Half open like a book, each page gets one pane.
        val crease=fold?.displayFeatures?.filterIsInstance<androidx.window.layout.FoldingFeature>()
            ?.find { it.isSeparating && it.orientation==androidx.window.layout.FoldingFeature.Orientation.VERTICAL }
            ?.let { with(LocalDensity.current) { it.bounds.left.toDp() } }
        val side=listPane(width.value,height.value)?.let { crease ?: it.dp }
        val saved=androidx.compose.runtime.saveable.rememberSaveableStateHolder()
        // Moved rather than made again when the phone folds, so lists stay where they were scrolled.
        val list=remember { movableContentOf { hosts: Map<String,Host> ->
            val on=hosts[host]
            val inside=if (tab=="projects") on?.projects?.find { it.getString("id")==project } else null
            saved.SaveableStateProvider("list:${on?.name}:${if (on==null) "" else tab}:${inside?.getString("id")}") {
                when {
                    on==null -> StartScreen(hosts.values)
                    inside!=null -> ProjectScreen(on,inside)
                    tab=="projects" -> ProjectsScreen(on)
                    tab=="alerts" -> AlertsScreen(on,hosts.values)
                    else -> OpenScreen(on,hosts.values)
                }
            }
        } }
        Row(Modifier.fillMaxSize().background(MaterialTheme.colorScheme.surfaceContainer)) {
            if (side!=null) {
                CompositionLocalProvider(LocalPane provides Pane.List) {
                    Box(Modifier.width(side).consumeWindowInsets(WindowInsets.safeDrawing.only(WindowInsetsSides.End))) { list(hosts) }
                }
            }
            CompositionLocalProvider(LocalPane provides if (side!=null) Pane.Detail else Pane.Single) {
                Box(Modifier.weight(1f).then(if (side!=null) Modifier.consumeWindowInsets(WindowInsets.safeDrawing.only(WindowInsetsSides.Start)) else Modifier)) {
                    if (pairing || h!=null && (panel!=null || thread.isNotEmpty())) Detail(h,saved)
                    else if (side==null) list(hosts)
                    else Screen("") { padding ->
                        EmptyState("Nothing open",if (h==null) "Pick a computer or a thread on the left." else "Pick a thread on the left.",Modifier.padding(padding).padding(top=120.dp))
                    }
                }
            }
        }
    }

    /** The tools of the project on screen, offered beside its thread. [current] is empty on the thread itself. */
    private class Tools(val host: Host,val project: String,val name: String,val current: String,val thread: Boolean)
    private val LocalTools=staticCompositionLocalOf<Tools?> { null }
    private val tools=listOf("" to "Thread","diff" to "Changes","github" to "GitHub","terminal" to "Terminal","notes" to "Notes")

    @Composable private fun Detail(h: Host?,saved: androidx.compose.runtime.saveable.SaveableStateHolder) {
        if (pairing || h==null) { PairScreen(); return }
        val p=panel
        val first=panels.firstOrNull()
        val at=h.projects.find { o -> if (first!=null) o.getString("id")==first.project else o.items("threads").any { it.getString("id")==thread } }
        // Notes, pull requests and runs opened from a thread keep their tool selected.
        val current=when (first?.op) { null -> ""; "note" -> "notes"; "pull","run","log" -> "github"; else -> first.op }
        val mine=at?.let { Tools(h,it.getString("id"),it.getString("name"),current,thread.isNotEmpty()) }
        // Keeps each page where it was scrolled while another is shown.
        val page="detail:${h.name}:"+if (p==null) thread else "${p.project}:${p.op}:${p.number}:${p.id}:${p.run}"
        CompositionLocalProvider(LocalTools provides mine) {
            saved.SaveableStateProvider(page) {
                when (p?.op) {
                    null -> ConversationScreen(h,h.threads.find { it.getString("id")==thread })
                    "notes" -> NotesScreen(h,p)
                    "note" -> NoteScreen(h,p)
                    "github" -> GitHubScreen(h,p)
                    "pull" -> PullScreen(h,p)
                    "run" -> RunScreen(h,p)
                    "log" -> LogScreen(h,p)
                    else -> PanelScreen(h,p)
                }
            }
        }
    }

    /** Folded, a thread and its project's tools share one menu at the top left. */
    @Composable private fun ToolMenu(t: Tools) {
        var open by remember { mutableStateOf(false) }
        Box {
            IconButton(onClick={open=true}) { Icon(Icons.Filled.Menu,"Thread and project tools") }
            DropdownMenu(open,{open=false}) { ToolItems(t) { open=false } }
        }
    }

    @Composable private fun ToolItems(t: Tools,close: ()->Unit) {
        for ((tool,label) in tools) if (tool.isNotEmpty() || t.thread) DropdownMenuItem(text={Text(label)},
            leadingIcon={ if (tool==t.current) Icon(Icons.Filled.Check,"Shown") },
            onClick={ close(); use(t,tool) },enabled=tool.isEmpty() || t.host.online && !working)
    }

    /** Unfolded, there is room to show them as tabs. */
    @Composable private fun ToolTabs(t: Tools) {
        val s=MaterialTheme.colorScheme
        Row(Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()).padding(start=12.dp,end=12.dp,bottom=8.dp),
            horizontalArrangement=Arrangement.spacedBy(4.dp)) {
            for ((tool,label) in tools) if (tool.isNotEmpty() || t.thread) {
                val on=tool==t.current
                val enabled=tool.isEmpty() || t.host.online && !working
                Box(Modifier.height(40.dp).clip(CircleShape).background(if (on) s.secondaryContainer else Color.Transparent)
                    .selectable(on,enabled=enabled,role=androidx.compose.ui.semantics.Role.Tab) { use(t,tool) }.padding(horizontal=16.dp),
                    contentAlignment=Alignment.Center) {
                    Text(label,style=MaterialTheme.typography.labelLarge,
                        color=(if (on) s.onSecondaryContainer else s.onSurfaceVariant).copy(alpha=if (enabled || on) 1f else 0.4f))
                }
            }
        }
    }

    /** The bottom bar of a computer's lists. */
    @Composable private fun Dock() {
        val hosts by Hosts.all.collectAsState()
        val watch by Hosts.watch.collectAsState()
        val waits=hosts[host]?.let(::waitsOn) ?: 0
        NavigationBar(Modifier.glass(LocalBackdrop.current!!).height(64.dp+WindowInsets.navigationBars.asPaddingValues().calculateBottomPadding()),
            containerColor=Color.Transparent,tonalElevation=0.dp) {
            for ((name,label,icon) in listOf(
                Triple("open","Open",Glyphs.Chat),
                Triple("projects","Projects",Glyphs.Folder),
                Triple("alerts","Alerts",if (watch.live) Icons.Filled.Notifications else Icons.Outlined.Notifications))) {
                NavigationBarItem(tab==name,{ select(name) },{
                    BadgedBox({ if (name=="open" && waits>0) Badge { Text("$waits") } }) { Icon(icon,null) }
                },label={Text(label)})
            }
        }
    }

    /** How many requests and prompts on [h] wait on the user. */
    private fun waitsOn(h: Host)=h.prompts.size+h.threads.count { it.optJSONObject("event")?.optString("kind") in waiting }

    /**
     * A page with its title. Alone on the screen, the page scrolls behind a glass top bar. Beside
     * another, the title stands on the background and the page is a lighter sheet under it.
     * What [bottom] draws floats over the page either way.
     */
    @Composable internal fun Screen(
        title: String, subtitle: String?=null, load: Load?=null, onBack: (()->Unit)?=null,
        actions: @Composable RowScope.()->Unit={}, bottom: @Composable ()->Unit={},
        fab: @Composable ()->Unit={}, content: @Composable (PaddingValues)->Unit,
    ) {
        val page=rememberBackdrop()
        val pane=LocalPane.current
        val sheet=pane!=Pane.Single
        val tools=LocalTools.current
        // Beside the list, only a page inside a tool has something to go back to; the tabs do the rest.
        val goBack=onBack.takeIf { pane!=Pane.Detail || pairing || panels.size>1 }
        val s=MaterialTheme.colorScheme
        // A command belongs to the page it was given on, not to the list beside it.
        val (lag,elapsed)=lagOf(sent.takeIf { pane!=Pane.List } ?: load)
        val late=if (lag==Lag.Late) lateText(shortName(host),elapsed) else null
        Scaffold(containerColor=if (sheet) s.surfaceContainer else s.surface,
            topBar={
                Column(if (sheet) Modifier else Modifier.glass(page)) {
                    TopAppBar(title={
                        Column {
                            Text(title,maxLines=1,overflow=TextOverflow.Ellipsis)
                            val under=late ?: subtitle
                            if (!under.isNullOrEmpty()) Text(under,style=MaterialTheme.typography.labelMedium,
                                color=s.onSurfaceVariant,maxLines=1,overflow=TextOverflow.Ellipsis)
                        }
                    },navigationIcon={
                        Row {
                            if (goBack!=null) IconButton(onClick=goBack) { Icon(Icons.AutoMirrored.Filled.ArrowBack,"Back") }
                            if (tools!=null && !sheet) ToolMenu(tools)
                        }
                    },actions=actions,colors=TopAppBarDefaults.topAppBarColors(containerColor=Color.Transparent,scrolledContainerColor=Color.Transparent))
                    if (tools!=null && sheet) ToolTabs(tools)
                    if (lag!=Lag.None) LinearProgressIndicator(Modifier.fillMaxWidth().height(2.dp))
                }
            },
            bottomBar={ CompositionLocalProvider(LocalBackdrop provides page) { bottom() } },floatingActionButton=fab,
            snackbarHost={ if (pane!=Pane.List) SnackbarHost(snackbar) }) { padding ->
            if (!sheet) Box(Modifier.fillMaxSize().backdrop(page)) { content(padding) }
            else Box(Modifier.fillMaxSize().padding(top=padding.calculateTopPadding(),
                start=if (pane==Pane.List) 6.dp else 2.dp,end=if (pane==Pane.List) 2.dp else 6.dp)
                .clip(RoundedCornerShape(topStart=28.dp,topEnd=28.dp)).background(s.surface)) {
                Box(Modifier.fillMaxSize().backdrop(page)) { content(PaddingValues(bottom=padding.calculateBottomPadding())) }
            }
        }
    }

    /** How late [load] is, counted while the screen shows it. */
    @Composable private fun lagOf(load: Load?): Pair<Lag,Long> {
        val elapsed by produceState(0L,load) {
            value=0
            while (load!=null) { value=android.os.SystemClock.elapsedRealtime()-load.since; delay(200) }
        }
        return if (load==null) Lag.None to 0L else lag(elapsed,load.quiet) to elapsed
    }

    /** The refresh of [h] under way, for the top of its screens. */
    @Composable private fun loadOf(h: Host): Load? {
        val loads by Hosts.loads.collectAsState()
        return loads[h.name]
    }

    internal fun statusLine(h: Host): String {
        if (h.status=="Checking") return "Connecting…"
        if (h.online) return "Connected"
        val last=if (h.last==0L) "never" else android.text.format.DateUtils.getRelativeTimeSpanString(h.last).toString()
        return "${h.status} · last contact $last"
    }

    @Composable internal fun Overflow(content: @Composable ColumnScope.(close: ()->Unit)->Unit) {
        var open by remember { mutableStateOf(false) }
        Box {
            IconButton(onClick={open=true}) { Icon(Icons.Filled.MoreVert,"More") }
            DropdownMenu(open,{open=false}) { content(this) { open=false } }
        }
    }

    // ---------------------------------------------------------------- Inbox

    private data class Attention(val host: Host,val project: String,val thread: JSONObject,val kind: String,val key: String)

    /** Every computer, and what needs the user on any of them. */
    @Composable private fun StartScreen(hosts: Collection<Host>) {
        val seen by Hosts.seen.collectAsState()
        val attention=hosts.flatMap { h ->
            h.projects.flatMap { p -> p.items("threads").mapNotNull { t ->
                val e=t.optJSONObject("event") ?: return@mapNotNull null
                Attention(h,p.getString("name"),t,e.getString("kind"),e.optString("key"))
            } }
        }.filter { it.kind in waiting || it.key !in seen }.sortedBy { if (it.kind in waiting) 0 else 1 }
        val waits=hosts.sumOf(::waitsOn)
        val subtitle=when {
            hosts.isEmpty() -> null
            waits>0 -> "$waits waiting on you"
            else -> "${hosts.count { it.online }} of ${hosts.size} computers connected"
        }
        val running=hosts.flatMap { h -> h.threads.filter { it.optBoolean("busy") && it.optJSONObject("event")?.optString("kind") !in waiting }.map { h to it } }
        val loads by Hosts.loads.collectAsState()
        Screen("TJ",subtitle,load=loads.values.filter { !it.quiet }.minByOrNull { it.since },actions={
            IconButton(onClick={pairing=true}) { Icon(Icons.Filled.Add,"Pair a computer") }
        }) { padding ->
            if (hosts.isEmpty()) {
                EmptyState("Pair a computer","Control TJ on your computers from this phone, wherever they are. Start pairing in TJ on the computer first.",
                    Modifier.padding(padding).padding(top=48.dp)) {
                    Button(onClick={pairing=true}) { Text("Pair a computer") }
                }
                return@Screen
            }
            LazyColumn(contentPadding=padding.plus(16.dp),verticalArrangement=Arrangement.spacedBy(8.dp)) {
                item { SectionHeader("Computers") }
                items(hosts.toList(),key={ it.name }) { h -> HostCard(h) }
                item { SectionHeader("Needs you") }
                for (h in hosts) items(h.prompts,key={ h.name+":"+it.getString("id") }) { PromptCard(h,it) }
                if (attention.isEmpty() && hosts.all { it.prompts.isEmpty() }) item {
                    Card(Modifier.fillMaxWidth(),colors=CardDefaults.cardColors(containerColor=MaterialTheme.colorScheme.surfaceContainerLow)) {
                        ListItem(headlineContent={Text("All caught up")},
                            supportingContent={Text("Questions, approvals and finished turns show up here.")},
                            leadingContent={Icon(Icons.Filled.CheckCircle,null,tint=MaterialTheme.colorScheme.primary)},
                            colors=listColors())
                    }
                }
                items(attention,key={ it.host.name+":"+it.thread.getString("id") }) { a ->
                    Card(onClick={ show(a.host.name,a.thread.getString("id")) },modifier=Modifier.fillMaxWidth()) {
                        ListItem(headlineContent={Text(a.thread.getString("title"),maxLines=2,overflow=TextOverflow.Ellipsis)},
                            overlineContent={Text(eventLabel(a.kind))},
                            supportingContent={Text(listOf(a.thread.optString("agent"),a.project,shortName(a.host.name)).joinToString(" · "))},
                            leadingContent={ThreadBadge(a.thread)},colors=listColors())
                    }
                }
                if (running.isNotEmpty()) item { SectionHeader("Running") }
                items(running,key={ (h,t) -> "running:"+h.name+":"+t.getString("id") }) { (h,t) ->
                    Card(Modifier.fillMaxWidth(),colors=CardDefaults.cardColors(containerColor=MaterialTheme.colorScheme.surfaceContainerLow)) { ThreadRow(h,t) }
                }
            }
        }
    }

    @Composable private fun AlertsScreen(h: Host,hosts: Collection<Host>) {
        val watch by Hosts.watch.collectAsState()
        val live by Push.live.collectAsState()
        // This computer's first: alerts cover them all.
        val belled=hosts.sortedBy { it.name!=h.name }.map { o -> o to o.threads.filter { bellKey(o.name,it.getString("id")) in watch.bells } }
            .filter { it.second.isNotEmpty() }
        HostPage(h,when {
            watch.everything -> "Every thread, as it happens"
            belled.isNotEmpty() -> "Only threads with the bell on"
            else -> "Checked about every 15 minutes"
        }) {
            item {
                Card(Modifier.fillMaxWidth().padding(8.dp),colors=surfaceCard()) {
                    ListItem(headlineContent={Text("Every thread")},
                        supportingContent={Text("Questions, approvals, passwords and finished turns on all your computers, at once.")},
                        trailingContent={Switch(watch.everything,{ on -> Hosts.setWatch { it.copy(everything=on) }; if (on) checkAllowed() })},
                        colors=listColors())
                }
            }
            if (watch.live) item {
                Text(if (live.isNullOrEmpty()) "Alerts arrive through Google push. Google sees when, but not what they say."
                    else "TJ keeps a connection to your relay open for alerts, because the relay isn't set up for Google push or couldn't be reached.",
                    Modifier.padding(horizontal=16.dp,vertical=8.dp),color=MaterialTheme.colorScheme.onSurfaceVariant)
            }
            if (belled.isEmpty()) {
                item { Header("Threads with the bell on") }
                item {
                    Text("Tap the bell in a thread to hear about that one only. With no bells and the switch above off, TJ checks every thread about every 15 minutes.",
                        Modifier.padding(horizontal=16.dp),color=MaterialTheme.colorScheme.onSurfaceVariant)
                }
            }
            for ((o,threads) in belled) {
                item { Header("Threads with the bell on"+if (hosts.size>1) " · ${shortName(o.name)}" else "") }
                items(threads,key={ o.name+":"+it.getString("id") }) { t ->
                    Row(verticalAlignment=Alignment.CenterVertically) {
                        Box(Modifier.weight(1f)) { ThreadRow(o,t,bell=false) }
                        Bell(o,t)
                    }
                }
            }
        }
    }

    /** Turns alerts for one thread on or off. Turning it on means this thread, not every one. */
    @Composable private fun Bell(h: Host,t: JSONObject) {
        val watch by Hosts.watch.collectAsState()
        val key=bellKey(h.name,t.getString("id"))
        val on=key in watch.bells
        IconToggleButton(on,{ now ->
            val all=watch.everything
            Hosts.setWatch { if (now) Watch(false,it.bells+key) else it.copy(bells=it.bells-key) }
            if (now && checkAllowed()) say(when {
                all -> "Alerts are now only for threads with the bell on"
                Hosts.watch.value.bells.size>1 -> "You'll hear about this thread too"
                else -> "You'll hear about this thread only"
            })
        }) {
            Icon(if (on) Icons.Filled.Notifications else Icons.Outlined.Notifications,if (on) "Alerts on for this thread" else "Alerts off for this thread")
        }
    }

    /** Says so when Android would hide the alerts just asked for. */
    private fun checkAllowed(): Boolean {
        val allowed=getSystemService(android.app.NotificationManager::class.java).areNotificationsEnabled()
        if (!allowed) say("Notifications are off for TJ. Turn them on in Android's settings.")
        return allowed
    }

    @Composable private fun HostCard(h: Host) {
        val home by Hosts.home.collectAsState()
        val isHome=home==h.name
        val running=h.threads.count { it.optBoolean("busy") }
        Card(onClick={ show(h.name,"") },modifier=Modifier.fillMaxWidth(),colors=surfaceCard()) {
            ListItem(headlineContent={Text(shortName(h.name),fontWeight=FontWeight.SemiBold)},
                supportingContent={
                    Text(if (h.online) "${h.projects.size} projects"+(if (running>0) " · $running running" else "")+(if (isHome) " · Default" else "")
                        else statusLine(h),color=if (h.online || h.status=="Checking") Color.Unspecified else MaterialTheme.colorScheme.error)
                },
                leadingContent={StatusDot(h.online,h.status=="Checking")},
                trailingContent={
                    IconToggleButton(isHome,{ on ->
                        Hosts.setHome(if (on) h.name else "")
                        say(if (on) "TJ now opens on ${shortName(h.name)}" else "TJ now opens on this screen")
                    }) { Icon(if (isHome) Icons.Filled.Star else Glyphs.StarOutline,if (isHome) "Default computer" else "Make default computer") }
                },colors=listColors())
        }
    }

    // ---------------------------------------------------------------- Pairing

    private fun pair(link: String) {
        val (address,secret)=pairingLink(link) ?: return
        if (working) return
        confirm("Pair with ${shortName(address)}",fresh=true,detail=address) {
            // The first time, Android asks which certificate to use and remembers it for TJ.
            if (Certificate.alias==null && !chooseCertificate(address)) error("TJ needs this phone's certificate to reach the relay.")
            Hosts.pair(address,secret)
            pairLink=""
            pairing=false
            host=address
            say("Paired with ${shortName(address)}")
        }
    }

    private suspend fun chooseCertificate(address: String=""): Boolean {
        val chosen=Certificate.choose(this,address.substringBefore('/').substringBefore(':').ifEmpty { null })
        certificate=Certificate.alias
        return chosen
    }

    /** Scans the QR code TJ shows on the computer with Google's scanner, which needs no camera permission. */
    private fun scan() {
        val options=com.google.mlkit.vision.codescanner.GmsBarcodeScannerOptions.Builder()
            .setBarcodeFormats(com.google.mlkit.vision.barcode.common.Barcode.FORMAT_QR_CODE).build()
        com.google.mlkit.vision.codescanner.GmsBarcodeScanning.getClient(this,options).startScan()
            .addOnSuccessListener { barcode ->
                val link=barcode.rawValue.orEmpty()
                if (pairingLink(link)==null) { say("That isn't a TJ pairing code. Start pairing in TJ on the computer."); return@addOnSuccessListener }
                pairLink=link
                // Scanning was the user's own action, so go straight to the confirmation.
                pair(link)
            }
            .addOnFailureListener { say("Can't open the scanner. Scan with the camera app, or paste the link instead.") }
    }

    @Composable private fun PairScreen() {
        val address=pairingLink(pairLink)?.first
        val ready=!working && address!=null
        Screen("Pair a computer",onBack={pairing=false}) { padding ->
            Column(Modifier.padding(padding).consumeWindowInsets(padding).imePadding().verticalScroll(rememberScrollState()).padding(16.dp),
                verticalArrangement=Arrangement.spacedBy(16.dp)) {
                Card(colors=CardDefaults.cardColors(containerColor=MaterialTheme.colorScheme.surfaceContainerLow)) {
                    Column(Modifier.padding(16.dp),verticalArrangement=Arrangement.spacedBy(8.dp)) {
                        for ((n,step) in listOf(
                            "On the computer, open TJ → Settings → General → Pair phone → Start pairing.",
                            "Scan the QR code it shows within a minute.",
                            "Confirm it's you to finish.").withIndex()) {
                            Row { Text("${n+1}.",Modifier.width(24.dp),fontWeight=FontWeight.SemiBold); Text(step) }
                        }
                    }
                }
                Button(onClick={ scan() },enabled=!working,modifier=Modifier.fillMaxWidth().height(56.dp)) {
                    Icon(Icons.Filled.Search,null)
                    Spacer(Modifier.width(8.dp))
                    Text("Scan QR code")
                }
                OutlinedCard(onClick={ lifecycleScope.launch { chooseCertificate() } },modifier=Modifier.fillMaxWidth()) {
                    ListItem(headlineContent={Text("This phone's certificate")},
                        supportingContent={Text(certificate ?: "Android asks for it when you pair. Install it in Android's settings first.")},
                        leadingContent={Icon(Icons.Filled.Lock,null)},trailingContent={Text(if (certificate==null) "Choose" else "Change",color=MaterialTheme.colorScheme.primary)})
                }
                Row(verticalAlignment=Alignment.CenterVertically) {
                    HorizontalDivider(Modifier.weight(1f))
                    Text("or paste the link",Modifier.padding(horizontal=12.dp),style=MaterialTheme.typography.labelMedium,
                        color=MaterialTheme.colorScheme.onSurfaceVariant)
                    HorizontalDivider(Modifier.weight(1f))
                }
                OutlinedTextField(pairLink,{pairLink=it.trim()},label={Text("Pairing link")},singleLine=true,
                    placeholder={Text("tj://pair?…")},modifier=Modifier.fillMaxWidth(),
                    isError=pairLink.isNotBlank() && address==null,
                    supportingText={Text(if (pairLink.isNotBlank() && address==null) "That isn't a TJ pairing link."
                        else address ?: "Run tj pair on the computer to get one.")},
                    keyboardOptions=KeyboardOptions(keyboardType=KeyboardType.Uri,autoCorrectEnabled=false,imeAction=ImeAction.Done),
                    keyboardActions=KeyboardActions(onDone={ pair(pairLink) }))
                FilledTonalButton(onClick={ pair(pairLink) },enabled=ready,modifier=Modifier.fillMaxWidth().height(52.dp)) { Text("Pair") }
            }
        }
    }

    // ---------------------------------------------------------------- Computer

    /** One of a computer's three lists. */
    @Composable private fun HostPage(h: Host,subtitle: String=statusLine(h),actions: @Composable RowScope.()->Unit={},rows: LazyListScope.()->Unit) {
        Screen(shortName(h.name),subtitle,load=loadOf(h),onBack={ thread=""; project=""; tab="open"; panels=emptyList(); host="" },
            actions=actions,bottom={ Dock() }) { padding ->
            LazyColumn(Modifier.fillMaxSize(),contentPadding=padding.plus(8.dp)) {
                if (!h.online && h.status!="Checking") item { Box(Modifier.padding(8.dp)) { Offline(h) } }
                rows()
            }
        }
    }

    @Composable private fun Header(text: String) = SectionHeader(text,Modifier.padding(start=12.dp))

    @Composable private fun OpenScreen(h: Host,hosts: Collection<Host>) {
        val elsewhere=hosts.filter { it.name!=h.name }.sumOf(::waitsOn)
        val names=h.projects.flatMap { p -> p.items("threads").map { it.getString("id") to p.getString("name") } }.toMap()
        HostPage(h) {
            if (elsewhere>0) item {
                Card(onClick={ thread=""; panels=emptyList(); host="" },modifier=Modifier.fillMaxWidth().padding(8.dp),
                    colors=CardDefaults.cardColors(containerColor=MaterialTheme.colorScheme.tertiaryContainer)) {
                    Text("$elsewhere waiting on you on ${if (hosts.size==2) "your other computer" else "other computers"}",Modifier.padding(16.dp))
                }
            }
            items(h.prompts,key={ "prompt:"+it.getString("id") }) { Box(Modifier.padding(8.dp)) { PromptCard(h,it) } }
            if (h.open.isEmpty()) item {
                EmptyState("Nothing open","Threads open in TJ on ${shortName(h.name)} show up here. Start one from a project.") {
                    Button(onClick={ select("projects") }) { Text("Projects") }
                }
            }
            items(h.open,key={ it.getString("id") }) { t -> ThreadRow(h,t,project=names[t.getString("id")]) }
            if (!h.sorted) item {
                Meta("Shows only threads with news. Update TJ on ${shortName(h.name)} to see everything open there.",Modifier.padding(16.dp))
            }
        }
    }

    @Composable private fun ProjectsScreen(h: Host) {
        var adding by remember { mutableStateOf(false) }
        var forgetting by remember { mutableStateOf(false) }
        HostPage(h,actions={
            IconButton(onClick={adding=true},enabled=h.online) { Icon(Icons.Filled.Add,"Add project") }
            Overflow { close ->
                DropdownMenuItem(text={Text("Forget this computer")},leadingIcon={Icon(Icons.Filled.Delete,null)},
                    onClick={close();forgetting=true})
            }
        }) {
            if (h.projects.isEmpty()) item {
                EmptyState("No projects","Add a folder on ${shortName(h.name)} to start threads in it.") {
                    Button(onClick={adding=true},enabled=h.online) { Text("Add project") }
                }
            }
            if (h.pinned.isNotEmpty()) {
                item { Header("Pinned") }
                items(h.pinned,key={ "pin:"+it.getString("id") }) { ProjectRow(it) }
            }
            if (h.projects.isNotEmpty()) item { Header("All projects") }
            items(h.projects,key={ it.getString("id") }) { ProjectRow(it) }
        }
        if (adding) TextDialog("Add project","Folder on ${shortName(h.name)}","~/Projects/example","Add",
            keyboard=KeyboardType.Uri,onDismiss={adding=false}) { path -> adding=false; act(h,"add",path) }
        if (forgetting) AlertDialog(onDismissRequest={forgetting=false},
            title={Text("Forget ${shortName(h.name)}?")},
            text={Text("This removes the pairing and cached history from this phone. Revoke the device on the computer as well if the phone was lost.")},
            confirmButton={TextButton(onClick={
                forgetting=false
                confirm("Forget ${shortName(h.name)}",fresh=true) { Hosts.remove(h.name); host="" }
            }) { Text("Forget",color=MaterialTheme.colorScheme.error) }},
            dismissButton={TextButton(onClick={forgetting=false}) { Text("Cancel") }})
    }

    @Composable private fun ProjectRow(p: JSONObject) {
        val threads=p.items("threads").filter { !it.optBoolean("archived") }
        val running=threads.count { it.optBoolean("busy") }
        ListItem(headlineContent={Text(p.getString("name"),maxLines=1,overflow=TextOverflow.Ellipsis)},
            supportingContent={Text(when (threads.size) { 0 -> "No threads"; 1 -> "1 thread"; else -> "${threads.size} threads" }+if (running>0) " · $running running" else "")},
            leadingContent={Icon(Glyphs.Folder,null,tint=MaterialTheme.colorScheme.onSurfaceVariant)},colors=listColors(),
            modifier=Modifier.clip(MaterialTheme.shapes.large).clickable { project=p.getString("id") })
    }

    @Composable internal fun Offline(h: Host) {
        Card(colors=CardDefaults.cardColors(containerColor=MaterialTheme.colorScheme.errorContainer)) {
            ListItem(headlineContent={Text("Showing cached data")},supportingContent={Text(statusLine(h))},
                leadingContent={Icon(Icons.Filled.Warning,null)},
                colors=ListItemDefaults.colors(containerColor=Color.Transparent,
                    headlineColor=MaterialTheme.colorScheme.onErrorContainer,supportingColor=MaterialTheme.colorScheme.onErrorContainer,
                    leadingIconColor=MaterialTheme.colorScheme.onErrorContainer))
        }
    }

    @Composable private fun ProjectScreen(h: Host,p: JSONObject) {
        val id=p.getString("id")
        val (archived,active)=p.items("threads").partition { it.optBoolean("archived") }
        var showArchived by rememberSaveable(id) { mutableStateOf(false) }
        Screen(p.getString("name"),shortName(h.name),load=loadOf(h),onBack={ project="" },bottom={ Dock() },actions={
            NewThread(h,id)
            // Without a thread to open first, this is the only way to the tools.
            Overflow { close -> ToolItems(Tools(h,id,p.getString("name"),"none",false),close) }
        }) { padding ->
            LazyColumn(Modifier.fillMaxSize(),contentPadding=padding.plus(8.dp)) {
                if (!h.online && h.status!="Checking") item { Box(Modifier.padding(8.dp)) { Offline(h) } }
                if (active.isEmpty()) item { EmptyState("No threads","Start one to put an agent to work in ${p.getString("name")}.") }
                items(active,key={ it.getString("id") }) { ThreadRow(h,it) }
                if (archived.isNotEmpty()) item {
                    TextButton(onClick={showArchived=!showArchived},modifier=Modifier.padding(horizontal=8.dp)) {
                        Text(if (showArchived) "Hide archived" else "${archived.size} archived")
                    }
                }
                if (showArchived) items(archived,key={ it.getString("id") }) { ThreadRow(h,it) }
            }
        }
    }

    @Composable private fun ThreadRow(h: Host,t: JSONObject,bell: Boolean=true,project: String?=null) {
        val id=t.getString("id")
        val watch by Hosts.watch.collectAsState()
        val open=LocalPane.current==Pane.List && host==h.name && thread==id
        val seen by Hosts.seen.collectAsState()
        val pose=poseOf(t,seen)
        val news=pose==Pose.Asking || pose==Pose.Done || pose==Pose.Stopped
        ListItem(headlineContent={Text(t.getString("title"),maxLines=1,overflow=TextOverflow.Ellipsis,
                fontWeight=if (news) FontWeight.SemiBold else null)},
            supportingContent={Text(buildAnnotatedString {
                poseLabel(pose,t)?.let { withStyle(SpanStyle(color=poseColor(pose))) { append(it) }; append(" · ") }
                append(listOfNotNull(if (t.optBoolean("archived")) "Archived" else null,project,t.getString("agent")).joinToString(" · "))
            },maxLines=1,overflow=TextOverflow.Ellipsis)},
            leadingContent={ThreadBadge(t,40.dp)},
            trailingContent=if (bell && bellKey(h.name,id) in watch.bells) ({ Icon(Icons.Filled.Notifications,"Alerts on",Modifier.size(18.dp)) }) else null,
            colors=ListItemDefaults.colors(containerColor=if (open) MaterialTheme.colorScheme.secondaryContainer else Color.Transparent),
            modifier=Modifier.clip(MaterialTheme.shapes.large).clickable { show(h.name,id) })
    }

    @Composable private fun NewThread(h: Host,project: String) {
        var menu by remember { mutableStateOf(false) }
        Box {
            FilledTonalButton(onClick={menu=true},enabled=h.online && !working,contentPadding=PaddingValues(horizontal=12.dp)) {
                Icon(Icons.Filled.Add,null,Modifier.size(18.dp)); Spacer(Modifier.width(4.dp)); Text("New thread")
            }
            DropdownMenu(expanded=menu,onDismissRequest={menu=false}) {
                for (agent in listOf("Default","Claude","Codex","Antigravity")) {
                    DropdownMenuItem(text={Text(if (agent=="Default") "Project default" else agent)},
                        leadingIcon={ if (agent!="Default") AgentLogo(agent,20.dp) },onClick={
                        menu=false
                        act(h,"new",body=JSONObject().put("project",project).put("agent",agent))
                    })
                }
            }
        }
    }

    // ---------------------------------------------------------------- Conversation

    @Composable private fun ConversationScreen(h: Host,t: JSONObject?) {
        if (t==null) {
            Screen("Thread",onBack={ back() }) { padding ->
                EmptyState("Thread unavailable","It may have been removed on ${shortName(h.name)}.",Modifier.padding(padding))
            }
            return
        }
        val id=t.getString("id")
        val detail=h.history[id]
        val rows=detail?.items("rows").orEmpty()
        val request=detail?.optJSONObject("request")
        val pending=detail?.optJSONObject("pending")
        val busy=t.optBoolean("busy")
        val archived=t.optBoolean("archived")
        var dialog by remember { mutableStateOf("") }
        // By a row's place in the thread, which stays as rows arrive: what was folded or unfolded, and the card shown in full.
        val folds=remember(id) { mutableStateMapOf<Int,Boolean>() }
        var full by rememberSaveable(id) { mutableIntStateOf(-1) }
        val eventKey=t.optJSONObject("event")?.optString("key")
        LaunchedEffect(eventKey) { Hosts.markSeen(h,id) }
        val subtitle=listOfNotNull(t.optString("agent"),detail?.optString("model")?.takeIf { it.isNotEmpty() },
            detail?.optDouble("cost",0.0)?.let(::costLabel)?.takeIf { it.isNotEmpty() }).joinToString(" · ")
        Screen(t.getString("title"),subtitle,load=loadOf(h),onBack={ back() },actions={
            Bell(h,t)
        },bottom={ Composer(h,t,busy,detail!=null) { dialog=it } }) { padding ->
            LazyColumn(Modifier.fillMaxSize(),contentPadding=padding.plus(16.dp),reverseLayout=true,
                verticalArrangement=Arrangement.spacedBy(12.dp)) {
                // Reversed: the newest item is first, so the list stays pinned to the bottom as rows arrive.
                items(h.prompts.filter { it.optString("thread").let { from -> from.isEmpty() || from==id } },key={ it.getString("id") }) { PromptCard(h,it) }
                Hosts.sending[h.name+":"+id]?.let { text -> item("sending") { Sending(text) } }
                if (request!=null && pending!=null) item(pending.getString("key")) { Request(h,t,request,pending,detail.optJSONObject("request_card")) }
                else if (busy) item("working") { Working(t,detail?.str("doing")) }
                if (!h.online && h.status!="Checking") item("offline") { Offline(h) }
                items(rows.size,contentType={ kindOf(rows[rows.size-1-it].getString("role")) }) { Message(rows[rows.size-1-it],folds) { ix -> full=ix } }
                if (detail==null) item("loading") {
                    if (!h.online && h.status!="Checking") EmptyState("No cached messages","")
                    else Column(Modifier.fillMaxWidth().padding(32.dp),horizontalAlignment=Alignment.CenterHorizontally,
                        verticalArrangement=Arrangement.spacedBy(12.dp)) {
                        CircularProgressIndicator()
                        Text("Loading…",color=MaterialTheme.colorScheme.onSurfaceVariant)
                    }
                }
            }
        }
        rows.find { full>=0 && it.optInt("ix",-1)==full }?.optJSONObject("card")?.let { card ->
            FullCard(card,onClose={ full=-1 }) { quote ->
                val key=h.name+":"+id
                Hosts.drafts[key]=listOf(Hosts.drafts[key].orEmpty().trimEnd(),quote).filter { it.isNotEmpty() }.joinToString("\n\n")
                full=-1
            }
        }
        when (dialog) {
            "rename" -> TextDialog("Rename thread","Title",initial=t.getString("title"),confirm="Rename",
                onDismiss={dialog=""}) { dialog=""; act(h,"rename",it) }
            "model", "effort" -> ChoiceDialog(h,detail!!,dialog) { dialog="" }
        }
    }

    @Composable private fun Sending(text: String) {
        Column(Modifier.fillMaxWidth(),horizontalAlignment=Alignment.End,verticalArrangement=Arrangement.spacedBy(4.dp)) {
            Box(Modifier.alpha(0.6f)) { Message(JSONObject().put("role","You").put("text",text)) }
            Meta("Sending…")
        }
    }

    private fun kindOf(role: String)=when (role) { "You" -> 0; "Agent" -> 1; "TJ" -> 2; "Footer" -> 4; else -> 3 }

    @Composable private fun Message(row: JSONObject,folds: MutableMap<Int,Boolean> = mutableMapOf(),onFull: (Int)->Unit={}) {
        val role=row.getString("role")
        val ix=row.optInt("ix",-1)
        row.optJSONObject("card")?.let { card ->
            val open=folds[ix] ?: card.optBoolean("open")
            return ToolCard(card,open,onFold={ folds[ix]=!open },onFull={ onFull(ix) })
        }
        row.optJSONObject("asked")?.let { return AskedCard(it,folds[ix]==true) { folds[ix]=folds[ix]!=true } }
        val text=(if (row.optBoolean("truncated")) "…" else "")+row.getString("text")
        val s=MaterialTheme.colorScheme
        when (role) {
            "You" -> Row(Modifier.fillMaxWidth(),horizontalArrangement=Arrangement.End) {
                Surface(color=s.primaryContainer,shape=RoundedCornerShape(20.dp,20.dp,4.dp,20.dp),
                    modifier=Modifier.fillMaxWidth(0.88f).wrapContentWidth(Alignment.End)) {
                    Column(Modifier.padding(horizontal=14.dp,vertical=10.dp),verticalArrangement=Arrangement.spacedBy(6.dp)) {
                        Pictures(row.optInt("pictures"),s.onPrimaryContainer)
                        if (text.isNotEmpty()) SelectionContainer { Text(text,color=s.onPrimaryContainer,style=MaterialTheme.typography.bodyLarge) }
                    }
                }
            }
            "Agent" -> Column(verticalArrangement=Arrangement.spacedBy(12.dp)) {
                if (text.isNotBlank()) Markdown(text,Modifier.fillMaxWidth().padding(horizontal=4.dp))
                row.optJSONObject("summary")?.let { SummaryCard(it) }
            }
            "Footer" -> Meta(text,Modifier.padding(horizontal=4.dp))
            "TJ" -> if (row.optString("tone") in setOf("warning","error")) NoticeCard(text,row.getString("tone")) else Text(text,style=MaterialTheme.typography.labelMedium,color=s.onSurfaceVariant,
                modifier=Modifier.fillMaxWidth().padding(horizontal=24.dp),textAlign=androidx.compose.ui.text.style.TextAlign.Center)
            else -> ToolRow(role,text)
        }
    }

    @Composable private fun ToolRow(name: String,text: String) {
        var open by rememberSaveable { mutableStateOf(false) }
        val s=MaterialTheme.colorScheme
        Surface(color=s.surfaceContainer,shape=MaterialTheme.shapes.medium,modifier=Modifier.fillMaxWidth().clickable { open=!open }) {
            Column(Modifier.padding(horizontal=12.dp,vertical=8.dp),verticalArrangement=Arrangement.spacedBy(4.dp)) {
                Row(verticalAlignment=Alignment.CenterVertically) {
                    Icon(Icons.Filled.Build,null,Modifier.size(14.dp),tint=s.primary)
                    Spacer(Modifier.width(6.dp))
                    Text(name,style=MaterialTheme.typography.labelLarge,color=s.primary,modifier=Modifier.weight(1f))
                    Icon(if (open) Icons.Filled.KeyboardArrowUp else Icons.Filled.KeyboardArrowDown,
                        if (open) "Collapse" else "Expand",Modifier.size(18.dp),tint=s.onSurfaceVariant)
                }
                if (text.isNotBlank()) {
                    if (open) SelectionContainer { Text(text,fontFamily=FontFamily.Monospace,style=MaterialTheme.typography.bodySmall) }
                    else Text(text.trim(),fontFamily=FontFamily.Monospace,style=MaterialTheme.typography.bodySmall,
                        color=s.onSurfaceVariant,maxLines=2,overflow=TextOverflow.Ellipsis)
                }
            }
        }
    }

    @Composable private fun Working(t: JSONObject,doing: String?) {
        Row(verticalAlignment=Alignment.CenterVertically,modifier=Modifier.padding(horizontal=4.dp)) {
            ThreadBadge(t,32.dp)
            Spacer(Modifier.width(10.dp))
            Text((doing ?: "Working")+"…",style=MaterialTheme.typography.labelLarge,color=MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }

    /** The message field, floating over the conversation with the thread's commands in it. */
    @Composable private fun Composer(h: Host,t: JSONObject,busy: Boolean,loaded: Boolean,ask: (String)->Unit) {
        val draftKey=h.name+":"+t.getString("id")
        val draft=Hosts.drafts[draftKey].orEmpty()
        val s=MaterialTheme.colorScheme
        val ready=h.online && !working
        Row(Modifier.fillMaxWidth().windowInsetsPadding(WindowInsets.ime.union(WindowInsets.navigationBars))
            .padding(horizontal=12.dp,vertical=8.dp),verticalAlignment=Alignment.Bottom) {
            Row(Modifier.weight(1f).floating().padding(horizontal=4.dp),verticalAlignment=Alignment.Bottom) {
                ThreadMenu(h,t,busy,loaded,ask)
                TextField(draft,{Hosts.drafts[draftKey]=it},modifier=Modifier.weight(1f),maxLines=6,enabled=h.online,
                    placeholder={Text(if (h.online) "Message ${t.optString("agent").ifEmpty { "the agent" }}" else if (h.status=="Checking") "Connecting…" else "Offline",
                        maxLines=1,overflow=TextOverflow.Ellipsis)},
                    colors=clearField(),keyboardOptions=KeyboardOptions(capitalization=KeyboardCapitalization.Sentences))
                // They make room for the message once there is one; the menu still has them.
                if (draft.isEmpty()) {
                    FieldButton(Glyphs.Model,"Model",h.online && loaded) { ask("model") }
                    FieldButton(Glyphs.Effort,"Effort",h.online && loaded) { ask("effort") }
                }
            }
            Spacer(Modifier.width(8.dp))
            if (busy && draft.isBlank()) FilledIconButton(onClick={act(h,"stop")},enabled=ready,
                modifier=Modifier.size(56.dp),colors=IconButtonDefaults.filledIconButtonColors(containerColor=s.errorContainer,
                    contentColor=s.onErrorContainer,disabledContainerColor=s.surfaceContainerHighest)) { StopGlyph() }
            else SendButton("Send",ready && draft.isNotBlank()) { send(h,t.getString("id"),draft) }
        }
    }

    @Composable private fun SendButton(label: String,enabled: Boolean,send: ()->Unit) {
        // Opaque even when off, since the page scrolls behind it.
        FilledIconButton(onClick=send,enabled=enabled,modifier=Modifier.size(56.dp),
            colors=IconButtonDefaults.filledIconButtonColors(MaterialTheme.colorScheme.primary,MaterialTheme.colorScheme.onPrimary,
                disabledContainerColor=MaterialTheme.colorScheme.surfaceContainerHighest)) {
            Icon(Icons.AutoMirrored.Filled.Send,label)
        }
    }

    @Composable private fun FieldButton(icon: androidx.compose.ui.graphics.vector.ImageVector,label: String,enabled: Boolean=true,onClick: ()->Unit) {
        IconButton(onClick=onClick,enabled=enabled,modifier=Modifier.padding(vertical=4.dp).size(48.dp)) { Icon(icon,label) }
    }

    /** A text field that leaves the background to what it stands on. */
    @Composable private fun clearField()=TextFieldDefaults.colors(focusedIndicatorColor=Color.Transparent,unfocusedIndicatorColor=Color.Transparent,
        disabledIndicatorColor=Color.Transparent,focusedContainerColor=Color.Transparent,unfocusedContainerColor=Color.Transparent,
        disabledContainerColor=Color.Transparent)

    @Composable private fun ThreadMenu(h: Host,t: JSONObject,busy: Boolean,loaded: Boolean,ask: (String)->Unit) {
        var open by remember { mutableStateOf(false) }
        val archived=t.optBoolean("archived")
        Box {
            FieldButton(Glyphs.Plus,"Thread commands") { open=true }
            DropdownMenu(open,{open=false}) {
                @Composable fun entry(label: String,icon: androidx.compose.ui.graphics.vector.ImageVector,enabled: Boolean=h.online,run: ()->Unit)=
                    DropdownMenuItem(text={Text(label)},leadingIcon={Icon(icon,null)},onClick={open=false;run()},enabled=enabled)
                if (busy) DropdownMenuItem(text={Text("Stop")},leadingIcon={Box(Modifier.size(24.dp),contentAlignment=Alignment.Center) { StopGlyph() }},
                    onClick={open=false;act(h,"stop")},enabled=h.online && !working)
                entry("Model",Glyphs.Model,h.online && loaded) { ask("model") }
                entry("Effort",Glyphs.Effort,h.online && loaded) { ask("effort") }
                entry("Rename",Icons.Filled.Edit) { ask("rename") }
                if (t.has("open") && !t.isNull("open")) entry("Close",Icons.Filled.Close) {
                    act(h,"close") { thread=""; say("Closed. It stays in its project.") }
                }
                entry(if (archived) "Restore" else "Archive",Icons.Filled.Done) {
                    act(h,"archive",body=JSONObject().put("archived",!archived)) { say(if (archived) "Restored" else "Archived") }
                }
            }
        }
    }

    @Composable private fun ChoiceDialog(h: Host,detail: JSONObject,what: String,close: ()->Unit) {
        val models=detail.items("models")
        if (models.isEmpty()) {
            // An older host sends no catalog: fall back to typing the value.
            TextDialog(if (what=="model") "Model" else "Effort",if (what=="model") "Model alias or id" else "Effort level",
                confirm="Save",allowEmpty=true,onDismiss=close) { close(); act(h,what,it) }
            return
        }
        val choice=detail.optString("choice").takeUnless { detail.isNull("choice") }
        val current=models.find { it.getString("value")==(choice ?: "default") }
        val options: List<Pair<String,String>> = if (what=="model") models.map { it.getString("value") to it.getString("name") }
            else listOf("" to "Default")+current?.optJSONArray("efforts")?.let { a -> List(a.length()) { a.getString(it) } }.orEmpty()
                .map { it to it.replaceFirstChar { c -> c.uppercase() } }
        val selected=if (what=="model") current?.getString("value") else detail.optString("effort").takeUnless { detail.isNull("effort") }.orEmpty()
        AlertDialog(onDismissRequest=close,title={Text(if (what=="model") "Model" else "Effort")},
            text={
                if (options.size<=1) Text("This model has no effort levels.")
                else Column(Modifier.verticalScroll(rememberScrollState())) {
                    for ((value,label) in options) {
                        Row(Modifier.fillMaxWidth().selectable(value==selected) { close(); act(h,what,value) }
                            .padding(vertical=10.dp),verticalAlignment=Alignment.CenterVertically) {
                            RadioButton(value==selected,null)
                            Spacer(Modifier.width(12.dp))
                            Text(label)
                        }
                    }
                }
            },confirmButton={TextButton(onClick=close) { Text("Close") }})
    }

    @Composable internal fun TextDialog(
        title: String,label: String,placeholder: String="",confirm: String,initial: String="",
        keyboard: KeyboardType=KeyboardType.Text,allowEmpty: Boolean=false,onDismiss: ()->Unit,onConfirm: (String)->Unit,
    ) {
        var value by rememberSaveable { mutableStateOf(initial) }
        val ok=allowEmpty || value.isNotBlank()
        AlertDialog(onDismissRequest=onDismiss,title={Text(title)},
            text={
                OutlinedTextField(value,{value=it},label={Text(label)},singleLine=true,
                    placeholder={if (placeholder.isNotEmpty()) Text(placeholder)},
                    keyboardOptions=KeyboardOptions(keyboardType=keyboard,autoCorrectEnabled=keyboard==KeyboardType.Text,imeAction=ImeAction.Done),
                    keyboardActions=KeyboardActions(onDone={ if (ok) onConfirm(value.trim()) }),modifier=Modifier.fillMaxWidth())
            },
            confirmButton={TextButton(onClick={onConfirm(value.trim())},enabled=ok) { Text(confirm) }},
            dismissButton={TextButton(onClick=onDismiss) { Text("Cancel") }})
    }

    // ---------------------------------------------------------------- Requests

    @Composable private fun Request(h: Host,t: JSONObject,r: JSONObject,p: JSONObject,card: JSONObject?) {
        val kind=p.getString("kind")
        val key=p.getString("key")
        val answers=remember(key) { mutableStateMapOf<String,String>() }
        val current=h.online && h.history[t.getString("id")]?.optString("epoch")==h.epoch && t.optJSONObject("event")?.optString("key")==key
        val tool=r.optString("tool_name")
        val input=r.optJSONObject("input") ?: JSONObject()
        val questions=if (kind=="question") input.items("questions") else emptyList()
        fun decide(choice: String) {
            act(h,"answer",body=JSONObject().put("choice",choice).put("key",key).put("answers",JSONObject(answers.toMap())))
        }
        val s=MaterialTheme.colorScheme
        Card(Modifier.fillMaxWidth(),colors=CardDefaults.cardColors(containerColor=s.surfaceContainerHigh),
            border=BorderStroke(1.dp,s.tertiary)) {
            Column(Modifier.padding(16.dp),verticalArrangement=Arrangement.spacedBy(12.dp)) {
                Row(verticalAlignment=Alignment.CenterVertically) {
                    ThreadBadge(t,32.dp)
                    Spacer(Modifier.width(12.dp))
                    Text(when (kind) {
                        "question" -> "${t.optString("agent")} has a question"
                        "plan" -> "Review the plan"
                        "input" -> "$tool needs input"
                        else -> "Allow ${card?.str("title") ?: tool}?"
                    },style=MaterialTheme.typography.titleMedium)
                }
                listOfNotNull(r.optString("description").takeIf { it.isNotBlank() && !r.isNull("description") },
                    r.optString("reason").takeIf { it.isNotBlank() && !r.isNull("reason") }).filter { it!=card?.str("summary") }.forEach {
                    Text(it,style=MaterialTheme.typography.bodyMedium,color=s.onSurfaceVariant)
                }
                when (kind) {
                    "question" -> questions.forEach { q -> Question(q,answers) }
                    "plan" -> Box(Modifier.heightIn(max=320.dp).verticalScroll(rememberScrollState())) {
                        Markdown(input.optString("plan",input.toString(2)))
                    }
                    "input" -> Text("Fill this in on the computer. From the phone you can only decline it.",
                        style=MaterialTheme.typography.bodyMedium)
                    else -> if (card==null) ToolInput(input)
                        else Box(Modifier.heightIn(max=360.dp).verticalScroll(rememberScrollState())) { RequestedCall(card) }
                }
                Row(Modifier.fillMaxWidth(),horizontalArrangement=Arrangement.spacedBy(8.dp,Alignment.End)) {
                    OutlinedButton(onClick={decide("decline")},enabled=current && !working) { Text("Decline") }
                    if (kind!="input") Button(onClick={decide(if (kind=="question") "answer" else "approve")},
                        enabled=current && !working && questions.all { answers[it.getString("question")]?.isNotBlank()==true }) {
                        Text(when (kind) { "question" -> "Send answer"; "plan" -> "Approve plan"; else -> "Allow once" })
                    }
                }
                if (!current && h.online) Text("Refreshing…",style=MaterialTheme.typography.labelSmall,color=s.onSurfaceVariant)
            }
        }
    }

    @Composable private fun Question(q: JSONObject,answers: MutableMap<String,String>) {
        val title=q.getString("question")
        val multi=q.optBoolean("multiSelect")
        val options=q.items("options")
        val labels=options.map { it.getString("label") }
        val picked=answers[title].orEmpty().split(", ").filter { it.isNotEmpty() }.toSet()
        Column(verticalArrangement=Arrangement.spacedBy(2.dp)) {
            Text(title,fontWeight=FontWeight.SemiBold)
            if (multi) Text("Choose any",style=MaterialTheme.typography.labelSmall,color=MaterialTheme.colorScheme.onSurfaceVariant)
            for (option in options) {
                val label=option.getString("label")
                val on=label in picked
                Row(Modifier.fillMaxWidth().clip(MaterialTheme.shapes.small).selectable(on) {
                    answers[title]=if (multi) (if (on) picked-label else picked+label).let { set -> labels.filter { it in set } }.joinToString(", ")
                        else label
                }.padding(vertical=6.dp),verticalAlignment=Alignment.CenterVertically) {
                    if (multi) Checkbox(on,null) else RadioButton(on,null)
                    Spacer(Modifier.width(8.dp))
                    Column(Modifier.weight(1f)) {
                        Text(label)
                        option.optString("description").takeIf { it.isNotBlank() }?.let {
                            Text(it,style=MaterialTheme.typography.bodySmall,color=MaterialTheme.colorScheme.onSurfaceVariant)
                        }
                    }
                }
            }
            val typed=answers[title].orEmpty().takeUnless { a -> a.isNotEmpty() && a.split(", ").all { it in labels } }.orEmpty()
            OutlinedTextField(typed,{answers[title]=it},label={Text("Or type an answer")},modifier=Modifier.fillMaxWidth(),
                keyboardOptions=KeyboardOptions(capitalization=KeyboardCapitalization.Sentences))
        }
    }

    /** The parts of a tool call worth reading on a phone, instead of its raw JSON. */
    @Composable private fun ToolInput(input: JSONObject) {
        val command=input.optString("command")
        val path=input.optString("file_path").ifEmpty { input.optString("path") }
        val content=input.optString("new_string").ifEmpty { input.optString("content") }
        Column(Modifier.heightIn(max=320.dp).verticalScroll(rememberScrollState()),verticalArrangement=Arrangement.spacedBy(8.dp)) {
            when {
                command.isNotEmpty() -> CodeBlock(command)
                path.isNotEmpty() -> {
                    Text(path,fontFamily=FontFamily.Monospace,style=MaterialTheme.typography.bodyMedium)
                    if (content.isNotEmpty()) CodeBlock(content)
                }
                input.length()>0 -> CodeBlock(input.toString(2))
            }
        }
    }

    // ---------------------------------------------------------------- Project panels

    @Composable private fun PanelScreen(h: Host,panel: Panel) {
        val op=panel.op
        val terminal=op=="terminal"
        val key=h.name+" "+request(panel,op)
        var data by remember(panel) { mutableStateOf(cache[key]) }
        var error by remember(panel) { mutableStateOf("") }
        var load by remember(panel) { mutableStateOf<Load?>(null) }
        var revision by remember { mutableIntStateOf(0) }
        fun body(action: String,text: String="")=JSONObject().put("op",action).put("project",panel.project)
            .put("number",panel.number).put("target",data?.optString("target")).put("text",text)
        fun write(action: String,text: String,title: String,done: ()->Unit={}) {
            confirm("$title · ${shortName(h.name)}") {
                data=Hosts.panel(h,body(action,text))
                done()
            }
        }
        LaunchedEffect(panel,revision,h.epoch,h.online) {
            if (!h.online) return@LaunchedEffect
            var fresh=false
            while (isActive) {
                // Once it shows the latest, a terminal waits for the computer to have more.
                val known=data?.str("tag").takeIf { terminal && fresh }
                if (known==null) load=Load(android.os.SystemClock.elapsedRealtime(),fresh)
                try {
                    data=Hosts.panel(h,body(op).apply { if (known!=null) put("have",known).put("wait",WAIT_MS) }).also { cache[key]=it }
                    fresh=true
                    error=""
                } catch (e: CancellationException) { throw e }
                catch (e: Exception) {
                    if (known!=null) { fresh=false; continue }
                    error=failure(e,false); break
                } finally { load=null }
                if (!terminal) break
                delay(if (data?.str("tag")!=null) 100 else 2000)
            }
        }
        val title=if (op=="diff") "Changes" else "Terminal"
        Screen(title,panel.name,load=load,onBack={back()},actions={
            if (!terminal) IconButton(onClick={error="";revision++}) { Icon(Icons.Filled.Refresh,"Reload") }
        },bottom={ if (terminal) TerminalInput(h,data) { action,text -> write(action,text,"Terminal input") } }) { padding ->
            val entries=data?.items("items").orEmpty()
            when {
                error.isNotEmpty() -> EmptyState("Couldn't load",error,Modifier.padding(padding)) {
                    OutlinedButton(onClick={error="";revision++}) { Text("Try again") }
                }
                !h.online && data==null -> Box(Modifier.padding(padding)) { Offline(h) }
                data==null -> Box(Modifier.padding(padding).fillMaxWidth().padding(32.dp),contentAlignment=Alignment.Center) { CircularProgressIndicator() }
                op=="terminal" -> Terminal(entries.firstOrNull(),padding)
                entries.isEmpty() -> EmptyState("No changes","",Modifier.padding(padding))
                else -> LazyColumn(contentPadding=padding.plus(16.dp),verticalArrangement=Arrangement.spacedBy(12.dp)) {
                    items(entries.size) { i -> Entry(entries[i],entries.size) }
                }
            }
        }
    }

    @Composable private fun Entry(entry: JSONObject,count: Int) {
        val s=MaterialTheme.colorScheme
        val title=entry.getString("title")
        val text=entry.optString("body")
        var open by rememberSaveable(title) { mutableStateOf(count<=3) }
        Card(modifier=Modifier.fillMaxWidth(),onClick={open=!open},colors=CardDefaults.cardColors(containerColor=s.surfaceContainerLow)) {
            Column(Modifier.padding(16.dp),verticalArrangement=Arrangement.spacedBy(8.dp)) {
                Row(verticalAlignment=Alignment.CenterVertically) {
                    Text(title,style=MaterialTheme.typography.bodyMedium.copy(fontFamily=FontFamily.Monospace),modifier=Modifier.weight(1f))
                    if (text.isNotBlank()) Icon(if (open) Icons.Filled.KeyboardArrowUp else Icons.Filled.KeyboardArrowDown,null)
                }
                if (open && text.isNotBlank()) CodeBlock(text,annotated=remember(text) { diff(text,Color(0xFF2E9E5B),s.error,s.tertiary) })
            }
        }
    }

    @Composable private fun Terminal(entry: JSONObject?,padding: PaddingValues) {
        val text=entry?.optString("body").orEmpty()
        val scroll=rememberScrollState()
        // The height also changes when the keys below it appear.
        LaunchedEffect(text,scroll.maxValue) { scroll.scrollTo(scroll.maxValue) }
        Surface(color=Color(0xFF101114),contentColor=Color(0xFFE3E3E6),
            modifier=Modifier.fillMaxSize().padding(top=padding.calculateTopPadding())) {
            Column(Modifier.verticalScroll(scroll).horizontalScroll(rememberScrollState()).padding(12.dp)
                .padding(bottom=padding.calculateBottomPadding())) {
                Text(entry?.optString("title") ?: "No terminal open. Start a new shell below.",
                    style=MaterialTheme.typography.labelMedium,color=Color(0xFF9AA0A6))
                Spacer(Modifier.height(6.dp))
                SelectionContainer { Text(text,fontFamily=FontFamily.Monospace,style=MaterialTheme.typography.bodySmall,softWrap=false) }
            }
        }
    }

    @Composable private fun TerminalInput(h: Host,data: JSONObject?,write: (String,String)->Unit) {
        var input by rememberSaveable { mutableStateOf("") }
        val attached=data?.has("target")==true
        val enabled=h.online && !working
        // The terminal is dark in either theme, and so is what floats over it.
        MaterialTheme(colorScheme=dynamicDarkColorScheme(this)) {
            val s=MaterialTheme.colorScheme
            val chip=SuggestionChipDefaults.suggestionChipColors(containerColor=s.surfaceContainerHigh,disabledContainerColor=s.surfaceContainerHigh)
            Column(Modifier.fillMaxWidth().windowInsetsPadding(WindowInsets.ime.union(WindowInsets.navigationBars)).padding(horizontal=12.dp,vertical=8.dp)) {
                Row(Modifier.horizontalScroll(rememberScrollState()),horizontalArrangement=Arrangement.spacedBy(6.dp)) {
                    if (attached) for ((name,seq) in listOf("Ctrl C" to "\u0003","Esc" to "\u001b","Tab" to "\t","↑" to "\u001b[A","↓" to "\u001b[B"))
                        SuggestionChip(onClick={write("type",seq)},label={Text(name,fontFamily=FontFamily.Monospace)},enabled=enabled,colors=chip)
                    SuggestionChip(onClick={write("spawn","")},label={Text("New shell")},enabled=enabled,colors=chip)
                }
                if (attached) Row(verticalAlignment=Alignment.Bottom) {
                    TextField(input,{input=it},modifier=Modifier.weight(1f).floating(),singleLine=true,placeholder={Text("Command")},
                        textStyle=MaterialTheme.typography.bodyMedium.copy(fontFamily=FontFamily.Monospace),colors=clearField(),
                        keyboardOptions=KeyboardOptions(autoCorrectEnabled=false,capitalization=KeyboardCapitalization.None,imeAction=ImeAction.Send),
                        keyboardActions=KeyboardActions(onSend={ if (enabled) { write("type",input+"\r"); input="" } }))
                    Spacer(Modifier.width(8.dp))
                    SendButton("Run",enabled) { write("type",input+"\r");input="" }
                }
            }
        }
    }

}

/** A glass pill over the page, for what the bottom of a screen holds. */
@Composable internal fun Modifier.floating() =
    glass(LocalBackdrop.current!!,RoundedCornerShape(28.dp),MaterialTheme.colorScheme.surfaceContainerHighest)

internal fun PaddingValues.plus(all: androidx.compose.ui.unit.Dp) = object : PaddingValues {
    override fun calculateLeftPadding(layoutDirection: androidx.compose.ui.unit.LayoutDirection) =
        this@plus.calculateLeftPadding(layoutDirection)+all
    override fun calculateRightPadding(layoutDirection: androidx.compose.ui.unit.LayoutDirection) =
        this@plus.calculateRightPadding(layoutDirection)+all
    override fun calculateTopPadding() = this@plus.calculateTopPadding()+all
    override fun calculateBottomPadding() = this@plus.calculateBottomPadding()+all
}
