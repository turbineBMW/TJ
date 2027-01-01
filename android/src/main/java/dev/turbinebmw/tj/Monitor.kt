package dev.turbinebmw.tj

import android.app.*
import android.content.Context
import android.content.Intent
import android.net.ConnectivityManager
import android.net.Network
import android.net.Uri
import android.os.SystemClock
import androidx.work.Worker
import androidx.work.WorkerParameters
import kotlinx.coroutines.*
import kotlinx.coroutines.flow.*

object Alerts {
    fun init(c: Context) {
        val manager = c.getSystemService(NotificationManager::class.java)
        for ((id,title) in mapOf("requests" to "Questions and approvals","prompts" to "Passwords and PINs","turns" to "Finished and failed turns",
            "hosts" to "Computer availability","monitor" to "Live monitoring")) {
            manager.createNotificationChannel(NotificationChannel(id,title,when (id) {
                "monitor" -> NotificationManager.IMPORTANCE_LOW
                "prompts" -> NotificationManager.IMPORTANCE_HIGH
                else -> NotificationManager.IMPORTANCE_DEFAULT
            }))
        }
    }

    fun build(c: Context, channel: String, title: String, host: String="", thread: String="", prompt: String=""): Notification {
        val intent = Intent(c,MainActivity::class.java).setData(Uri.Builder().scheme("tj")
            .authority("open").appendPath(host).appendPath(thread)
            .apply { if (prompt.isNotEmpty()) appendQueryParameter("prompt",prompt) }.build())
        val open = PendingIntent.getActivity(c,0,intent,PendingIntent.FLAG_IMMUTABLE)
        return Notification.Builder(c,channel).setContentTitle(title).setContentText(shortName(host))
            .setSmallIcon(R.drawable.ic_stat_tj).setContentIntent(open)
            .setVisibility(Notification.VISIBILITY_SECRET).setAutoCancel(channel!="monitor")
            .setOngoing(channel=="monitor").setOnlyAlertOnce(channel=="prompts").build()
    }

    fun clear(c: Context,h: Host) {
        val manager = c.getSystemService(NotificationManager::class.java)
        manager.cancel(h.name,2)
        h.threads.forEach { manager.cancel(h.name+":"+it.getString("id"),3) }
        h.prompts.forEach { manager.cancel(h.name+":"+it.getString("id"),4) }
    }

    fun changed(c: Context,old: Host,h: Host) {
        val manager = c.getSystemService(NotificationManager::class.java)
        if (!manager.areNotificationsEnabled()) return
        val watch = Hosts.watch.value
        val now = h.prompts.map { it.getString("id") }.toSet()
        old.prompts.map { it.getString("id") }.filter { it !in now }.forEach { manager.cancel(h.name+":"+it,4) }
        val before = old.prompts.map { it.getString("id") }.toSet()
        for (p in h.prompts) {
            val (id,thread) = p.getString("id") to p.optString("thread")
            // Also again, for its title, when the computer fills in what the relay left out.
            val news = id !in before || old.prompts.any { it.getString("id")==id && !it.has("kind") && p.has("kind") }
            if (news && watch.thread(h.name,thread)) manager.notify(h.name+":"+id,4,
                build(c,"prompts",p.str("title") ?: "Password or permission needed",h.name,thread,id))
        }
        if (old.outage!=h.outage && watch.computer(h.name)) manager.notify(h.name,2,
            build(c,"hosts",
            if (!h.outage) "Reconnected" else if (h.waits) "Went offline while waiting for you" else h.status,h.name))
        val previous = old.threads.associateBy { it.getString("id") }
        val current = h.threads.associateBy { it.getString("id") }
        for (id in previous.keys + current.keys) {
            val before = previous[id]?.optJSONObject("event")
            val event = current[id]?.optJSONObject("event")
            val tag = h.name+":"+id
            if (before?.optString("key")==event?.optString("key")) continue
            if (event==null) { manager.cancel(tag,3); continue }
            if (!watch.thread(h.name,id)) continue
            val kind = event.getString("kind")
            val channel = if (kind=="finished" || kind=="stopped") "turns" else "requests"
            val title = when (kind) {
                "finished" -> "Turn finished"
                "stopped" -> "Turn stopped"
                "approval" -> "Approval requested"
                "plan" -> "Review plan"
                else -> "Input needed"
            }
            manager.notify(tag,3,build(c,channel,title,h.name,id))
        }
    }
}

