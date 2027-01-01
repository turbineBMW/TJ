package dev.turbinebmw.tj

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.AtomicFile
import java.io.File
import java.security.KeyStore
import java.util.UUID
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec
import kotlinx.coroutines.*
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.update
import org.json.JSONObject

fun JSONObject.items(name: String): List<JSONObject> {
    val a = optJSONArray(name) ?: return emptyList()
    return List(a.length()) { a.getJSONObject(it) }
}

/** Operations that wait on Git or GitHub, which can take far longer than a snapshot. */
private val slowOps = setOf("prs","pr","gh","gh_account","pulls","pull","checks","runs","jobs","log","fix","tracked_refresh")

/** How long to wait for the reply to [op]: pushes, pulls and merges with a local tidy-up get the longest. */
fun readTimeout(op: String) = when {
    op.startsWith("git_") || op=="pr_merge" || op=="pr_checkout" -> 120000
    op in slowOps || op.startsWith("pr_") || op.startsWith("run_") -> 60000
    else -> 9000
}

data class Host(
    val name: String, val key: String, val epoch: String = "",
    val data: JSONObject = JSONObject(), val history: Map<String, JSONObject> = emptyMap(),
    val last: Long = 0L, val status: String = "Checking", val failures: Int = 0,
    val outage: Boolean = false,
    /** Passwords and permissions the computer asks for now. Never saved on the phone. */
    val prompts: List<JSONObject> = emptyList(),
    /** The computer's tag for [prompts], or empty when they came from the relay. */
    val promptsTag: String = "",
    /** The latest snapshot's number. Zero from a TJ that can't keep a request waiting for news. */
    val seq: Long = 0
) {
    val live get() = seq > 0

    val projects get() = data.items("projects")
    val threads get() = projects.flatMap { it.items("threads") }
    val online get() = status == "Connected"

    /** Whether the computer says what is open in its sidebar; TJ before 2027 doesn't. */
    val sorted get() = threads.isEmpty() || threads.any { it.has("open") }

    /**
     * The threads open in the computer's sidebar, in its order, then any other that waits on the
     * user. An older TJ doesn't say which are open: the ones with something going on stand in.
     */
    val open: List<JSONObject> get() {
        fun waits(t: JSONObject) = t.optJSONObject("event")?.optString("kind") in waiting
        if (!sorted) return threads.filter { it.optBoolean("busy") || it.optJSONObject("event") != null }
        val (shown, rest) = threads.partition { !it.isNull("open") }
        return shown.sortedBy { it.getInt("open") } + rest.filter(::waits)
    }

    /** The projects pinned in the sidebar, in its order. */
    val pinned get() = projects.filter { !it.isNull("pin") }.sortedBy { it.getInt("pin") }

    /** Whether a request on this computer waits for the user. */
    val waits get() = threads.any { it.optJSONObject("event")?.optString("kind") in waiting }

    /**
     * This computer with the events the relay reports, and whether it knows every thread they
     * are for. The relay has no titles, so an unknown thread needs a request to the computer.
     */
    fun withAlerts(alerts: List<JSONObject>): Pair<Host,Boolean> {
        val events = alerts.associateBy { it.getString("thread") }
        val known = threads.map { it.getString("id") }.toSet()
        fun event(t: JSONObject) = t.optJSONObject("event")?.optString("key")
        if (threads.all { event(it)==events[it.getString("id")]?.optString("key") }) return this to known.containsAll(events.keys)
        // A copy: the screen may be drawing the current one. Without its tag, the next
        // snapshot is a full one.
        val copy = JSONObject(data.toString()).apply { remove("tag") }
        for (t in copy.items("projects").flatMap { it.items("threads") }) {
            val e = events[t.getString("id")]
            t.put("event",if (e==null) JSONObject.NULL else JSONObject().put("kind",e.getString("kind")).put("key",e.getString("key")))
        }
        return copy(data=copy) to known.containsAll(events.keys)
    }

    /**
     * This computer with the prompts the relay reports, and whether it knows what each says.
     * The relay only has their IDs and threads.
     */
    fun withPrompts(alerts: List<JSONObject>): Pair<Host,Boolean> {
        val known = prompts.associateBy { it.getString("id") }
        val next = alerts.map { a -> known[a.getString("key")] ?: JSONObject().put("id",a.getString("key")).put("thread",a.getString("thread")) }
        val same = next.map { it.getString("id") } == prompts.map { it.getString("id") }
        return (if (same) this else copy(prompts=next,promptsTag="")) to next.all { it.has("kind") }
    }

    /** What this phone has already, so the computer only sends what it doesn't. */
    fun have(thread: String) = JSONObject().put("have",data.optString("tag")).put("have_askpass",promptsTag).put("delta",true).put("cards",true).also {
        if (thread.isNotEmpty()) history[thread]?.let { d -> it.put("have_detail",d.optString("tag")) }
    }

    /**
     * This computer after a snapshot [reply] about [thread], which was asked for with what [base]
     * had. This one may have moved on since: a newer snapshot stays.
     */
    fun merged(base: Host, thread: String, epoch: String, reply: JSONObject, now: Long): Host {
        val number = reply.optLong("seq")
        if (epoch == this.epoch && number < seq) return this
        val tag = reply.optString("tag")
        val nextData = when {
            reply.optBoolean("same") -> if (data.optString("tag")==tag) data else base.data
            else -> JSONObject().put("tag",tag).put("projects",
                reply.optJSONArray("projects_delta")?.let { whole(base.data.optJSONArray("projects"),it) } ?: reply.getJSONArray("projects"))
        }
        val cached = base.history[thread]
        val change = reply.optJSONObject("detail_delta")
        val detail = when {
            thread.isEmpty() -> null
            reply.optBoolean("detail_same") -> cached?.takeIf { it.optString("epoch") != epoch }?.let { JSONObject(it.toString()) }
            change != null -> {
                checkNotNull(cached) { "The reply is incomplete" }
                change.put("rows",whole(cached.optJSONArray("rows"),change.getJSONArray("rows")))
                if (!change.has("models")) change.put("models",cached.opt("models"))
                change
            }
            else -> reply.optJSONObject("detail")
        }
        var nextHistory = history
        if (detail != null) {
            detail.put("tag",reply.optString("detail_tag")).put("epoch",epoch)
            nextHistory = LinkedHashMap(history).apply {
                remove(thread)
                put(thread,detail)
                while (size>8) remove(keys.first())
            }
        }
        val asked = when {
            !reply.optBoolean("askpass_same") -> reply.items("askpass")
            promptsTag==reply.optString("askpass_tag") -> prompts
            else -> base.prompts
        }
        val nextPrompts = if (asked.map { it.toString() }==prompts.map { it.toString() }) prompts else asked
        val changed = nextPrompts !== prompts || nextData !== data || nextHistory !== history || epoch != this.epoch || !online || outage
        // Unchanged polls don't touch the UI state, so the screen doesn't recompose every few seconds.
        if (!changed && number == 0L && now - last < 30000) return this
        return copy(data=nextData,epoch=epoch,status="Connected",failures=0,last=now,history=nextHistory,outage=false,
            prompts=nextPrompts,promptsTag=reply.optString("askpass_tag"),seq=number)
    }

    /** A list from its changes: a number stands for the item at that place in [old]. */
    private fun whole(old: org.json.JSONArray?, changes: org.json.JSONArray) = org.json.JSONArray().also { out ->
        for (i in 0 until changes.length()) out.put(changes.get(i).let { if (it is Number) checkNotNull(old).get(it.toInt()) else it })
    }

    suspend fun request(body: JSONObject) =
        JSONObject(exchange(Seal.id(key.substringBefore('.')),key.substringAfter('.'),body.put("z",1),name)).also {
            if (it.has("error")) error(it.getString("error"))
        }
}

