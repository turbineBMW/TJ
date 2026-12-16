package dev.turbinebmw.tj

import android.content.Intent
import android.hardware.biometrics.BiometricManager.Authenticators.*
import android.hardware.biometrics.BiometricPrompt
import android.os.*
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.*
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.*
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.unit.dp
import androidx.lifecycle.*
import androidx.work.*
import kotlinx.coroutines.*
import org.json.JSONObject
import java.util.concurrent.TimeUnit

class MainActivity : ComponentActivity() {
    private var host by mutableStateOf("")
    private var thread by mutableStateOf("")
    private var working by mutableStateOf(false)
    private var signal: CancellationSignal? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        enableEdgeToEdge()
        Hosts.init(this)
        if (Build.VERSION.SDK_INT>=33 && checkSelfPermission(android.Manifest.permission.POST_NOTIFICATIONS)!=android.content.pm.PackageManager.PERMISSION_GRANTED)
            requestPermissions(arrayOf(android.Manifest.permission.POST_NOTIFICATIONS),1)
        WorkManager.getInstance(this).enqueueUniquePeriodicWork("availability",ExistingPeriodicWorkPolicy.KEEP,
            PeriodicWorkRequestBuilder<CheckHosts>(15,TimeUnit.MINUTES).build())
        open(intent)
        lifecycleScope.launch {
            repeatOnLifecycle(Lifecycle.State.STARTED) {
                while (isActive) {
                    Hosts.poll(host,thread)
                    delay(if (thread.isEmpty()) 5000 else 1800)
                }
            }
        }
        setContent {
            val colors = if (isSystemInDarkTheme()) dynamicDarkColorScheme(this) else dynamicLightColorScheme(this)
            MaterialTheme(colorScheme=colors) {
                Surface(Modifier.fillMaxSize()) { App() }
            }
        }
    }

    override fun onNewIntent(intent: Intent) { super.onNewIntent(intent); open(intent) }
    override fun onDestroy() { signal?.cancel(); super.onDestroy() }
    private fun open(intent: Intent) {
        val path = intent.data?.pathSegments ?: return
        host = path.getOrNull(0).orEmpty().takeIf { it in Hosts.all.value }.orEmpty()
        thread = if (host.isEmpty()) "" else path.getOrNull(1).orEmpty()
    }

    private fun message(s: String) = Toast.makeText(this,s,Toast.LENGTH_LONG).show()

    private fun confirm(title: String, action: suspend () -> Unit) {
        if (working) return
        working=true
        signal=CancellationSignal()
        BiometricPrompt.Builder(this).setTitle(title)
            .setAllowedAuthenticators(BIOMETRIC_STRONG or DEVICE_CREDENTIAL).build()
            .authenticate(signal!!,mainExecutor,object: BiometricPrompt.AuthenticationCallback() {
                override fun onAuthenticationError(code: Int,reason: CharSequence) {
                    working=false
                    message(reason.toString())
                }
                override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult) {
                    lifecycleScope.launch {
                        try { action() }
                        catch (e: Exception) { message("Check the host before retrying. "+e.message) }
                        finally { working=false }
                    }
                }
            })
    }

    private fun act(h: Host,op: String,text: String="",body: JSONObject=JSONObject(),done: ()->Unit={}) {
        val target=thread
        confirm(op.replaceFirstChar { it.uppercase() }+" · "+h.name.substringBefore('.')) {
            val result=Hosts.command(h,target,body.put("op",op).put("text",text))
            if (host==h.name && thread==target) { thread=result; done() }
        }
    }

    @Composable private fun App() {
        val hosts by Hosts.all.collectAsState()
        val h=hosts[host]
        val id=thread
        val t=h?.threads?.find { it.getString("id")==id }
        fun back() { if (thread.isNotEmpty()) thread="" else host="" }
        BackHandler(host.isNotEmpty()) { back() }
        LaunchedEffect(host,id) { Hosts.poll(host,id) }
        Column(Modifier.safeDrawingPadding().imePadding().padding(horizontal=18.dp)) {
            Row(verticalAlignment=androidx.compose.ui.Alignment.CenterVertically) {
                if (h!=null) TextButton(onClick={back()}) { Text("‹ Back") }
                Text(t?.getString("title") ?: h?.name?.substringBefore('.') ?: "TJ  /  Inbox",
                    style=MaterialTheme.typography.headlineSmall,modifier=Modifier.weight(1f),maxLines=2)
                TextButton(onClick={lifecycleScope.launch { Hosts.poll(host,id) }}) { Text("Refresh") }
            }
            if (working) LinearProgressIndicator(Modifier.fillMaxWidth())
            if (h!=null) Status(h)
            key(host,id) {
                when {
                    h==null -> Inbox(hosts.values)
                    id.isEmpty() -> Projects(h)
                    t==null -> Text("Thread unavailable on this computer")
                    else -> Conversation(h,t)
                }
            }
        }
    }

    @Composable private fun Status(h: Host) {
        val last=android.text.format.DateUtils.getRelativeTimeSpanString(h.last)
        Text(if(h.online) "Connected · "+h.name else "${h.status} · Cached · Last contact $last",
            style=MaterialTheme.typography.labelLarge,
            color=if(h.online) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.error,
            modifier=Modifier.padding(vertical=6.dp))
    }

    @Composable private fun Inbox(hosts: Collection<Host>) {
        var name by rememberSaveable {
            mutableStateOf(intent.getStringExtra("pairingHost")?.takeIf(::serveName).orEmpty())
        }
        var code by remember(name) { mutableStateOf("") }
        val live by Hosts.monitoring.collectAsState()
        val service=Intent(this,Monitor::class.java)
        var filter by remember { mutableStateOf("") }
        LazyColumn(verticalArrangement=Arrangement.spacedBy(10.dp)) {
            item {
                Row(verticalAlignment=androidx.compose.ui.Alignment.CenterVertically) {
                    Text("Live monitoring",Modifier.weight(1f),style=MaterialTheme.typography.titleMedium)
                    Switch(live,{ if(it) startForegroundService(service) else stopService(service) })
                }
                Text(if(live) "Checking every 10 seconds while active" else "Periodic background checks may be delayed",
                    style=MaterialTheme.typography.bodySmall)
            }
            if (hosts.size>1) item {
                Row(Modifier.horizontalScroll(rememberScrollState())) {
                    for (name in listOf("")+hosts.map { it.name }) {
                        FilterChip(filter==name,{filter=name},{Text(name.substringBefore('.').ifEmpty { "All" })})
                        Spacer(Modifier.width(6.dp))
                    }
                }
            }
            hosts.filter { filter.isEmpty() || filter==it.name }.forEach { h ->
                items(h.threads.filter { it.optJSONObject("event")!=null }) { t ->
                    FilledTonalButton(onClick={host=h.name;thread=t.getString("id")},modifier=Modifier.fillMaxWidth()) {
                        Text(h.name.substringBefore('.')+" · "+t.getJSONObject("event").getString("kind")+" · "+t.getString("title"))
                    }
                }
            }
            item { Section("Computers") }
            items(hosts.toList()) { h ->
                Card(onClick={host=h.name;thread=""},modifier=Modifier.fillMaxWidth()) {
                    Column(Modifier.padding(16.dp)) {
                        Text(h.name,fontWeight=FontWeight.Bold)
                        Status(h)
                        Text("${h.projects.size} projects  ·  ${h.threads.count { it.optBoolean("busy") }} active")
                    }
                }
            }
            item {
                Section("Pair a computer")
                Text("On the computer, open TJ → Settings → General → Start pairing. Check the address and enter the code within 30 seconds.")
                OutlinedTextField(name,{name=it},label={Text("Tailscale address and port")},singleLine=true,
                    placeholder={Text("computer.tailnet.ts.net:8443")},modifier=Modifier.fillMaxWidth())
                OutlinedTextField(code,{code=it.filter { c -> c in '0'..'9' }.take(6)},
                    label={Text("6-digit pairing code")},singleLine=true,
                    keyboardOptions=KeyboardOptions(keyboardType=KeyboardType.Number),
                    modifier=Modifier.fillMaxWidth())
                Button(onClick={
                    val address=pairingAddress(name)
                    val entered=code
                    confirm("Pair with $address") {
                        Hosts.pair(address,entered)
                        code=""
                        name=""
                        host=address
                        message("Paired with $address")
                    }
                },enabled=!working && validCode(code) && serveName(pairingAddress(name))) { Text("Pair") }
                if (name.isNotBlank() && !serveName(pairingAddress(name)))
                    Text("Use the full .ts.net address shown in TJ, including its port.",color=MaterialTheme.colorScheme.error)
            }
        }
    }

    @Composable private fun Section(s: String) {
        Text(s,style=MaterialTheme.typography.titleLarge,modifier=Modifier.padding(vertical=10.dp))
    }

    @Composable private fun ColumnScope.Projects(h: Host) {
        var panel by remember { mutableStateOf<Pair<JSONObject,String>?>(null) }
        panel?.let { (project,op) ->
            BackHandler { panel=null }
            ProjectPanel(h,project,op) { panel=null }
            return
        }
        var path by remember { mutableStateOf("") }
        LazyColumn {
            h.projects.forEach { p ->
                item {
                    Row(verticalAlignment=androidx.compose.ui.Alignment.CenterVertically) {
                        Text(p.getString("name"),Modifier.weight(1f),style=MaterialTheme.typography.titleLarge)
                        var menu by remember(p.getString("id")) { mutableStateOf(false) }
                        Box {
                            TextButton(onClick={menu=true},enabled=h.online) { Text("+ Thread") }
                            DropdownMenu(expanded=menu,onDismissRequest={menu=false}) {
                                for (agent in listOf("Default","Claude","Codex","Antigravity")) {
                                    DropdownMenuItem(text={Text(agent)},onClick={
                                        menu=false
                                        act(h,"new",body=JSONObject().put("project",p.getString("id")).put("agent",agent))
                                    })
                                }
                            }
                        }
                    }
                }
                item {
                    Row(Modifier.horizontalScroll(rememberScrollState())) {
                        for ((op,label) in mapOf("diff" to "Changes","prs" to "Open PRs","terminal" to "Terminal","notes" to "Notes")) {
                            TextButton(onClick={
                                if (op=="terminal") confirm("View terminal on "+h.name) { panel=p to op }
                                else panel=p to op
                            },enabled=h.online) { Text(label) }
                        }
                    }
                }
                items(p.items("threads").sortedBy { it.optBoolean("archived") }) { t ->
                    ListItem(headlineContent={Text(t.getString("title"))},supportingContent={
                        Text(t.getString("agent")+when {
                            t.optBoolean("busy") -> " · Active"
                            t.optBoolean("archived") -> " · Archived"
                            else -> ""
                        })
                    },modifier=Modifier.clickable { thread=t.getString("id") })
                }
                item { HorizontalDivider() }
            }
            item {
                Section("Add project")
                OutlinedTextField(path,{path=it},label={Text("Folder on this computer")},modifier=Modifier.fillMaxWidth())
                Button(onClick={act(h,"add",path){path=""}},enabled=h.online && path.isNotBlank()) { Text("Add folder") }
                TextButton(onClick={confirm("Forget ${h.name}") { Hosts.remove(h.name);host="" }}) { Text("Forget computer and cached history") }
            }
        }
    }

    @Composable private fun ColumnScope.ProjectPanel(h: Host,p: JSONObject,op: String,close: ()->Unit) {
        var data by remember { mutableStateOf<JSONObject?>(null) }
        var error by remember { mutableStateOf("") }
        var input by remember { mutableStateOf("") }
        var number by remember { mutableIntStateOf(0) }
        var revision by remember { mutableIntStateOf(0) }
        val project=p.getString("id")
        val state=rememberLazyListState()
        suspend fun run(action: String,value: String="",target: String?=null): JSONObject = withContext(Dispatchers.IO) {
            check(h.online && Hosts.all.value[h.name]?.key==h.key) { "Refresh the computer first" }
            val body=JSONObject().put("op",action).put("project",project).put("number",number)
                .put("target",target).put("text",value).put("epoch",h.epoch)
                .put("id",java.util.UUID.randomUUID().toString())
            h.request(body).getJSONObject("data")
        }
        fun write(action: String,value: String) {
            val target=data?.optString("target")
            confirm(if(action=="note") "Save note" else "Terminal input · "+h.name) {
                data=run(action,value,target)
                input=""
                revision++
            }
        }
        LaunchedEffect(number,revision,h.epoch,h.online) {
            if (!h.online) return@LaunchedEffect
            do {
                try {
                    data=run(if(number==0) op else "pr")
                    error=""
                } catch(e: CancellationException) { throw e }
                catch(e: Exception) { error=e.message ?: "Request failed"; break }
                if (op!="terminal") break
                delay(1600)
            } while(isActive)
        }
        Row {
            TextButton(onClick={if(number!=0) {number=0;data=null} else close()}) { Text("‹ "+p.getString("name")) }
            TextButton(onClick={revision++}) { Text("Reload") }
        }
        if(error.isNotEmpty()) Text(error,color=MaterialTheme.colorScheme.error)
        else if(data==null) LinearProgressIndicator(Modifier.fillMaxWidth())
        val entries=data?.items("items").orEmpty()
        LazyColumn(Modifier.fillMaxWidth().weight(1f),state) {
            if(entries.isEmpty() && data!=null) item { Text("Nothing here yet") }
            items(entries) { entry ->
                Section(entry.getString("title"))
                val text=entry.optString("body")
                SelectionContainer {
                    Text(text,style=MaterialTheme.typography.bodySmall,
                        fontFamily=androidx.compose.ui.text.font.FontFamily.Monospace)
                }
                if(entry.has("number")) TextButton(onClick={number=entry.getInt("number");data=null}) { Text("Read pull request") }
                HorizontalDivider(Modifier.padding(vertical=8.dp))
            }
        }
        if (op=="terminal" || op=="notes") {
            OutlinedTextField(input,{input=it},label={Text(if(op=="notes") "Note title, then details" else "Shell input")},
                modifier=Modifier.fillMaxWidth(),maxLines=4)
            Row(Modifier.horizontalScroll(rememberScrollState())) {
                if(op=="notes") Button(onClick={write("note",input)},enabled=h.online && input.isNotBlank()) { Text("Add note") }
                else {
                    if (data?.has("target")==true) {
                        Button(onClick={write("type",input+"\r")},enabled=h.online) { Text("Enter") }
                        for ((name,seq) in mapOf("Ctrl C" to "\u0003","Esc" to "\u001b","Tab" to "\t","↑" to "\u001b[A","↓" to "\u001b[B")) {
                            TextButton(onClick={write("type",seq)},enabled=h.online) { Text(name) }
                        }
                    }
                    TextButton(onClick={write("spawn","")},enabled=h.online) { Text("New shell") }
                }
            }
        }
    }

    @Composable private fun ColumnScope.Conversation(h: Host,t: JSONObject) {
        val detail=h.history[thread]
        val rows=detail?.items("rows").orEmpty()
        val state=rememberLazyListState()
        var draft by remember { mutableStateOf("") }
        var mode by remember { mutableStateOf("send") }
        val archived=t.optBoolean("archived")
        val request=detail?.optJSONObject("request")
        val pending=detail?.optJSONObject("pending")
        LaunchedEffect(rows.size,request?.optString("id")) {
            if (rows.isNotEmpty() && (state.firstVisibleItemIndex==0 || !state.canScrollForward || request!=null))
                state.scrollToItem(rows.lastIndex)
        }
        if (detail!=null) Text(detail.optString("model")+" · USD %.3f".format(detail.optDouble("cost",0.0)),
            style=MaterialTheme.typography.labelMedium)
        LazyColumn(Modifier.weight(1f),state,verticalArrangement=Arrangement.spacedBy(10.dp)) {
            if (detail==null) item { Text(if (h.online) "Loading conversation…" else "No cached messages") }
            items(rows) { row ->
                val role=row.getString("role")
                Surface(shape=MaterialTheme.shapes.large,color=if(role=="You") MaterialTheme.colorScheme.primaryContainer
                    else MaterialTheme.colorScheme.surfaceContainer,modifier=Modifier.fillMaxWidth()) {
                    Column(Modifier.padding(14.dp)) {
                        Text(role,style=MaterialTheme.typography.labelLarge,color=MaterialTheme.colorScheme.primary)
                        SelectionContainer { Text((if(row.optBoolean("truncated")) "…" else "")+row.getString("text")) }
                    }
                }
            }
            if (request!=null && pending!=null) item(pending.getString("key")) { Request(h,t,request,pending) }
        }
        OutlinedTextField(draft,{draft=it},modifier=Modifier.fillMaxWidth(),maxLines=4,
            label={Text(if(mode=="send") "Message" else mode.replaceFirstChar { it.uppercase() })})
        Row(Modifier.horizontalScroll(rememberScrollState())) {
            Button(onClick={act(h,mode,draft){draft="";mode="send"}},
                enabled=h.online && draft.isNotBlank() && !working) { Text(if(mode=="send") "Send" else "Save") }
            for (option in listOf("send","rename","model","effort").filter { it!=mode }) {
                TextButton(onClick={mode=option}) { Text(if(option=="send") "Message" else option.replaceFirstChar { it.uppercase() }) }
            }
            TextButton(onClick={act(h,"archive",body=JSONObject().put("archived",!archived))},enabled=h.online) {
                Text(if(archived) "Restore" else "Archive")
            }
            if(t.optBoolean("busy")) TextButton(onClick={act(h,"stop")},enabled=h.online) { Text("Stop") }
        }
    }

    @Composable private fun Request(h: Host,t: JSONObject,r: JSONObject,p: JSONObject) {
        val kind=p.getString("kind")
        val key=p.getString("key")
        val answers=remember { mutableStateMapOf<String,String>() }
        val current=h.online && h.history[thread]?.optString("epoch")==h.epoch && t.optJSONObject("event")?.optString("key")==key
        fun decide(choice: String) {
            act(h,"answer",body=JSONObject().put("choice",choice).put("key",key).put("answers",JSONObject(answers.toMap())))
        }
        Column {
            Section(r.getString("tool_name"))
            if (kind=="question") {
                r.getJSONObject("input").items("questions").forEach { q ->
                    val title=q.getString("question")
                    Text(title,fontWeight=FontWeight.Bold)
                    q.items("options").forEach { option ->
                        val label=option.getString("label")
                        OutlinedButton(onClick={
                            if (q.optBoolean("multiSelect")) {
                                val choices=answers[title].orEmpty().split(", ").filter { it.isNotEmpty() }.toMutableSet()
                                if (!choices.add(label)) choices.remove(label)
                                answers[title]=choices.joinToString(", ")
                            } else answers[title]=label
                        }) { Text(label+" "+option.optString("description")) }
                    }
                    OutlinedTextField(answers[title].orEmpty(),{answers[title]=it},label={Text("Your answer")})
                }
            } else SelectionContainer { Text(r.toString(2)) }
            Row {
                if (kind!="input") Button(onClick={decide(if(kind=="question") "answer" else "approve")},enabled=current) {
                    Text(if(kind=="question") "Answer" else "Approve once")
                }
                TextButton(onClick={decide("decline")},enabled=current) { Text("Decline") }
            }
        }
    }
}
