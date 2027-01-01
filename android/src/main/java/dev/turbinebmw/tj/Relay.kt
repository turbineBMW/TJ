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
import javax.net.ssl.X509ExtendedKeyManager
import kotlin.coroutines.resume
import kotlinx.coroutines.suspendCancellableCoroutine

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
    @Synchronized private fun factory(): SSLSocketFactory {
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