/** Sends a sealed request through the relay and opens the reply. */
private suspend fun exchange(device: ByteArray, secret: String, body: JSONObject, name: String): String {
    val sealed = Seal.request(device,secret,body.toString().toByteArray())
    val wait = body.optInt("wait")
    val (code,reply) = Link.post("https://$name",sealed,readTimeout(body.optString("op"))+wait,wait>0)
    when (code) {
        200 -> Unit
        401 -> error("Device key rejected. Pair again.")
        403 -> error("Pairing code used or expired. Start pairing again on TJ.")
        502 -> error("The relay isn't running")
        503 -> error("Offline")
        504 -> throw java.net.SocketTimeoutException("No reply")
        else -> error("HTTP $code")
    }
    return Seal.unpack(Seal.reply(sealed,secret,reply))
}

private object Vault {
    private val key by lazy {
        val store = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        store.getKey("tj", null) as? SecretKey ?: KeyGenerator.getInstance("AES", "AndroidKeyStore").run {
            init(KeyGenParameterSpec.Builder("tj", KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes("GCM").setEncryptionPaddings("NoPadding").build())
            generateKey()
        }
    }

    /** An address holds a slash and maybe a colon, which a file name can't or shouldn't. */
    fun file(context: Context, name: String) = File(context.noBackupFilesDir,name.replace('/','_').replace(':','_')+".tj")

    fun save(context: Context, host: Host) {
        val doc = JSONObject().put("name",host.name).put("key",host.key).put("last",host.last)
            .put("data",host.data).put("history",JSONObject(host.history)).put("outage",host.outage)
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE,key)
        val bytes = cipher.iv + cipher.doFinal(doc.toString().toByteArray())
        val file = AtomicFile(file(context,host.name))
        val out = file.startWrite()
        try { out.write(bytes); file.finishWrite(out) }
        catch (e: Exception) { file.failWrite(out); throw e }
    }

