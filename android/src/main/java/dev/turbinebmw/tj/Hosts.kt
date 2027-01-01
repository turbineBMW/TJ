package dev.turbinebmw.tj

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.AtomicFile
import java.io.File
import java.net.URL
import java.security.KeyStore
import java.util.UUID
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec
import javax.net.ssl.HttpsURLConnection
import kotlinx.coroutines.*
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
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
    val prompts: List<JSONObject> = emptyList()
) {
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
        return (if (same) this else copy(prompts=next)) to next.all { it.has("kind") }
    }

    fun request(body: JSONObject) = JSONObject(String(exchange(Seal.id(key.substringBefore('.')),key.substringAfter('.'),body,name))).also {
        if (it.has("error")) error(it.getString("error"))
    }
}

/** Sends a sealed request through the relay and opens the reply. */
private fun exchange(device: ByteArray, secret: String, body: JSONObject, name: String): ByteArray {
    val sealed = Seal.request(device,secret,body.toString().toByteArray())
    val conn = Certificate.open("https://$name")
    try {
        conn.connectTimeout = 9000
        conn.readTimeout = readTimeout(body.optString("op"))
        conn.requestMethod = "POST"
        conn.setRequestProperty("Content-Type", "application/octet-stream")
        conn.doOutput = true
        conn.setFixedLengthStreamingMode(sealed.size)
        conn.outputStream.use { it.write(sealed) }
        val code = conn.responseCode
        // Read every response to the end and close it without disconnect(), so the pooled
        // TLS connection is reused. A fresh handshake on every poll costs far more battery
        // and radio time than the request itself.
        val reply = (if (code < 400) conn.inputStream else conn.errorStream)?.use { it.readBytes() } ?: ByteArray(0)
        when (code) {
            200 -> Unit
            401 -> error("Device key rejected. Pair again.")
            403 -> error("Pairing code used or expired. Start pairing again on TJ.")
            502 -> error("The relay isn't running")
            503 -> error("Offline")
            504 -> throw java.net.SocketTimeoutException("No reply")
            else -> error("HTTP $code")
        }
        return Seal.reply(sealed,secret,reply)
    } catch (e: java.io.IOException) {
        // A broken pooled connection must not be handed to the next request.
        conn.disconnect()
        throw e
    }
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
    /** Which threads to be told about. [Monitor] runs while it asks for any. */
    val watch = MutableStateFlow(Watch())
    /** The computer the app opens on, or empty to start with all of them. */
    val home = MutableStateFlow("")
    /** Event keys the user has opened on this phone. Finished turns they have seen leave the inbox. */
    val seen = MutableStateFlow<Set<String>>(emptySet())
    /** Unsent messages per computer and thread, kept while the app process lives. */
    val drafts = androidx.compose.runtime.mutableStateMapOf<String, String>()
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
    private val locks = java.util.concurrent.ConcurrentHashMap<String, Mutex>()
    private val saved = java.util.concurrent.ConcurrentHashMap<String, Long>()
    private fun lock(name: String) = locks.computeIfAbsent(name) { Mutex() }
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

    suspend fun remove(name: String) = withContext(Dispatchers.IO) {
        lock(name).withLock {
            AtomicFile(Vault.file(context,name)).delete()
            all.value[name]?.let { Alerts.clear(context,it) }
            all.update { it - name }
            if (home.value==name) setHome("")
            setWatch { w -> w.copy(bells=w.bells.filterNot { it.substringBeforeLast(':')==name }.toSet()) }
        }
    }

    suspend fun pair(name: String,secret: String) = withContext(Dispatchers.IO) {
        lock(name).withLock {
            val result = try {
                JSONObject(String(exchange(Seal.pairing,secret,JSONObject(),name)))
            } catch (e: javax.net.ssl.SSLException) {
                error("The relay refused this phone's certificate. Check it's the right one and still approved.")
            } catch (e: java.io.IOException) {
                error("Cannot reach ${name.substringBefore('/')}. Check this phone's internet connection.")
            }
            val key=result.getString("key")
            check(key.matches(Regex("[a-f0-9]{32}[.][a-f0-9]{64}"))) { "Invalid pairing response" }
            val paired=Host(name,key)
            // The code was consumed. Keep the credential even if the first refresh fails.
            Vault.save(context,paired)
            all.update { it + (name to paired) }
            runCatching { fetch(paired,"") }
        }
    }

    private fun fetch(h: Host, thread: String) {
        val cached = h.history[thread]
        // Send the tags of what is cached; the host leaves out the parts that haven't changed.
        val body = JSONObject().put("op","snapshot").put("thread",thread).put("have",h.data.optString("tag"))
        if (thread.isNotEmpty() && cached != null) body.put("have_detail",cached.optString("tag"))
        val result = h.request(body)
        val epoch = result.getString("epoch")
        val reply = result.getJSONObject("data")
        val data = if (reply.optBoolean("same")) h.data else reply.also { it.remove("detail") }
        var history = h.history
        val detail = when {
            thread.isEmpty() -> null
            reply.optBoolean("detail_same") -> cached?.takeIf { it.optString("epoch") != epoch }?.let { JSONObject(it.toString()) }
            else -> reply.optJSONObject("detail")?.put("tag",reply.optString("detail_tag"))
        }
        if (detail != null) {
            detail.put("epoch",epoch)
            history = LinkedHashMap(h.history).apply {
                remove(thread)
                put(thread,detail)
                while (size>8) remove(keys.first())
            }
        }
        val asked = reply.items("askpass")
        val prompts = if (asked.map { it.toString() }==h.prompts.map { it.toString() }) h.prompts else asked
        val now = System.currentTimeMillis()
        val changed = prompts !== h.prompts || data !== h.data || history !== h.history || epoch != h.epoch || !h.online || h.outage
        // Unchanged polls don't touch the UI state, so the screen doesn't recompose every few seconds.
        if (!changed && now - h.last < 30000) return
        val next = h.copy(data=data,epoch=epoch,status="Connected",failures=0,last=now,history=history,outage=false,prompts=prompts)
        if (changed || now - (saved[h.name] ?: 0L) > 300000) {
            Vault.save(context,next)
            saved[h.name] = now
        }
        all.update { it + (h.name to next) }
        if (changed) Alerts.changed(context,h,next)
        // A removed thread takes its bell along, or monitoring would run on for nothing.
        if (data !== h.data) {
            val ids = next.threads.map { bellKey(h.name,it.getString("id")) }.toSet()
            setWatch { w -> w.copy(bells=w.bells.filter { it.substringBeforeLast(':')!=h.name || it in ids }.toSet()) }
        }
    }

    /** Polls [names] (every computer by default) at once, skipping any that is already busy. */
    suspend fun poll(selected: String="", thread: String="", periodic: Boolean=false,
                     names: Collection<String> = all.value.keys) = coroutineScope {
        names.map { name -> launch(Dispatchers.IO) {
            val mutex = lock(name)
            if (!mutex.tryLock()) return@launch
            try {
                val h = all.value[name] ?: return@launch
                try { fetch(h,if (name==selected) thread else "") }
                catch (e: Exception) {
                    val reason = when (e) {
                        is IllegalStateException -> e.message ?: "Host error"
                        is javax.net.ssl.SSLException -> "Certificate refused"
                        else -> "Unreachable"
                    }
                    val down = outage(h.outage,h.failures,periodic,System.currentTimeMillis()-h.last)
                    val next = h.copy(status=reason,failures=h.failures+1,outage=down)
                    all.update { it + (name to next) }
                    if (down && !h.outage) {
                        Alerts.changed(context,h,next)
                        Vault.save(context,next)
                    }
                }
            } finally { mutex.unlock() }
        } }.joinAll()
    }

    /**
     * Applies what the relay says about a computer: shows its alerts, and reports it offline or
     * back. Asks the computer itself only about a thread this phone hasn't seen.
     */
    suspend fun reported(name: String, online: Boolean, alerts: List<JSONObject>) {
        val known = lock(name).withLock {
            val h = all.value[name] ?: return
            if (!online) {
                if (h.outage) return
                val next = h.copy(status="Offline",failures=h.failures+1,outage=true)
                all.update { it + (name to next) }
                Alerts.changed(context,h,next)
                withContext(Dispatchers.IO) { Vault.save(context,next) }
                return
            }
            val (asks,events) = alerts.partition { it.getString("kind")=="askpass" }
            val (threads,threadsKnown) = h.withAlerts(events)
            val (next,promptsKnown) = threads.withPrompts(asks)
            val known = threadsKnown && promptsKnown
            if (next !== h) {
                all.update { it + (name to next) }
                Alerts.changed(context,h,next.copy(outage=h.outage))
                withContext(Dispatchers.IO) { Vault.save(context,next) }
            }
            known && h.online && !h.outage
        }
        if (!known) poll(names=listOf(name))
    }

    /** Whether anything on [hosts] is running or waiting, so polls should come quickly. */
    fun lively(hosts: Collection<Host> = all.value.values) =
        hosts.any { h -> h.prompts.isNotEmpty() || h.threads.any { it.optBoolean("busy") || it.optJSONObject("event")?.optString("kind") in waiting } }

    suspend fun command(h: Host, thread: String, body: JSONObject) = withContext(Dispatchers.IO) {
        lock(h.name).withLock {
            val current = all.value[h.name]
            check(current!=null && current.online && current.epoch==h.epoch && current.key==h.key) { "Refresh first" }
            val result = current.request(body.put("id",UUID.randomUUID().toString())
                .put("thread",thread).put("epoch",h.epoch))
            val target = result.getJSONObject("data").optString("thread",thread)
            fetch(current,target)
            target
        }
    }

    /** Refreshes [h] with [thread]'s history, for example a thread the host just started. */
    suspend fun open(h: Host, thread: String) = withContext(Dispatchers.IO) {
        lock(h.name).withLock { all.value[h.name]?.let { runCatching { fetch(it,thread) } } }
    }

    /** Runs a project panel request (diff, PRs, notes, terminal) on the computer. */
    suspend fun panel(h: Host, body: JSONObject): JSONObject = withContext(Dispatchers.IO) {
        val current = all.value[h.name]
        check(current != null && current.online && current.key == h.key) { "Refresh the computer first" }
        current.request(body.put("epoch",current.epoch).put("id",UUID.randomUUID().toString())).getJSONObject("data")
    }
}
