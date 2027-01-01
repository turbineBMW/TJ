package dev.turbinebmw.tj

import android.app.Activity
import android.content.Context
import android.security.KeyChain
import java.net.Socket
import java.net.URL
import java.security.Principal
import java.security.PrivateKey
import java.security.SecureRandom
import java.security.cert.X509Certificate
import javax.crypto.AEADBadTagException
import javax.crypto.Cipher
import javax.crypto.Mac
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec
import javax.net.ssl.HttpsURLConnection
import javax.net.ssl.SSLContext
import javax.net.ssl.SSLEngine
import javax.net.ssl.SSLSocketFactory
import javax.net.ssl.TrustManagerFactory
import javax.net.ssl.X509ExtendedKeyManager
import javax.net.ssl.X509TrustManager
import kotlin.coroutines.resume
import kotlin.coroutines.resumeWithException
import kotlinx.coroutines.suspendCancellableCoroutine
import okhttp3.Call
import okhttp3.Callback
import okhttp3.ConnectionPool
import okhttp3.MediaType
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody
import okhttp3.Response
import okio.BufferedSink
import java.io.ByteArrayOutputStream
import java.io.IOException
import java.util.concurrent.TimeUnit
import java.util.zip.DataFormatException
import java.util.zip.Inflater

/**
 * Messages sealed between this phone and a computer, which the relay passes on without being
 * able to read them. The same scheme as src/relay.rs in TJ: AES-256-GCM, with one key per
 * direction made from the secret the two share.
 */
object Seal {
    private const val NONCE = 12
    /** The device ID in a request to pair, before this phone has one. */
    val pairing = ByteArray(16)

    private fun cipher(mode: Int, secret: String, side: String, nonce: ByteArray, bound: ByteArray): Cipher {
        val mac = Mac.getInstance("HmacSHA256").apply { init(SecretKeySpec(secret.toByteArray(),"HmacSHA256")) }
        val key = SecretKeySpec(mac.doFinal("tj1 $side".toByteArray()),"AES")
        return Cipher.getInstance("AES/GCM/NoPadding").apply { init(mode,key,GCMParameterSpec(128,nonce)); updateAAD(bound) }
    }

    /** A version byte, the device's ID, a fresh nonce and the sealed [text]. */
    fun request(device: ByteArray, secret: String, text: ByteArray,
                nonce: ByteArray = ByteArray(NONCE).also { SecureRandom().nextBytes(it) }): ByteArray =
        byteArrayOf(1)+device+nonce+cipher(Cipher.ENCRYPT_MODE,secret,"request",nonce,device).doFinal(text)

    /** Opens the reply to [request]. Another request's reply, or a changed one, fails. */
    fun reply(request: ByteArray, secret: String, sealed: ByteArray): ByteArray {
        check(sealed.size > NONCE) { "Invalid reply from the computer" }
        val asked = request.copyOfRange(17,17+NONCE)
        return try {
            cipher(Cipher.DECRYPT_MODE,secret,"reply",sealed.copyOf(NONCE),asked).doFinal(sealed,NONCE,sealed.size-NONCE)
        } catch (e: AEADBadTagException) { error("The reply didn't come from the paired computer") }
    }

    /** No reply is anywhere near this; more would be a broken or hostile one. */
    private const val LARGEST = 64 shl 20

    /** The text in an opened reply. A 1 in front means that zlib data follows; JSON never starts with one. */
    fun unpack(opened: ByteArray, largest: Int = LARGEST): String {
        if (opened.firstOrNull() != 1.toByte()) return String(opened)
        val zlib = Inflater().apply { setInput(opened,1,opened.size-1) }
        try {
            val out = ByteArrayOutputStream(opened.size*4)
            val buffer = ByteArray(32768)
            while (!zlib.finished()) {
                val n = zlib.inflate(buffer)
                check(n>0 || zlib.finished()) { "The reply is incomplete" }
                out.write(buffer,0,n)
                check(out.size()<=largest) { "The reply is too large" }
            }
            return out.toString("UTF-8")
        } catch (e: DataFormatException) { error("The reply is damaged") }
        finally { zlib.end() }
    }

    fun id(hex: String) = ByteArray(hex.length/2) { hex.substring(it*2,it*2+2).toInt(16).toByte() }
}

/** This phone's client certificate, which the relay's proxy asks for. It stays in Android's own store. */
object Certificate {
    private lateinit var context: Context
    private val prefs by lazy { context.getSharedPreferences("tj",Context.MODE_PRIVATE) }
    @Volatile private var made: Pair<String,SSLSocketFactory>? = null

    fun init(c: Context) { context = c }

    val alias get() = prefs.getString("certificate",null)

    /** Android's own picker. False if the user chose none. */
    suspend fun choose(activity: Activity, host: String?): Boolean {
        val picked = suspendCancellableCoroutine<String?> { next ->
            KeyChain.choosePrivateKeyAlias(activity,{ next.resume(it) },null,null,host,-1,alias)
        } ?: return false
        prefs.edit().putString("certificate",picked).apply()
        made = null
        return true
    }