    fun load(context: Context) = context.noBackupFilesDir.listFiles().orEmpty()
        .filter { it.extension=="tj" }.mapNotNull { file ->
            runCatching {
                val bytes = AtomicFile(file).readFully()
                val cipher = Cipher.getInstance("AES/GCM/NoPadding")
                cipher.init(Cipher.DECRYPT_MODE,key,GCMParameterSpec(128,bytes,0,12))
                val doc = JSONObject(String(cipher.doFinal(bytes,12,bytes.size-12)))
                val history = doc.getJSONObject("history")
                Host(doc.getString("name"),doc.getString("key"),last=doc.getLong("last"),
                    data=doc.getJSONObject("data"),outage=doc.optBoolean("outage"),
                    history=history.keys().asSequence().associateWith { history.getJSONObject(it) })
            }.getOrNull()
            // Computers paired over Tailscale, by older versions, can't be reached any more.
            .also { if (it!=null && !relayAddress(it.name)) file.delete() }?.takeIf { relayAddress(it.name) }
        }.associateBy { it.name }
}

object Hosts {
    val all = MutableStateFlow<Map<String, Host>>(emptyMap())
    val monitoring = MutableStateFlow(false)
    /** Which threads to be told about, through [Push] or [Monitor]. */
    val watch = MutableStateFlow(Watch())
    /** The computer the app opens on, or empty to start with all of them. */
    val home = MutableStateFlow("")
    /** Event keys the user has opened on this phone. Finished turns they have seen leave the inbox. */
    val seen = MutableStateFlow<Set<String>>(emptySet())
    /** Unsent messages per computer and thread, kept while the app process lives. */
    val drafts = androidx.compose.runtime.mutableStateMapOf<String, String>()
    /** Messages on their way, per computer and thread, shown until the computer has them. */
    val sending = androidx.compose.runtime.mutableStateMapOf<String, String>()
    /** Refreshes under way per computer, other than requests that just wait for news. */
    val loads = MutableStateFlow<Map<String, Load>>(emptyMap())
    /** The project tools open in the app, innermost last. */
    val panels = androidx.compose.runtime.mutableStateOf(listOf<Panel>())
    /** Tabs and filters per computer and project. */
    val choices = androidx.compose.runtime.mutableStateMapOf<String, String>()
    /** The last reply to each panel read. */
    val cache = androidx.compose.runtime.mutableStateMapOf<String, JSONObject>()
    /** Line comments written on a pull request's files, sent with its next review. */
    val reviewDrafts = androidx.compose.runtime.mutableStateMapOf<String, List<Draft>>()
    /** The app is on screen and polls by itself, so live monitoring can rest. */
    @Volatile var foreground = false
    /** Writes the cache behind the screen's back. */
    private val disk = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val unsaved = java.util.concurrent.ConcurrentHashMap<String, Job>()
    private lateinit var context: android.app.Application
    private val prefs by lazy { context.getSharedPreferences("tj", Context.MODE_PRIVATE) }

    @Synchronized fun init(c: Context) {
        if (::context.isInitialized) return
        context = c.applicationContext as android.app.Application
        Alerts.init(context)
        Certificate.init(context)
        all.value = Vault.load(context)
        seen.value = prefs.getStringSet("seen", emptySet()).orEmpty()
        home.value = prefs.getString("home", "").orEmpty()
        watch.value = Watch(prefs.getBoolean("everything", false), prefs.getStringSet("bells", emptySet()).orEmpty())
        Push.init(context)
    }

    @Synchronized fun setWatch(change: (Watch) -> Watch) {
        val next = change(watch.value)
        if (next == watch.value) return
        watch.value = next
        prefs.edit().putBoolean("everything", next.everything).putStringSet("bells", next.bells).apply()
    }

