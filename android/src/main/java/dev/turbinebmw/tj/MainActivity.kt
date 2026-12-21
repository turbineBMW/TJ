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
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.automirrored.filled.KeyboardArrowRight
import androidx.compose.material.icons.automirrored.filled.Send
import androidx.compose.material.icons.filled.*
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.nestedscroll.nestedScroll
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.*
import androidx.work.*
import kotlinx.coroutines.*
import kotlinx.coroutines.channels.Channel
import org.json.JSONObject
import java.util.concurrent.TimeUnit

/** A project tool opened from a computer: changes, pull requests, terminal or notes. */
data class Panel(val project: String, val name: String, val op: String, val number: Int = 0)

/**
 * After the user confirms with a biometric or the device PIN, further commands run without
 * another prompt for this long, as long as the app stays in the foreground. Pairing and
 * forgetting a computer always ask again.
 */
private const val TRUST_MS = 5 * 60 * 1000L

@OptIn(ExperimentalMaterial3Api::class)
class MainActivity : ComponentActivity() {
    private var host by mutableStateOf("")
    private var thread by mutableStateOf("")
    private var panel by mutableStateOf<Panel?>(null)
    private var pairing by mutableStateOf(false)
    private var pairName by mutableStateOf("")
    private var pairCode by mutableStateOf("")
    private var working by mutableStateOf(false)
    private var signal: CancellationSignal? = null
    private var trustedUntil = 0L
    private val snackbar = SnackbarHostState()
    /** Wakes the poll loop at once, for example after opening another screen. */
    private val kick = Channel<Unit>(Channel.CONFLATED)

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        Hosts.init(this)
        savedInstanceState?.let {
            host = it.getString("host").orEmpty()
            thread = it.getString("thread").orEmpty()
            pairing = it.getBoolean("pairing")
            pairName = it.getString("pairName").orEmpty()
        }
        if (Build.VERSION.SDK_INT>=33 && checkSelfPermission(android.Manifest.permission.POST_NOTIFICATIONS)!=android.content.pm.PackageManager.PERMISSION_GRANTED)
            requestPermissions(arrayOf(android.Manifest.permission.POST_NOTIFICATIONS),1)
        WorkManager.getInstance(this).enqueueUniquePeriodicWork("availability",ExistingPeriodicWorkPolicy.KEEP,
            PeriodicWorkRequestBuilder<CheckHosts>(15,TimeUnit.MINUTES)
                .setConstraints(Constraints.Builder().setRequiredNetworkType(NetworkType.CONNECTED).build()).build())
        if (savedInstanceState==null) open(intent)
        lifecycleScope.launch { repeatOnLifecycle(Lifecycle.State.STARTED) { pollLoop() } }
        setContent {
            val dark = isSystemInDarkTheme()
            val colors = if (dark) dynamicDarkColorScheme(this) else dynamicLightColorScheme(this)
            MaterialTheme(colorScheme=colors) {
                Surface(Modifier.fillMaxSize(),color=MaterialTheme.colorScheme.surface) { App() }
            }
        }
    }

    /**
     * Polls while the app is on screen. The computer on screen (or every computer, in the inbox)
     * polls quickly while something runs and slowly while idle; other computers every 30 seconds.
     */
    private suspend fun pollLoop() = coroutineScope {
        Hosts.foreground = true
        val polled = mutableMapOf<String, Long>()
        try {
            while (isActive) {
                val hosts = Hosts.all.value
                val selected = host.takeIf { it in hosts }.orEmpty()
                val focus = if (selected.isEmpty()) hosts.values else listOfNotNull(hosts[selected])
                val fast = pollDelay(thread.isNotEmpty() && panel==null, Hosts.lively(focus))
                fun every(name: String) = if (selected.isEmpty() || name==selected) fast else 30000L
                val now = android.os.SystemClock.elapsedRealtime()
                val due = hosts.keys.filter { now-(polled[it] ?: 0L) >= every(it)-250 }
                if (due.isNotEmpty()) {
                    Hosts.poll(selected,thread,names=due)
                    val done = android.os.SystemClock.elapsedRealtime()
                    due.forEach { polled[it]=done }
                }
                val wait = hosts.keys.minOfOrNull { (polled[it] ?: 0L)+every(it)-android.os.SystemClock.elapsedRealtime() } ?: 30000L
                if (withTimeoutOrNull(wait.coerceIn(250L,30000L)) { kick.receive() } != null) {
                    if (host.isEmpty()) polled.clear() else polled.remove(host)
                }
            }
        } finally { Hosts.foreground = false }
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        outState.putString("host",host)
        outState.putString("thread",thread)
        outState.putBoolean("pairing",pairing)
        outState.putString("pairName",pairName)
    }

    override fun onStop() {
        // Leaving the app ends the confirmation window.
        trustedUntil = 0L
        super.onStop()
    }

    override fun onNewIntent(intent: Intent) { super.onNewIntent(intent); open(intent) }
    override fun onDestroy() { signal?.cancel(); super.onDestroy() }
    private fun open(intent: Intent) {
        val data = intent.data ?: return
        if (data.scheme=="tj" && data.host=="pair") {
            // A pairing QR code scanned with the camera app: fill in the form, but let the user
            // look at the address and tap Pair, since any app or web page can send such a link.
            pairingLink(data.toString())?.let { (name,code) -> pairName=name; pairCode=code }
            panel = null
            pairing = true
            return
        }
        val path = data.pathSegments ?: return
        host = path.getOrNull(0).orEmpty().takeIf { it in Hosts.all.value }.orEmpty()
        thread = if (host.isEmpty()) "" else path.getOrNull(1).orEmpty()
        panel = null
        pairing = false
    }

    private fun say(s: String) { lifecycleScope.launch { snackbar.showSnackbar(s,withDismissAction=true) } }

    private fun failure(e: Exception, write: Boolean) = when (e) {
        is java.io.IOException -> if (write) "No reply from the computer. Refresh and check before trying again."
            else "Can't reach the computer. Check Tailscale."
        else -> e.message ?: "Request failed"
    }

    /** Runs [action] after a biometric or PIN check, or at once inside the confirmation window. */
    private fun confirm(title: String, fresh: Boolean=false, write: Boolean=true, detail: String?=null, action: suspend () -> Unit) {
        if (working) return
        fun run() {
            working=true
            lifecycleScope.launch {
                try { action() }
                catch (e: CancellationException) { throw e }
                catch (e: Exception) { say(failure(e,write)) }
                finally { working=false }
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
                    trustedUntil=android.os.SystemClock.elapsedRealtime()+TRUST_MS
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
            kick.trySend(Unit)
        }
    }

    private fun back() {
        when {
            pairing -> pairing=false
            panel?.number?.let { it!=0 }==true -> panel=panel!!.copy(number=0)
            panel!=null -> panel=null
            thread.isNotEmpty() -> thread=""
            else -> host=""
        }
    }

    @Composable private fun App() {
        val hosts by Hosts.all.collectAsState()
        val h=hosts[host]
        BackHandler(pairing || host.isNotEmpty()) { back() }
        LaunchedEffect(host,thread) { kick.trySend(Unit) }
        LaunchedEffect(h==null) { if (h==null) { host=""; thread=""; panel=null } }
        val p=panel
        when {
            pairing -> PairScreen()
            h==null -> InboxScreen(hosts.values)
            p!=null -> PanelScreen(h,p)
            thread.isNotEmpty() -> key(host,thread) { ConversationScreen(h,h.threads.find { it.getString("id")==thread }) }
            else -> HostScreen(h)
        }
    }

    @Composable private fun Screen(
        title: String, subtitle: String?=null, onBack: (()->Unit)?=null,
        actions: @Composable RowScope.()->Unit={}, bottom: @Composable ()->Unit={},
        fab: @Composable ()->Unit={}, content: @Composable (PaddingValues)->Unit,
    ) {
        val scroll=TopAppBarDefaults.pinnedScrollBehavior()
        Scaffold(Modifier.nestedScroll(scroll.nestedScrollConnection),
            topBar={
                Column {
                    TopAppBar(title={
                        Column {
                            Text(title,maxLines=1,overflow=TextOverflow.Ellipsis)
                            if (!subtitle.isNullOrEmpty()) Text(subtitle,style=MaterialTheme.typography.labelMedium,
                                color=MaterialTheme.colorScheme.onSurfaceVariant,maxLines=1,overflow=TextOverflow.Ellipsis)
                        }
                    },navigationIcon={
                        if (onBack!=null) IconButton(onClick=onBack) { Icon(Icons.AutoMirrored.Filled.ArrowBack,"Back") }
                    },actions=actions,scrollBehavior=scroll)
                    if (working) LinearProgressIndicator(Modifier.fillMaxWidth().height(2.dp))
                }
            },
            bottomBar=bottom,floatingActionButton=fab,snackbarHost={ SnackbarHost(snackbar) },content=content)
    }

    private fun statusLine(h: Host): String {
        if (h.online) return "Connected"
        val last=if (h.last==0L) "never" else android.text.format.DateUtils.getRelativeTimeSpanString(h.last).toString()
        return "${h.status} · last contact $last"
    }

    @Composable private fun Overflow(content: @Composable ColumnScope.(close: ()->Unit)->Unit) {
        var open by remember { mutableStateOf(false) }
        Box {
            IconButton(onClick={open=true}) { Icon(Icons.Filled.MoreVert,"More") }
            DropdownMenu(open,{open=false}) { content(this) { open=false } }
        }
    }

    // ---------------------------------------------------------------- Inbox

    private data class Attention(val host: Host,val project: String,val thread: JSONObject,val kind: String,val key: String)

    @Composable private fun InboxScreen(hosts: Collection<Host>) {
        val seen by Hosts.seen.collectAsState()
        var filter by rememberSaveable { mutableStateOf("") }
        val shown=hosts.filter { filter.isEmpty() || filter==it.name }
        val attention=shown.flatMap { h ->
            h.projects.flatMap { p -> p.items("threads").mapNotNull { t ->
                val e=t.optJSONObject("event") ?: return@mapNotNull null
                Attention(h,p.getString("name"),t,e.getString("kind"),e.optString("key"))
            } }
        }.filter { it.kind in waiting || it.key !in seen }.sortedBy { if (it.kind in waiting) 0 else 1 }
        val subtitle=when {
            hosts.isEmpty() -> null
            attention.any { it.kind in waiting } -> "${attention.count { it.kind in waiting }} waiting on you"
            else -> "${hosts.count { it.online }} of ${hosts.size} computers connected"
        }
        Screen("TJ",subtitle,actions={
            if (hosts.isNotEmpty()) IconButton(onClick={pairing=true}) { Icon(Icons.Filled.Add,"Pair a computer") }
        }) { padding ->
            if (hosts.isEmpty()) {
                EmptyState("Pair a computer","Control TJ on your computers from this phone over Tailscale. Start pairing in TJ on the computer first.",
                    Modifier.padding(padding).padding(top=48.dp)) {
                    Button(onClick={pairing=true}) { Text("Pair a computer") }
                }
                return@Screen
            }
            LazyColumn(contentPadding=padding.plus(16.dp),verticalArrangement=Arrangement.spacedBy(8.dp)) {
                if (hosts.size>1) item {
                    Row(Modifier.horizontalScroll(rememberScrollState()),horizontalArrangement=Arrangement.spacedBy(8.dp)) {
                        FilterChip(filter.isEmpty(),{filter=""},{Text("All")})
                        for (h in hosts) FilterChip(filter==h.name,{filter=h.name},{Text(shortName(h.name))},
                            leadingIcon={ StatusDot(h.online) })
                    }
                }
                item { SectionHeader("Needs you") }
                if (attention.isEmpty()) item {
                    Card(Modifier.fillMaxWidth(),colors=CardDefaults.cardColors(containerColor=MaterialTheme.colorScheme.surfaceContainerLow)) {
                        ListItem(headlineContent={Text("All caught up")},
                            supportingContent={Text("Questions, approvals and finished turns show up here.")},
                            leadingContent={Icon(Icons.Filled.CheckCircle,null,tint=MaterialTheme.colorScheme.primary)},
                            colors=listColors())
                    }
                }
                items(attention,key={ it.host.name+":"+it.thread.getString("id") }) { a ->
                    Card(onClick={host=a.host.name;thread=a.thread.getString("id")},modifier=Modifier.fillMaxWidth()) {
                        ListItem(headlineContent={Text(a.thread.getString("title"),maxLines=2,overflow=TextOverflow.Ellipsis)},
                            overlineContent={Text(eventLabel(a.kind))},
                            supportingContent={Text(listOf(a.thread.optString("agent"),a.project,shortName(a.host.name)).joinToString(" · "))},
                            leadingContent={ThreadBadge(a.thread)},colors=listColors())
                    }
                }
                item { SectionHeader("Computers") }
                items(hosts.toList(),key={ it.name }) { h -> HostCard(h) }
                item { LiveMonitoring() }
            }
        }
    }

    @Composable private fun HostCard(h: Host) {
        val running=h.threads.count { it.optBoolean("busy") }
        Card(onClick={host=h.name;thread=""},modifier=Modifier.fillMaxWidth()) {
            ListItem(headlineContent={Text(shortName(h.name),fontWeight=FontWeight.SemiBold)},
                supportingContent={
                    Text(if (h.online) "${h.projects.size} projects"+(if (running>0) " · $running running" else "") else statusLine(h),
                        color=if (h.online) Color.Unspecified else MaterialTheme.colorScheme.error)
                },
                leadingContent={StatusDot(h.online)},
                trailingContent={Icon(Icons.AutoMirrored.Filled.KeyboardArrowRight,null)},colors=listColors())
        }
    }

    @Composable private fun LiveMonitoring() {
        val live by Hosts.monitoring.collectAsState()
        val service=Intent(this,Monitor::class.java)
        Card(Modifier.fillMaxWidth().padding(top=8.dp),
            colors=CardDefaults.cardColors(containerColor=MaterialTheme.colorScheme.surfaceContainerLow)) {
            ListItem(headlineContent={Text("Live monitoring")},
                supportingContent={Text(if (live) "Checking every 10–30 seconds in the background. Uses more battery."
                    else "Off. Background checks run about every 15 minutes.")},
                trailingContent={Switch(live,{ if (it) startForegroundService(service) else stopService(service) })},
                colors=listColors())
        }
    }

    // ---------------------------------------------------------------- Pairing

    private fun pair(address: String,code: String) {
        if (working || !validCode(code) || !serveName(address)) return
        confirm("Pair with ${shortName(address)}",fresh=true,detail=address) {
            Hosts.pair(address,code)
            pairCode=""
            pairName=""
            pairing=false
            host=address
            say("Paired with ${shortName(address)}")
        }
    }

    /** Scans the QR code TJ shows on the computer with Google's scanner, which needs no camera permission. */
    private fun scan() {
        val options=com.google.mlkit.vision.codescanner.GmsBarcodeScannerOptions.Builder()
            .setBarcodeFormats(com.google.mlkit.vision.barcode.common.Barcode.FORMAT_QR_CODE).build()
        com.google.mlkit.vision.codescanner.GmsBarcodeScanning.getClient(this,options).startScan()
            .addOnSuccessListener { barcode ->
                val link=pairingLink(barcode.rawValue.orEmpty())
                if (link==null) { say("That isn't a TJ pairing code. Start pairing in TJ on the computer."); return@addOnSuccessListener }
                pairName=link.first
                pairCode=link.second
                // Scanning was the user's own action, so go straight to the confirmation.
                pair(link.first,link.second)
            }
            .addOnFailureListener { say("Can't open the scanner. Enter the address and code instead.") }
    }

    @Composable private fun PairScreen() {
        val address=pairingAddress(pairName)
        val ready=!working && validCode(pairCode) && serveName(address)
        Screen("Pair a computer",onBack={pairing=false}) { padding ->
            Column(Modifier.padding(padding).consumeWindowInsets(padding).imePadding().verticalScroll(rememberScrollState()).padding(16.dp),
                verticalArrangement=Arrangement.spacedBy(16.dp)) {
                Card(colors=CardDefaults.cardColors(containerColor=MaterialTheme.colorScheme.surfaceContainerLow)) {
                    Column(Modifier.padding(16.dp),verticalArrangement=Arrangement.spacedBy(8.dp)) {
                        for ((n,step) in listOf(
                            "On the computer, open TJ → Settings → General → Pair Android phone → Start pairing.",
                            "Scan the QR code it shows within 30 seconds.",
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
                Row(verticalAlignment=Alignment.CenterVertically) {
                    HorizontalDivider(Modifier.weight(1f))
                    Text("or enter it yourself",Modifier.padding(horizontal=12.dp),style=MaterialTheme.typography.labelMedium,
                        color=MaterialTheme.colorScheme.onSurfaceVariant)
                    HorizontalDivider(Modifier.weight(1f))
                }
                OutlinedTextField(pairName,{pairName=it.trim()},label={Text("Tailscale address and port")},singleLine=true,
                    placeholder={Text("computer.tailnet.ts.net:8443")},modifier=Modifier.fillMaxWidth(),
                    isError=pairName.isNotBlank() && !serveName(address),
                    supportingText={Text(if (pairName.isNotBlank() && !serveName(address)) "Use the full .ts.net address shown in TJ, including its port."
                        else "The full Tailscale Serve name, not the short MagicDNS name.")},
                    keyboardOptions=KeyboardOptions(keyboardType=KeyboardType.Uri,autoCorrectEnabled=false,imeAction=ImeAction.Next))
                OutlinedTextField(pairCode,{pairCode=it.filter { c -> c in '0'..'9' }.take(6)},label={Text("Pairing code")},singleLine=true,
                    textStyle=MaterialTheme.typography.headlineSmall.copy(fontFamily=FontFamily.Monospace,letterSpacing=MaterialTheme.typography.headlineSmall.fontSize*0.3f),
                    keyboardOptions=KeyboardOptions(keyboardType=KeyboardType.NumberPassword,imeAction=ImeAction.Done),
                    keyboardActions=KeyboardActions(onDone={ pair(address,pairCode) }),modifier=Modifier.fillMaxWidth())
                FilledTonalButton(onClick={ pair(address,pairCode) },enabled=ready,modifier=Modifier.fillMaxWidth().height(52.dp)) { Text("Pair") }
            }
        }
    }

    // ---------------------------------------------------------------- Computer

    @Composable private fun HostScreen(h: Host) {
        var adding by remember { mutableStateOf(false) }
        var forgetting by remember { mutableStateOf(false) }
        Screen(shortName(h.name),statusLine(h),onBack={host=""},actions={
            IconButton(onClick={adding=true},enabled=h.online) { Icon(Icons.Filled.Add,"Add project") }
            Overflow { close ->
                DropdownMenuItem(text={Text("Forget this computer")},leadingIcon={Icon(Icons.Filled.Delete,null)},
                    onClick={close();forgetting=true})
            }
        }) { padding ->
            LazyColumn(contentPadding=padding.plus(16.dp),verticalArrangement=Arrangement.spacedBy(12.dp)) {
                if (!h.online) item { Offline(h) }
                if (h.projects.isEmpty()) item {
                    EmptyState("No projects","Add a folder on ${shortName(h.name)} to start threads in it.") {
                        Button(onClick={adding=true},enabled=h.online) { Text("Add project") }
                    }
                }
                items(h.projects,key={ it.getString("id") }) { p -> ProjectCard(h,p) }
            }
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

    @Composable private fun Offline(h: Host) {
        Card(colors=CardDefaults.cardColors(containerColor=MaterialTheme.colorScheme.errorContainer)) {
            ListItem(headlineContent={Text("Showing cached data")},supportingContent={Text(statusLine(h))},
                leadingContent={Icon(Icons.Filled.Warning,null)},
                colors=ListItemDefaults.colors(containerColor=Color.Transparent,
                    headlineColor=MaterialTheme.colorScheme.onErrorContainer,supportingColor=MaterialTheme.colorScheme.onErrorContainer,
                    leadingIconColor=MaterialTheme.colorScheme.onErrorContainer))
        }
    }

    @Composable private fun ProjectCard(h: Host,p: JSONObject) {
        val id=p.getString("id")
        val name=p.getString("name")
        val threads=p.items("threads")
        val (archived,active)=threads.partition { it.optBoolean("archived") }
        var showArchived by rememberSaveable(id) { mutableStateOf(false) }
        Card(Modifier.fillMaxWidth(),colors=CardDefaults.cardColors(containerColor=MaterialTheme.colorScheme.surfaceContainerLow)) {
            Row(Modifier.padding(start=16.dp,end=8.dp,top=8.dp),verticalAlignment=Alignment.CenterVertically) {
                Text(name,style=MaterialTheme.typography.titleMedium,modifier=Modifier.weight(1f),maxLines=1,overflow=TextOverflow.Ellipsis)
                NewThread(h,id)
            }
            Row(Modifier.horizontalScroll(rememberScrollState()).padding(horizontal=16.dp),horizontalArrangement=Arrangement.spacedBy(8.dp)) {
                for ((op,label) in listOf("diff" to "Changes","prs" to "Pull requests","terminal" to "Terminal","notes" to "Notes")) {
                    AssistChip(onClick={
                        val target=Panel(id,name,op)
                        if (op=="terminal") confirm("View terminal on ${shortName(h.name)}",write=false) { panel=target }
                        else panel=target
                    },label={Text(label)},enabled=h.online)
                }
            }
            if (active.isEmpty() && archived.isEmpty())
                Text("No threads yet",color=MaterialTheme.colorScheme.onSurfaceVariant,modifier=Modifier.padding(16.dp))
            for (t in active) ThreadRow(t)
            if (archived.isNotEmpty()) {
                TextButton(onClick={showArchived=!showArchived},modifier=Modifier.padding(horizontal=8.dp)) {
                    Text(if (showArchived) "Hide archived" else "${archived.size} archived")
                }
                if (showArchived) for (t in archived) ThreadRow(t)
            }
            Spacer(Modifier.height(8.dp))
        }
    }

    @Composable private fun ThreadRow(t: JSONObject) {
        val kind=t.optJSONObject("event")?.optString("kind")
        ListItem(headlineContent={Text(t.getString("title"),maxLines=1,overflow=TextOverflow.Ellipsis)},
            supportingContent={Text(t.getString("agent")+when {
                kind!=null -> " · "+eventLabel(kind)
                t.optBoolean("busy") -> " · Running"
                t.optBoolean("archived") -> " · Archived"
                else -> ""
            })},
            leadingContent={ThreadBadge(t,36.dp)},colors=listColors(),
            modifier=Modifier.clickable { thread=t.getString("id") })
    }

    @Composable private fun NewThread(h: Host,project: String) {
        var menu by remember { mutableStateOf(false) }
        Box {
            FilledTonalButton(onClick={menu=true},enabled=h.online && !working,contentPadding=PaddingValues(horizontal=12.dp)) {
                Icon(Icons.Filled.Add,null,Modifier.size(18.dp)); Spacer(Modifier.width(4.dp)); Text("New thread")
            }
            DropdownMenu(expanded=menu,onDismissRequest={menu=false}) {
                for (agent in listOf("Default","Claude","Codex","Antigravity")) {
                    DropdownMenuItem(text={Text(if (agent=="Default") "Project default" else agent)},onClick={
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
            Screen("Thread",onBack={thread=""}) { padding ->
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
        val eventKey=t.optJSONObject("event")?.optString("key")
        LaunchedEffect(eventKey) { Hosts.markSeen(h,id) }
        val subtitle=listOfNotNull(t.optString("agent"),detail?.optString("model")?.takeIf { it.isNotEmpty() },
            detail?.optDouble("cost",0.0)?.let(::costLabel)?.takeIf { it.isNotEmpty() }).joinToString(" · ")
        Screen(t.getString("title"),subtitle,onBack={thread=""},actions={
            if (busy) IconButton(onClick={act(h,"stop")},enabled=h.online && !working) { StopGlyph(MaterialTheme.colorScheme.error) }
            Overflow { close ->
                DropdownMenuItem(text={Text("Rename")},leadingIcon={Icon(Icons.Filled.Edit,null)},
                    onClick={close();dialog="rename"},enabled=h.online)
                DropdownMenuItem(text={Text("Model")},leadingIcon={Icon(Icons.Filled.Build,null)},
                    onClick={close();dialog="model"},enabled=h.online && detail!=null)
                DropdownMenuItem(text={Text("Effort")},leadingIcon={Icon(Icons.Filled.Settings,null)},
                    onClick={close();dialog="effort"},enabled=h.online && detail!=null)
                DropdownMenuItem(text={Text(if (archived) "Restore" else "Archive")},leadingIcon={Icon(Icons.Filled.Done,null)},
                    onClick={close();act(h,"archive",body=JSONObject().put("archived",!archived)) { say(if (archived) "Restored" else "Archived") }},
                    enabled=h.online)
            }
        },bottom={ Composer(h,t,busy) }) { padding ->
            LazyColumn(Modifier.fillMaxSize(),contentPadding=padding.plus(16.dp),reverseLayout=true,
                verticalArrangement=Arrangement.spacedBy(12.dp)) {
                // Reversed: the newest item is first, so the list stays pinned to the bottom as rows arrive.
                if (request!=null && pending!=null) item(pending.getString("key")) { Request(h,t,request,pending) }
                else if (busy) item("working") { Working() }
                if (!h.online) item("offline") { Offline(h) }
                items(rows.size,contentType={ kindOf(rows[rows.size-1-it].getString("role")) }) { Message(rows[rows.size-1-it]) }
                if (detail==null) item("loading") {
                    EmptyState(if (h.online) "Loading…" else "No cached messages","")
                }
            }
        }
        when (dialog) {
            "rename" -> TextDialog("Rename thread","Title",initial=t.getString("title"),confirm="Rename",
                onDismiss={dialog=""}) { dialog=""; act(h,"rename",it) }
            "model", "effort" -> ChoiceDialog(h,detail!!,dialog) { dialog="" }
        }
    }

    private fun kindOf(role: String)=when (role) { "You" -> 0; "Agent" -> 1; "TJ" -> 2; else -> 3 }

    @Composable private fun Message(row: JSONObject) {
        val role=row.getString("role")
        val text=(if (row.optBoolean("truncated")) "…" else "")+row.getString("text")
        val s=MaterialTheme.colorScheme
        when (role) {
            "You" -> Row(Modifier.fillMaxWidth(),horizontalArrangement=Arrangement.End) {
                Surface(color=s.primaryContainer,shape=RoundedCornerShape(20.dp,20.dp,4.dp,20.dp),
                    modifier=Modifier.fillMaxWidth(0.88f).wrapContentWidth(Alignment.End)) {
                    SelectionContainer { Text(text,Modifier.padding(horizontal=14.dp,vertical=10.dp),color=s.onPrimaryContainer,
                        style=MaterialTheme.typography.bodyLarge) }
                }
            }
            "Agent" -> Markdown(text,Modifier.fillMaxWidth().padding(horizontal=4.dp))
            "TJ" -> Text(text,style=MaterialTheme.typography.labelMedium,color=s.onSurfaceVariant,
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

    @Composable private fun Working() {
        Row(verticalAlignment=Alignment.CenterVertically,modifier=Modifier.padding(horizontal=4.dp)) {
            CircularProgressIndicator(Modifier.size(16.dp),strokeWidth=2.dp)
            Spacer(Modifier.width(10.dp))
            Text("Working…",style=MaterialTheme.typography.labelLarge,color=MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }

    @Composable private fun Composer(h: Host,t: JSONObject,busy: Boolean) {
        val draftKey=h.name+":"+t.getString("id")
        val draft=Hosts.drafts[draftKey].orEmpty()
        val canSend=h.online && draft.isNotBlank() && !working
        Surface(color=MaterialTheme.colorScheme.surfaceContainer) {
            Row(Modifier.fillMaxWidth().windowInsetsPadding(WindowInsets.ime.union(WindowInsets.navigationBars))
                .padding(horizontal=12.dp,vertical=8.dp),verticalAlignment=Alignment.Bottom) {
                TextField(draft,{Hosts.drafts[draftKey]=it},modifier=Modifier.weight(1f),maxLines=6,enabled=h.online,
                    placeholder={Text(if (h.online) "Message ${t.optString("agent").ifEmpty { "the agent" }}" else "Offline")},
                    shape=RoundedCornerShape(24.dp),
                    colors=TextFieldDefaults.colors(focusedIndicatorColor=Color.Transparent,unfocusedIndicatorColor=Color.Transparent,
                        disabledIndicatorColor=Color.Transparent,
                        focusedContainerColor=MaterialTheme.colorScheme.surfaceContainerHighest,
                        unfocusedContainerColor=MaterialTheme.colorScheme.surfaceContainerHighest),
                    keyboardOptions=KeyboardOptions(capitalization=KeyboardCapitalization.Sentences))
                Spacer(Modifier.width(8.dp))
                if (busy && draft.isBlank()) FilledIconButton(onClick={act(h,"stop")},enabled=h.online && !working,
                    modifier=Modifier.size(52.dp),colors=IconButtonDefaults.filledIconButtonColors(
                        containerColor=MaterialTheme.colorScheme.errorContainer,contentColor=MaterialTheme.colorScheme.onErrorContainer)) {
                    StopGlyph()
                }
                else FilledIconButton(onClick={ act(h,"send",draft) { Hosts.drafts.remove(draftKey) } },enabled=canSend,
                    modifier=Modifier.size(52.dp)) { Icon(Icons.AutoMirrored.Filled.Send,"Send") }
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

    @Composable private fun TextDialog(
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

    @Composable private fun Request(h: Host,t: JSONObject,r: JSONObject,p: JSONObject) {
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
                        else -> "Allow $tool?"
                    },style=MaterialTheme.typography.titleMedium)
                }
                listOfNotNull(r.optString("description").takeIf { it.isNotBlank() && !r.isNull("description") },
                    r.optString("reason").takeIf { it.isNotBlank() && !r.isNull("reason") }).forEach {
                    Text(it,style=MaterialTheme.typography.bodyMedium,color=s.onSurfaceVariant)
                }
                when (kind) {
                    "question" -> questions.forEach { q -> Question(q,answers) }
                    "plan" -> Box(Modifier.heightIn(max=320.dp).verticalScroll(rememberScrollState())) {
                        Markdown(input.optString("plan",input.toString(2)))
                    }
                    "input" -> Text("Fill this in on the computer. From the phone you can only decline it.",
                        style=MaterialTheme.typography.bodyMedium)
                    else -> ToolInput(input)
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
        val op=if (panel.number!=0) "pr" else panel.op
        var data by remember(panel) { mutableStateOf<JSONObject?>(null) }
        var error by remember(panel) { mutableStateOf("") }
        var revision by remember { mutableIntStateOf(0) }
        var noting by remember { mutableStateOf(false) }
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
            while (isActive) {
                try {
                    data=Hosts.panel(h,body(op))
                    error=""
                } catch (e: CancellationException) { throw e }
                catch (e: Exception) { error=failure(e,false); break }
                if (op!="terminal") break
                delay(2000)
            }
        }
        val title=when (op) { "diff" -> "Changes"; "prs" -> "Pull requests"; "pr" -> "Pull request #${panel.number}"; "terminal" -> "Terminal"; else -> "Notes" }
        Screen(title,panel.name,onBack={back()},actions={
            if (op!="terminal") IconButton(onClick={data=null;error="";revision++}) { Icon(Icons.Filled.Refresh,"Reload") }
        },bottom={ if (op=="terminal") TerminalInput(h,data) { action,text -> write(action,text,"Terminal input") } },
            fab={ if (op=="notes") ExtendedFloatingActionButton(onClick={noting=true},icon={Icon(Icons.Filled.Add,null)},text={Text("Note")}) }) { padding ->
            val entries=data?.items("items").orEmpty()
            when {
                error.isNotEmpty() -> EmptyState("Couldn't load",error,Modifier.padding(padding)) {
                    OutlinedButton(onClick={error="";revision++}) { Text("Try again") }
                }
                !h.online && data==null -> Box(Modifier.padding(padding)) { Offline(h) }
                data==null -> Box(Modifier.padding(padding).fillMaxWidth().padding(32.dp),contentAlignment=Alignment.Center) { CircularProgressIndicator() }
                op=="terminal" -> Terminal(entries.firstOrNull(),padding)
                entries.isEmpty() -> EmptyState(when (op) { "diff" -> "No changes"; "prs" -> "No open pull requests"; else -> "No notes yet" },"",
                    Modifier.padding(padding))
                else -> LazyColumn(contentPadding=padding.plus(16.dp),verticalArrangement=Arrangement.spacedBy(12.dp)) {
                    items(entries.size) { i -> Entry(op,entries[i],i,entries.size,panel) }
                }
            }
        }
        if (noting) NoteDialog({noting=false}) { text -> write("note",text,"Save note") { noting=false } }
    }

    @Composable private fun Entry(op: String,entry: JSONObject,index: Int,count: Int,panel: Panel) {
        val s=MaterialTheme.colorScheme
        val title=entry.getString("title")
        val text=entry.optString("body")
        val patch=op=="diff" || (op=="pr" && index==1)
        var open by rememberSaveable(title) { mutableStateOf(!patch || count<=3) }
        Card(modifier=Modifier.fillMaxWidth(),onClick={
            if (entry.has("number")) this.panel=panel.copy(number=entry.getInt("number")) else open=!open
        },colors=CardDefaults.cardColors(containerColor=s.surfaceContainerLow)) {
            Column(Modifier.padding(16.dp),verticalArrangement=Arrangement.spacedBy(8.dp)) {
                Row(verticalAlignment=Alignment.CenterVertically) {
                    Text(title,style=if (patch) MaterialTheme.typography.bodyMedium.copy(fontFamily=FontFamily.Monospace)
                        else MaterialTheme.typography.titleSmall,modifier=Modifier.weight(1f))
                    if (entry.has("number")) Icon(Icons.AutoMirrored.Filled.KeyboardArrowRight,null)
                    else if (text.isNotBlank()) Icon(if (open) Icons.Filled.KeyboardArrowUp else Icons.Filled.KeyboardArrowDown,null)
                }
                if (open && text.isNotBlank()) when {
                    patch -> CodeBlock(text,annotated=remember(text) {
                        diff(text,Color(0xFF2E9E5B),s.error,s.tertiary)
                    })
                    op=="prs" -> Text(text,style=MaterialTheme.typography.bodyMedium,color=s.onSurfaceVariant)
                    else -> Markdown(text)
                }
            }
        }
    }

    @Composable private fun Terminal(entry: JSONObject?,padding: PaddingValues) {
        val text=entry?.optString("body").orEmpty()
        val scroll=rememberScrollState()
        LaunchedEffect(text) { scroll.scrollTo(scroll.maxValue) }
        Surface(color=Color(0xFF101114),contentColor=Color(0xFFE3E3E6),modifier=Modifier.fillMaxSize().padding(padding)) {
            Column(Modifier.verticalScroll(scroll).horizontalScroll(rememberScrollState()).padding(12.dp)) {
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
        Surface(color=MaterialTheme.colorScheme.surfaceContainer) {
            Column(Modifier.fillMaxWidth().windowInsetsPadding(WindowInsets.ime.union(WindowInsets.navigationBars)).padding(8.dp)) {
                Row(Modifier.horizontalScroll(rememberScrollState()),horizontalArrangement=Arrangement.spacedBy(6.dp)) {
                    if (attached) for ((name,seq) in listOf("Ctrl C" to "\u0003","Esc" to "\u001b","Tab" to "\t","↑" to "\u001b[A","↓" to "\u001b[B"))
                        SuggestionChip(onClick={write("type",seq)},label={Text(name,fontFamily=FontFamily.Monospace)},enabled=enabled)
                    SuggestionChip(onClick={write("spawn","")},label={Text("New shell")},enabled=enabled)
                }
                if (attached) Row(verticalAlignment=Alignment.CenterVertically) {
                    TextField(input,{input=it},modifier=Modifier.weight(1f),singleLine=true,placeholder={Text("Command")},
                        textStyle=MaterialTheme.typography.bodyMedium.copy(fontFamily=FontFamily.Monospace),
                        shape=RoundedCornerShape(24.dp),
                        colors=TextFieldDefaults.colors(focusedIndicatorColor=Color.Transparent,unfocusedIndicatorColor=Color.Transparent),
                        keyboardOptions=KeyboardOptions(autoCorrectEnabled=false,capitalization=KeyboardCapitalization.None,imeAction=ImeAction.Send),
                        keyboardActions=KeyboardActions(onSend={ if (enabled) { write("type",input+"\r"); input="" } }))
                    Spacer(Modifier.width(8.dp))
                    FilledIconButton(onClick={write("type",input+"\r");input=""},enabled=enabled) {
                        Icon(Icons.AutoMirrored.Filled.Send,"Run")
                    }
                }
            }
        }
    }

    @Composable private fun NoteDialog(onDismiss: ()->Unit,onSave: (String)->Unit) {
        var title by rememberSaveable { mutableStateOf("") }
        var details by rememberSaveable { mutableStateOf("") }
        AlertDialog(onDismissRequest=onDismiss,title={Text("New note")},
            text={
                Column(verticalArrangement=Arrangement.spacedBy(8.dp)) {
                    OutlinedTextField(title,{title=it.replace('\n',' ')},label={Text("Title")},singleLine=true,modifier=Modifier.fillMaxWidth(),
                        keyboardOptions=KeyboardOptions(capitalization=KeyboardCapitalization.Sentences,imeAction=ImeAction.Next))
                    OutlinedTextField(details,{details=it},label={Text("Details (optional)")},minLines=3,maxLines=8,modifier=Modifier.fillMaxWidth(),
                        keyboardOptions=KeyboardOptions(capitalization=KeyboardCapitalization.Sentences))
                }
            },
            confirmButton={TextButton(onClick={onSave(title.trim()+"\n"+details.trim())},enabled=title.isNotBlank() && !working) { Text("Save") }},
            dismissButton={TextButton(onClick=onDismiss) { Text("Cancel") }})
    }
}

private fun PaddingValues.plus(all: androidx.compose.ui.unit.Dp) = object : PaddingValues {
    override fun calculateLeftPadding(layoutDirection: androidx.compose.ui.unit.LayoutDirection) =
        this@plus.calculateLeftPadding(layoutDirection)+all
    override fun calculateRightPadding(layoutDirection: androidx.compose.ui.unit.LayoutDirection) =
        this@plus.calculateRightPadding(layoutDirection)+all
    override fun calculateTopPadding() = this@plus.calculateTopPadding()+all
    override fun calculateBottomPadding() = this@plus.calculateBottomPadding()+all
}