    /** One factory per certificate: connections are only reused between requests that share it. */
    @Synchronized internal fun factory(): SSLSocketFactory {
        val name = checkNotNull(alias) { "Choose this phone's certificate first" }
        made?.let { if (it.first==name) return it.second }
        // Null once the certificate was removed from the phone, or access to it was taken back.
        val key = runCatching { KeyChain.getPrivateKey(context,name) }.getOrNull()
        val chain = runCatching { KeyChain.getCertificateChain(context,name) }.getOrNull()
        check(key!=null && chain!=null) { "This phone's certificate is gone. Choose it again." }
        val tls = SSLContext.getInstance("TLS").apply { init(arrayOf(Keys(name,key,chain)),null,null) }
        return tls.socketFactory.also { made = name to it }
    }

    fun open(url: String) = (URL(url).openConnection() as HttpsURLConnection).apply {
        sslSocketFactory = factory()
        instanceFollowRedirects = false
    }

    /** A plain request to a relay, for what it knows itself: the status and the reply. */
    fun call(method: String,url: String,body: String? = null): Pair<Int,String> {
        val conn = open(url)
        try {
            conn.requestMethod = method
            conn.connectTimeout = 9000
            conn.readTimeout = 9000
            if (body!=null) {
                conn.doOutput = true
                conn.setRequestProperty("Content-Type","application/json")
                conn.outputStream.use { it.write(body.toByteArray()) }
            }
            val code = conn.responseCode
            return code to if (code==200) conn.inputStream.use { String(it.readBytes()) } else ""
        } finally { conn.disconnect() }
    }

    private class Keys(val name: String,val key: PrivateKey,val chain: Array<X509Certificate>): X509ExtendedKeyManager() {
        override fun chooseClientAlias(types: Array<String>?,issuers: Array<Principal>?,socket: Socket?) = name
        override fun chooseEngineClientAlias(types: Array<String>?,issuers: Array<Principal>?,engine: SSLEngine?) = name
        override fun getCertificateChain(alias: String?) = chain
        override fun getPrivateKey(alias: String?) = key
        override fun getClientAliases(type: String?,issuers: Array<Principal>?) = arrayOf(name)
        override fun getServerAliases(type: String?,issuers: Array<Principal>?) = null
        override fun chooseServerAlias(type: String?,issuers: Array<Principal>?,socket: Socket?) = null
    }
}

/**
 * The app's requests to relays. They all share one HTTP/2 connection per relay: setting one up
 * takes several round trips and a signature by this phone's key, and a request that waits for
 * news keeps it warm for whatever the user does next. [Monitor] has its own, which it lets sleep.
 */
object Link {
    private val binary: MediaType = "application/octet-stream".toMediaType()
    /** Where connections get their certificate and trust; tests against a local relay have their own. */
    internal var tls: () -> SSLSocketFactory = { Certificate.factory() }
    internal var trust: () -> X509TrustManager = {
        TrustManagerFactory.getInstance(TrustManagerFactory.getDefaultAlgorithm()).apply { init(null as java.security.KeyStore?) }
            .trustManagers.filterIsInstance<X509TrustManager>().first()
    }
    private var made: Pair<SSLSocketFactory,OkHttpClient>? = null

    @Synchronized private fun client(): OkHttpClient {
        val tls = tls()
        made?.let { if (it.first===tls) return it.second }
        val client = OkHttpClient.Builder().sslSocketFactory(tls,trust()).followRedirects(false)
            .connectTimeout(9,TimeUnit.SECONDS).writeTimeout(20,TimeUnit.SECONDS)
            // Notices a connection that died without a word, such as when a tunnel cuts it off.
            .pingInterval(10,TimeUnit.SECONDS).build()
        // Every computer on a relay counts as the same host, each with a request that waits.
        client.dispatcher.maxRequestsPerHost = 48
        made = tls to client
        return client
    }

    /**
     * The network changed, so open connections lead nowhere: the next request makes its own.
     * With [end], requests that wait for news end; a command under way is left to succeed or fail.
     */
    fun moved(end: Boolean = true) {
        val old = synchronized(this) {
            val old = made ?: return
            made = old.first to old.second.newBuilder().connectionPool(ConnectionPool()).build()
            old.second
        }
        if (end) old.dispatcher.runningCalls().filter { it.request().tag(Patient::class.java)!=null }.forEach { it.cancel() }
    }

    /** Closes idle connections, whose pings would keep a phone in the background awake. */
    fun rest() { synchronized(this) { made?.second }?.connectionPool?.evictAll() }

    private object Patient

    /** Posts [body], giving the status and the reply. Canceling the coroutine ends the request. */
    suspend fun post(url: String, body: ByteArray, timeout: Int, waits: Boolean): Pair<Int,ByteArray> {
        val once = object: RequestBody() {
            override fun contentType() = binary
            override fun contentLength() = body.size.toLong()
            override fun writeTo(sink: BufferedSink) { sink.write(body) }
            // Once sent, a command may have been carried out, so it's never sent again by itself.
            override fun isOneShot() = !waits
        }
        val request = Request.Builder().url(url).post(once).apply { if (waits) tag(Patient::class.java,Patient) }.build()
        val call = client().newBuilder().readTimeout(timeout.toLong(),TimeUnit.MILLISECONDS).build().newCall(request)
        return suspendCancellableCoroutine { next ->
            next.invokeOnCancellation { call.cancel() }
            call.enqueue(object: Callback {
                override fun onFailure(call: Call, e: IOException) { next.resumeWithException(e) }
                override fun onResponse(call: Call, response: Response) {
                    val reply = try { response.use { it.code to it.body.bytes() } }
                    catch (e: IOException) { next.resumeWithException(e); return }
                    next.resume(reply)
                }
            })
        }
    }
}
