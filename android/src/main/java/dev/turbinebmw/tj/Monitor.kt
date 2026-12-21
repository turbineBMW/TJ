package dev.turbinebmw.tj

import android.app.*
import android.content.Context
import android.content.Intent
import android.net.Uri
import androidx.work.Worker
import androidx.work.WorkerParameters
import kotlinx.coroutines.*

object Alerts {
    fun init(c: Context) {
        val manager = c.getSystemService(NotificationManager::class.java)
        for ((id,title) in mapOf("requests" to "Questions and approvals","turns" to "Finished and failed turns",
            "hosts" to "Computer availability","monitor" to "Live monitoring")) {
            manager.createNotificationChannel(NotificationChannel(id,title,
                if (id=="monitor") NotificationManager.IMPORTANCE_LOW else NotificationManager.IMPORTANCE_DEFAULT))
        }
    }

    fun build(c: Context, channel: String, title: String, host: String="", thread: String=""): Notification {
        val intent = Intent(c,MainActivity::class.java).setData(Uri.Builder().scheme("tj")
            .authority("open").appendPath(host).appendPath(thread).build())
        val open = PendingIntent.getActivity(c,0,intent,PendingIntent.FLAG_IMMUTABLE)
        return Notification.Builder(c,channel).setContentTitle(title).setContentText(host.substringBefore('.'))
            .setSmallIcon(R.drawable.ic_stat_tj).setContentIntent(open)
            .setVisibility(Notification.VISIBILITY_SECRET).setAutoCancel(channel!="monitor")
            .setOngoing(channel=="monitor").build()
    }

    fun clear(c: Context,h: Host) {
        val manager = c.getSystemService(NotificationManager::class.java)
        manager.cancel(h.name,2)
        h.threads.forEach { manager.cancel(h.name+":"+it.getString("id"),3) }
    }

    fun changed(c: Context,old: Host,h: Host) {
        val manager = c.getSystemService(NotificationManager::class.java)
        if (!manager.areNotificationsEnabled()) return
        if (old.outage!=h.outage) manager.notify(h.name,2,
            build(c,"hosts",if (h.outage) h.status else "Reconnected",h.name))
        val previous = old.threads.associateBy { it.getString("id") }
        val current = h.threads.associateBy { it.getString("id") }
        for (id in previous.keys + current.keys) {
            val before = previous[id]?.optJSONObject("event")
            val event = current[id]?.optJSONObject("event")
            val tag = h.name+":"+id
            if (before?.optString("key")==event?.optString("key")) continue
            if (event==null) { manager.cancel(tag,3); continue }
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

class Monitor : Service() {
    private val scope = CoroutineScope(SupervisorJob()+Dispatchers.IO)
    override fun onCreate() {
        super.onCreate()
        Hosts.init(this)
        startForeground(1,Alerts.build(this,"monitor","Watching your TJ computers"))
        Hosts.monitoring.value=true
        scope.launch {
            while (isActive) {
                // While the app is open it polls by itself; polling here as well only doubles the traffic.
                if (!Hosts.foreground) Hosts.poll()
                delay(monitorDelay(Hosts.lively()))
            }
        }
    }
    override fun onStartCommand(intent: Intent?,flags: Int,startId: Int) = START_NOT_STICKY
    override fun onDestroy() {
        scope.cancel()
        Hosts.monitoring.value=false
        super.onDestroy()
    }
    override fun onBind(intent: Intent?) = null
}

class CheckHosts(c: Context,p: WorkerParameters): Worker(c,p) {
    override fun doWork(): Result {
        Hosts.init(applicationContext)
        runBlocking { Hosts.poll(periodic=true) }
        return Result.success()
    }
}