/**
 * Live monitoring, for relays without [Push]: holds one stream from each, which says at once when a thread wants the
 * user or a computer goes offline. Nothing is sent while nothing happens, apart from a
 * heartbeat every two minutes.
 */
class Monitor : Service() {
    private val scope = CoroutineScope(SupervisorJob()+Dispatchers.IO)
    /** Goes up when the network changes, which leaves the old connections dead. */
    private val network = MutableStateFlow(0)
    private var rest: Job? = null
    private val awake by lazy {
        getSystemService(android.os.PowerManager::class.java).newWakeLock(android.os.PowerManager.PARTIAL_WAKE_LOCK,"tj:alert")
    }
    private val callback = object: ConnectivityManager.NetworkCallback() {
        override fun onAvailable(n: Network) { network.update { it+1 } }
    }

    override fun onCreate() {
        super.onCreate()
        Hosts.init(this)
        Hosts.monitoring.value=true
        getSystemService(ConnectivityManager::class.java).registerDefaultNetworkCallback(callback)
        scope.launch {
            // Start again when the computers to follow change, or the network does.
            combine(Push.live.filterNotNull(),network) { names,_ -> names }.collectLatest { names ->
                coroutineScope {
                    for ((relay,mine) in names.groupBy { it.substringBefore('/') }) launch { follow(relay,mine) }
                }
            }
        }
    }

    private fun notice(): Notification {
        val watch = Hosts.watch.value
        return Alerts.build(this,"monitor",if (watch.everything) "Watching every thread"
            else if (watch.bells.size==1) "Watching 1 thread" else "Watching ${watch.bells.size} threads")
    }

    private suspend fun follow(relay: String,names: List<String>) {
        var failures=0
        while (true) {
            val began=SystemClock.elapsedRealtime()
            try { listen(relay,names) }
            catch (e: CancellationException) { throw e }
            catch (e: Exception) { currentCoroutineContext().ensureActive() }
            failures = if (SystemClock.elapsedRealtime()-began>60000) 0 else failures+1
            delay(retryDelay(failures))
        }
    }

    private suspend fun listen(relay: String,names: List<String>) = coroutineScope {
        val conn=Certificate.open("https://$relay/v1/alerts?computers="+names.joinToString(",") { shortName(it) })
        // A blocked read only ends when its connection does.
        val closer=launch(start=CoroutineStart.UNDISPATCHED) { try { awaitCancellation() } finally { conn.disconnect() } }
        try {
            conn.connectTimeout=15000
            conn.readTimeout=180000
            conn.setRequestProperty("Accept","text/event-stream")
            runInterruptible { check(conn.responseCode==200) { "HTTP ${conn.responseCode}" } }
            conn.inputStream.bufferedReader().use { lines ->
                while (true) {
                    val line=lines.readLine() ?: break
                    if (!line.startsWith("data:")) continue
                    // The phone may go back to sleep as soon as the packet is read.
                    awake.acquire(30000)
                    try {
                        val state=org.json.JSONObject(line.substring(5))
                        Hosts.reported(relay+"/"+state.getString("computer"),state.getBoolean("online"),state.items("alerts"))
                    } finally { if (awake.isHeld) awake.release() }
                }
            }
        } finally { closer.cancel() }
    }

    override fun onStartCommand(intent: Intent?,flags: Int,startId: Int): Int {
        // Android may refuse when it restarts the service itself. The app starts it again when opened.
        return try {
            startForeground(1,notice())
            // Only now, since a service may not stop before it has shown its notification.
            if (rest==null) rest=scope.launch {
                combine(Hosts.watch,Push.live) { _,live -> live }.collect {
                    if (it==null || it.isNotEmpty()) getSystemService(NotificationManager::class.java).notify(1,notice()) else stopSelf()
                }
            }
            START_STICKY
        }
        catch (e: IllegalStateException) { stopSelf(); START_NOT_STICKY }
    }
    override fun onDestroy() {
        getSystemService(ConnectivityManager::class.java).unregisterNetworkCallback(callback)
        scope.cancel()
        Hosts.monitoring.value=false
        super.onDestroy()
    }
    override fun onBind(intent: Intent?) = null
}

class CheckHosts(c: Context,p: WorkerParameters): Worker(c,p) {
    override fun doWork(): Result {
        Hosts.init(applicationContext)
        runBlocking { Hosts.poll(periodic=true); withTimeoutOrNull(30000) { Push.sync() } }
        Hosts.flush()
        return Result.success()
    }
}
