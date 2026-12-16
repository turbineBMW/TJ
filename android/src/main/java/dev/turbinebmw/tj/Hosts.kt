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

data class Host(
    val name: String, val key: String, val epoch: String = "",
    val data: JSONObject = JSONObject(), val history: Map<String, JSONObject> = emptyMap(),
    val last: Long = 0L, val status: String = "Checking", val failures: Int = 0,
    val outage: Boolean = false
) {
    val projects get() = data.items("projects")
    val threads get() = projects.flatMap { it.items("threads") }
    val online get() = status == "Connected"

    fun request(body: JSONObject, pairing: Boolean=false): JSONObject {
        require(serveName(name)) {
            "Enter your full Tailscale Serve name, such as laptop.example.ts.net"
        }
        val path = if (pairing) "/v1/pair" else "/v1"
        val conn = URL("https://$name$path").openConnection() as HttpsURLConnection
        try {
            conn.instanceFollowRedirects = false
            conn.connectTimeout = 5500
            conn.readTimeout = if (body.optString("op") in listOf("prs","pr")) 45000 else 9000
            conn.requestMethod = "POST"
            if (!pairing) conn.setRequestProperty("Authorization", "Bearer $key")
            conn.setRequestProperty("Content-Type", "application/json")
            conn.doOutput = true
            val bytes = body.toString().toByteArray()
            conn.setFixedLengthStreamingMode(bytes.size)
            conn.outputStream.use { it.write(bytes) }
            when (conn.responseCode) {
                401 -> error("Device key rejected. Pair again.")
                403 -> error("Code incorrect, used or expired. Start pairing again on TJ.")
                502, 503 -> error("Tailscale reached the computer, but the TJ host is unavailable.")
                404 -> error("TJ API not found")
                200 -> Unit
                else -> error("HTTP ${conn.responseCode}")
            }
            val result = JSONObject(conn.inputStream.bufferedReader().use { it.readText() })
            if (result.has("error")) error(result.getString("error"))
            return result
        } finally { conn.disconnect() }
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

    fun save(context: Context, host: Host) {
        val doc = JSONObject().put("name",host.name).put("key",host.key).put("last",host.last)
            .put("data",host.data).put("history",JSONObject(host.history)).put("outage",host.outage)
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE,key)
        val bytes = cipher.iv + cipher.doFinal(doc.toString().toByteArray())
        val file = AtomicFile(File(context.noBackupFilesDir,host.name+".tj"))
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
        }.associateBy { it.name }
}

object Hosts {
    val all = MutableStateFlow<Map<String, Host>>(emptyMap())
    val monitoring = MutableStateFlow(false)
    private val locks = java.util.concurrent.ConcurrentHashMap<String, Mutex>()
    private fun lock(name: String) = locks.computeIfAbsent(name) { Mutex() }
    private lateinit var context: android.app.Application

    @Synchronized fun init(c: Context) {
        if (::context.isInitialized) return
        context = c.applicationContext as android.app.Application
        Alerts.init(context)
        all.value = Vault.load(context)
    }

    suspend fun remove(name: String) = withContext(Dispatchers.IO) {
        lock(name).withLock {
            AtomicFile(File(context.noBackupFilesDir,name+".tj")).delete()
            all.value[name]?.let { Alerts.clear(context,it) }
            all.update { it - name }
        }
    }

    suspend fun pair(name: String,code: String) = withContext(Dispatchers.IO) {
        require(validCode(code)) { "Enter six digits" }
        lock(name).withLock {
            val result = try {
                Host(name,"").request(JSONObject().put("code",code),pairing=true)
            } catch (e: java.io.IOException) {
                error("Cannot reach $name. Check Tailscale and the address shown in TJ.")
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
        val result = h.request(JSONObject().put("op","snapshot").put("thread",thread))
        val data = result.getJSONObject("data")
        val history = h.history.toMutableMap()
        data.optJSONObject("detail")?.let {
            history.remove(thread)
            history[thread] = it.put("epoch",result.getString("epoch"))
            while (history.size>8) history.remove(history.keys.first())
        }
        data.remove("detail")
        val next = h.copy(data=data,epoch=result.getString("epoch"),status="Connected",failures=0,
            last=System.currentTimeMillis(),history=history,outage=false)
        if (h.data.toString()!=data.toString() || h.history.keys!=history.keys ||
            h.history[thread]?.toString()!=history[thread]?.toString() || next.last-h.last>60000 ||
            h.outage || next.last/60000!=h.last/60000) Vault.save(context,next)
        all.update { it + (h.name to next) }
        Alerts.changed(context,h,next)
    }

    suspend fun poll(selected: String="", thread: String="", periodic: Boolean=false) = coroutineScope {
        all.value.keys.map { name -> launch(Dispatchers.IO) {
            val mutex = lock(name)
            if (!mutex.tryLock()) return@launch
            try {
                val h = all.value[name] ?: return@launch
                try { fetch(h,if (name==selected) thread else "") }
                catch (e: Exception) {
                    val reason = when (e) {
                        is IllegalStateException -> e.message ?: "Host error"
                        is javax.net.ssl.SSLException -> "TLS failed"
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
}