    fun setHome(name: String) {
        home.value = name
        prefs.edit().putString("home", name).apply()
    }

    /** Remembers that the user looked at a thread's latest event and clears its notification. */
    fun markSeen(h: Host, thread: String) {
        val key = h.threads.find { it.getString("id") == thread }?.optJSONObject("event")?.optString("key") ?: return
        if (key in seen.value) return
        val live = all.value.values.flatMap { it.threads }.mapNotNull { it.optJSONObject("event")?.optString("key") }.toSet()
        seen.update { (it intersect live) + key }
        prefs.edit().putStringSet("seen", seen.value).apply()
        context.getSystemService(android.app.NotificationManager::class.java).cancel(h.name + ":" + thread, 3)
    }

    /** Applies [change] to a computer as it is now, tells the user what's new and saves it a little later. */
    private fun commit(name: String, change: (Host) -> Host): Host? {
        val (old,next) = synchronized(this) {
            val old = all.value[name] ?: return null
            val next = change(old)
            if (next === old) return old
            all.update { it + (name to next) }
            old to next
        }
        val changed = next.data !== old.data || next.history !== old.history || next.prompts !== old.prompts ||
            next.epoch != old.epoch || next.status != old.status || next.outage != old.outage
        if (changed) Alerts.changed(context,old,next)
        if (next.outage && !old.outage) write(name) else if (changed || next.last - old.last > 300000) save(name)
        return next
    }

    /** Encrypting and writing the cache can take longer than the request did, so it waits its turn. */
    private fun save(name: String) {
        unsaved.computeIfAbsent(name) { disk.launch { delay(5000); write(name) } }
    }

    private fun write(name: String) {
        unsaved.remove(name)
        synchronized(disk) { all.value[name]?.let { Vault.save(context,it) } }
    }

    /** Saves what is still waiting, before the app may be stopped. */
    fun flush() { for (name in unsaved.keys.toList()) { unsaved[name]?.cancel(); write(name) } }

    suspend fun remove(name: String) = withContext(Dispatchers.IO) {
        val h = all.value[name]
        all.update { it - name }
        unsaved.remove(name)?.cancel()
        synchronized(disk) { AtomicFile(Vault.file(context,name)).delete() }
        h?.let { Alerts.clear(context,it) }
        if (home.value==name) setHome("")
        setWatch { w -> w.copy(bells=w.bells.filterNot { it.substringBeforeLast(':')==name }.toSet()) }
    }

    suspend fun pair(name: String,secret: String) = withContext(Dispatchers.IO) {
        val result = try {
            JSONObject(exchange(Seal.pairing,secret,JSONObject(),name))
        } catch (e: javax.net.ssl.SSLException) {
            error("The relay refused this phone's certificate. Check it's the right one and still approved.")
        } catch (e: java.io.IOException) {
            error("Cannot reach ${name.substringBefore('/')}. Check this phone's internet connection.")
        }
        val key=result.getString("key")
        check(key.matches(Regex("[a-f0-9]{32}[.][a-f0-9]{64}"))) { "Invalid pairing response" }
        // The code was consumed. Keep the credential even if the first refresh fails.
        all.update { it + (name to Host(name,key)) }
        write(name)
        refresh(name,"")
        Unit
    }

    /** Takes in a snapshot that was asked for with what [base] had. */
    private fun accept(base: Host, thread: String, epoch: String, reply: JSONObject) {
        val before = all.value[base.name]
        val next = commit(base.name) { now ->
            // Paired again meanwhile: this is for the old key.
            if (now.key != base.key) now else now.merged(base,thread,epoch,reply,System.currentTimeMillis())
        } ?: return
        // A removed thread takes its bell along, or monitoring would run on for nothing.
        if (next.data !== before?.data) {
            val ids = next.threads.map { bellKey(next.name,it.getString("id")) }.toSet()
            setWatch { w -> w.copy(bells=w.bells.filter { it.substringBeforeLast(':')!=next.name || it in ids }.toSet()) }
        }
    }

