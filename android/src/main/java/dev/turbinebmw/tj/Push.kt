package dev.turbinebmw.tj

import android.app.NotificationManager
import android.content.Context
import com.google.firebase.FirebaseApp
import com.google.firebase.FirebaseOptions
import com.google.firebase.messaging.FirebaseMessaging
import com.google.firebase.messaging.FirebaseMessagingService
import com.google.firebase.messaging.RemoteMessage
import kotlin.coroutines.resume
import kotlin.coroutines.resumeWithException
import kotlinx.coroutines.*
import kotlinx.coroutines.flow.*
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import org.json.JSONArray
import org.json.JSONObject

/** The relay a computer is on, from its address. */
fun relayOf(name: String) = name.substringBefore('/')

/** What to ask [relay] to wake this phone for: each of its computers with the threads, or null for all of them. */
fun wish(watch: Watch, names: Collection<String>, relay: String): Map<String,List<String>?> =
    if (!watch.live) emptyMap() else names.filter { relayOf(it)==relay && watch.computer(it) }.sorted().associate { name ->
        shortName(name) to if (watch.everything) null
            else watch.bells.filter { it.substringBeforeLast(':')==name }.map { it.substringAfterLast(':') }.sorted()
    }

/**
 * Alerts through Google's push service, for relays that are set up for it. A push says nothing:
 * it wakes the app, which asks the relay what is new. [Monitor] covers the other relays.
 */
object Push {
    private const val HOUR = 3600000L
    /** The computers that need [Monitor], or null until that is known. */
    val live = MutableStateFlow<Set<String>?>(null)
    private lateinit var context: Context
    private val prefs by lazy { context.getSharedPreferences("push",Context.MODE_PRIVATE) }
    private val scope = CoroutineScope(SupervisorJob()+Dispatchers.IO)
    private val turn = Mutex()

    /** What each relay last accepted, so a change is noticed. */
    private var done: JSONObject
        get() = JSONObject(prefs.getString("done","{}")!!)
        set(v) = prefs.edit().putString("done",v.toString()).apply()
    private val token get() = prefs.getString("token","").orEmpty()

    fun init(c: Context) {
        context = c
        // Google's library needs this before a push or a new token arrives.
        prefs.getString("project",null)?.let { runCatching { start(JSONObject(it)) } }
        val names = Hosts.all.value.keys
        val open = uncovered(Hosts.watch.value,names)
        if (open.isEmpty()) live.value = open
        scope.launch {
            combine(Hosts.all.map { it.keys.toSet() },Hosts.watch) { n,w -> n to w }.distinctUntilChanged().collectLatest {
                var failures = 0
                while (!sync()) delay((60000L shl failures++.coerceAtMost(6)).coerceAtMost(HOUR))
            }
        }
    }

    private fun start(project: JSONObject) {
        val options = FirebaseOptions.Builder().setProjectId(project.getString("project_id"))
            .setApplicationId(project.getString("app_id")).setApiKey(project.getString("api_key"))
            .setGcmSenderId(project.getString("sender_id")).build()
        FirebaseApp.getApps(context).firstOrNull { it.name==FirebaseApp.DEFAULT_APP_NAME }?.let {
            if (it.options==options) return
            it.delete()
        }
        FirebaseApp.initializeApp(context,options)
    }

    private fun body(wish: Map<String,List<String>?>,token: String) = JSONObject().put("token",token)
        .put("computers",JSONObject().apply { wish.forEach { (n,t) -> put(n,if (t==null) JSONObject.NULL else JSONArray(t)) } }).toString()

    private fun uncovered(watch: Watch,names: Collection<String>): Set<String> {
        val done = done
        return if (!watch.live) emptySet() else names.filter { watch.computer(it) }
            .filter { done.optString(relayOf(it)) != body(wish(watch,names,relayOf(it)),token) }.toSet()
    }

    /** Registers again if that was over [age] ago, in case the relay forgot this phone. */
    fun renew(age: Long = HOUR) { scope.launch { sync(age) } }

    /**
     * Tells each relay what to wake this phone for, if that changed or was over [age] ago. False
     * if one couldn't be told; until then [Monitor] covers it, unless it already knew.
     */
    suspend fun sync(age: Long = 24*HOUR): Boolean = withContext(Dispatchers.IO) { turn.withLock {
        val names = Hosts.all.value.keys
        val watch = Hosts.watch.value
        val old = System.currentTimeMillis()-prefs.getLong("at",0) !in 0..age
        var project: String? = null
        var fine = true
        for (relay in names.map(::relayOf).toSet()+done.keys().asSequence().toSet()) {
            val wish = wish(watch,names,relay)
            if (wish.isEmpty() && !done.has(relay)) continue
            if (!old && wish.isNotEmpty() && done.optString(relay)==body(wish,token)) continue
            try {
                if (wish.isNotEmpty()) {
                    val (code,reply) = Certificate.call("GET","https://$relay/v1/push")
                    // Not set up, or an older relay.
                    if (code==404) { done = done.apply { remove(relay) }; continue }
                    check(code==200) { "HTTP $code" }
                    // The app can only be registered with one project. Another relay's stays live.
                    if (project!=null && project!=reply) { done = done.apply { remove(relay) }; continue }
                    project = reply
                    start(JSONObject(reply))
                    prefs.edit().putString("project",reply).putString("token",ask()).apply()
                }
                val body = body(wish,token)
                val (code,_) = Certificate.call("PUT","https://$relay/v1/push",body)
                check(code==204 || (code==404 && wish.isEmpty())) { "HTTP $code" }
                done = done.apply { if (wish.isEmpty()) remove(relay) else put(relay,body) }
            } catch (e: CancellationException) { throw e }
            catch (e: Exception) { android.util.Log.w("tj","Push registration failed",e); fine = false }
        }
        if (old && fine) prefs.edit().putLong("at",System.currentTimeMillis()).apply()
        live.value = uncovered(watch,names)
        fine
    } }

    /** This app's address at Google. */
    private suspend fun ask() = withTimeout(20000) {
        suspendCancellableCoroutine<String> { next ->
            FirebaseMessaging.getInstance().token.addOnCompleteListener {
                if (it.isSuccessful) next.resume(it.result) else next.resumeWithException(it.exception ?: IllegalStateException("No token"))
            }
        }
    }

    fun changed(new: String) {
        if (new==token) return
        prefs.edit().putString("token",new).apply()
        runBlocking { withTimeoutOrNull(15000) { sync() } }
    }

    /** Asks the relays what changed. With [news], the user hears that something did even if they can't be asked. */
    fun woken(news: Boolean) {
        val manager = context.getSystemService(NotificationManager::class.java)
        val told = runBlocking { withTimeoutOrNull(15000) { runCatching { look() }.getOrDefault(false) } } ?: false
        Hosts.flush()
        if (!Hosts.foreground) Link.rest()
        if (told) manager.cancel(5)
        else if (news && !Hosts.foreground) manager.notify(5,Alerts.build(context,"requests","TJ has news for you"))
    }

    private suspend fun look(): Boolean = withContext(Dispatchers.IO) {
        val relays = done.keys().asSequence().toSet()
        val watch = Hosts.watch.value
        Hosts.all.value.keys.filter { relayOf(it) in relays && watch.computer(it) }.groupBy(::relayOf).map { (relay,names) ->
            async {
                val (code,reply) = Certificate.call("GET","https://$relay/v1/state?computers="+names.joinToString(",") { shortName(it) })
                check(code==200) { "HTTP $code" }
                val states = JSONArray(reply)
                List(states.length()) { states.getJSONObject(it) }.map { s ->
                    async { Hosts.reported(relay+"/"+s.getString("computer"),s.getBoolean("online"),s.items("alerts")) }
                }.awaitAll().all { it }
            }
        }.awaitAll().all { it }
    }
}

/** Google Play services starts this when a push arrives, even if the app isn't running. */
class Wake : FirebaseMessagingService() {
    override fun onCreate() { super.onCreate(); Hosts.init(this) }
    override fun onMessageReceived(message: RemoteMessage) = Push.woken(message.data["news"]=="1")
    /** Too many waited while the phone was off. */
    override fun onDeletedMessages() = Push.woken(true)
    override fun onNewToken(token: String) = Push.changed(token)
}