    /**
     * Gets a computer's latest state, with [thread]'s conversation. With [wait], the computer
     * answers once something changes or that many milliseconds have passed. Whether it worked; a
     * request that waited and failed changes nothing, since a plain one tells more.
     */
    suspend fun refresh(name: String, thread: String, wait: Long = 0, periodic: Boolean = false, quiet: Boolean = true): Boolean =
        withContext(Dispatchers.IO) {
            val base = all.value[name] ?: return@withContext false
            val load = Load(android.os.SystemClock.elapsedRealtime(),quiet)
            if (wait==0L) loads.update { if (quiet && name in it) it else it + (name to load) }
            try {
                val body = base.have(thread).put("op","snapshot").put("thread",thread)
                if (wait>0) body.put("wait",wait)
                // A packet lost at the wrong moment can hold a connection up for many seconds. This
                // only reads, so it can be asked again on a new one.
                val reply = if (wait>0) base.request(body)
                    else try { withTimeoutOrNull(4000) { base.request(body) } } catch (e: java.io.IOException) { null }
                        ?: run { Link.moved(end=false); base.request(body) }
                accept(base,thread,reply.getString("epoch"),reply.getJSONObject("data"))
                true
            } catch (e: CancellationException) { throw e }
            catch (e: Exception) {
                if (wait>0) return@withContext false
                val reason = when (e) {
                    is IllegalStateException -> e.message ?: "Host error"
                    is javax.net.ssl.SSLException -> "Certificate refused"
                    is org.json.JSONException -> "Unexpected reply"
                    else -> "Unreachable"
                }
                commit(name) { h ->
                    if (h.key != base.key) h else h.copy(status=reason,failures=h.failures+1,
                        outage=outage(h.outage,h.failures,periodic,System.currentTimeMillis()-h.last),
                        // Whatever was wrong, the next one starts over with everything.
                        data=if (e is java.io.IOException) h.data else JSONObject(h.data.toString()).apply { remove("tag") })
                }
                false
            } finally { loads.update { if (it[name]==load) it - name else it } }
        }

    /** Refreshes [names] (every computer by default) at once. */
    suspend fun poll(periodic: Boolean=false, names: Collection<String> = all.value.keys) = coroutineScope {
        for (name in names) launch { refresh(name,"",periodic=periodic) }
    }

    /**
     * Applies what the relay says about a computer: shows its alerts, and reports it offline or
     * back. Asks the computer itself only about a thread this phone hasn't seen. False if that failed.
     */
    suspend fun reported(name: String, online: Boolean, alerts: List<JSONObject>): Boolean {
        if (!online) {
            commit(name) { h -> if (h.outage) h else h.copy(status="Offline",failures=h.failures+1,outage=true) }
            return true
        }
        var known = false
        commit(name) { h ->
            val (asks,events) = alerts.partition { it.getString("kind")=="askpass" }
            val (threads,threadsKnown) = h.withAlerts(events)
            val (next,promptsKnown) = threads.withPrompts(asks)
            known = threadsKnown && promptsKnown && h.online && !h.outage
            next
        }
        return known || refresh(name,"")
    }

    /** Whether anything on [hosts] is running or waiting, so polls should come quickly. */
    fun lively(hosts: Collection<Host> = all.value.values) =
        hosts.any { h -> h.prompts.isNotEmpty() || h.threads.any { it.optBoolean("busy") || it.optJSONObject("event")?.optString("kind") in waiting } }

    /** Runs a command on a thread and gives the thread it was about, such as the one it started. */
    suspend fun command(h: Host, thread: String, body: JSONObject) = withContext(Dispatchers.IO) {
        val current = all.value[h.name]
        check(current!=null && current.online && current.epoch==h.epoch && current.key==h.key) { "Refresh first" }
        val result = current.request(body.put("id",UUID.randomUUID().toString())
            .put("thread",thread).put("epoch",h.epoch).put("snap",current.have(thread)))
        val data = result.getJSONObject("data")
        val target = data.optString("thread",thread)
        val snap = data.optJSONObject("snap")
        // It worked, whatever becomes of showing it. An older TJ doesn't send along what changed.
        if (snap!=null) runCatching { accept(current,target,result.getString("epoch"),snap) }
        else if (!current.live) refresh(h.name,target)
        target
    }

    /** Refreshes [h] with [thread]'s history, for example a thread the host just started. */
    suspend fun open(h: Host, thread: String) { refresh(h.name,thread) }

    /** Runs a project panel request (diff, PRs, notes, terminal) on the computer. */
    suspend fun panel(h: Host, body: JSONObject): JSONObject = withContext(Dispatchers.IO) {
        val current = all.value[h.name]
        check(current != null && current.online && current.key == h.key) { "Refresh the computer first" }
        current.request(body.put("epoch",current.epoch).put("id",UUID.randomUUID().toString())).getJSONObject("data")
    }
}
