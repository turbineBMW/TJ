package dev.turbinebmw.tj

import java.io.ByteArrayInputStream
import java.io.File
import java.security.KeyFactory
import java.security.KeyStore
import java.security.cert.CertificateFactory
import java.security.spec.PKCS8EncodedKeySpec
import java.util.Base64
import java.util.UUID
import javax.net.ssl.KeyManagerFactory
import javax.net.ssl.SSLContext
import javax.net.ssl.TrustManagerFactory
import javax.net.ssl.X509TrustManager
import kotlin.system.measureTimeMillis
import kotlinx.coroutines.async
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.runBlocking
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Assume.assumeTrue
import org.junit.Before
import org.junit.Test

/** Against a real TJ and relay, which scripts/test-mobile starts. Skipped otherwise. */
class LiveTest {
    private val address = System.getenv("TJ_LIVE").orEmpty()
    private val key = System.getenv("TJ_LIVE_KEY").orEmpty()
    private val thread = System.getenv("TJ_LIVE_THREAD").orEmpty()

    @Before fun connect() {
        assumeTrue(address.isNotEmpty())
        val dir = File(System.getenv("TJ_LIVE_CERTS").orEmpty())
        fun pem(name: String) = Base64.getMimeDecoder().decode(File(dir,name).readText().lines().filter { !it.startsWith("-----") }.joinToString(""))
        fun cert(name: String) = CertificateFactory.getInstance("X.509").generateCertificate(ByteArrayInputStream(pem(name)))
        fun store() = KeyStore.getInstance("PKCS12").apply { load(null,null) }
        val trust = TrustManagerFactory.getInstance(TrustManagerFactory.getDefaultAlgorithm())
            .apply { init(store().apply { setCertificateEntry("ca",cert("ca.pem")) }) }.trustManagers
        val mine = KeyFactory.getInstance("EC").generatePrivate(PKCS8EncodedKeySpec(pem("laptop.key")))
        val keys = KeyManagerFactory.getInstance(KeyManagerFactory.getDefaultAlgorithm())
            .apply { init(store().apply { setKeyEntry("me",mine,CharArray(0),arrayOf(cert("laptop.pem"))) },CharArray(0)) }.keyManagers
        val tls = SSLContext.getInstance("TLS").apply { init(keys,trust,null) }.socketFactory
        Link.tls = { tls }
        Link.trust = { trust.filterIsInstance<X509TrustManager>().first() }
    }

    private suspend fun Host.look(wait: Long = 0): Host {
        val reply = request(have(thread).put("op","snapshot").put("thread",thread).apply { if (wait>0) put("wait",wait) })
        return merged(this,thread,reply.getString("epoch"),reply.getJSONObject("data"),System.currentTimeMillis())
    }

    private suspend fun Host.command(op: String, text: String): Host {
        val reply = request(JSONObject().put("op",op).put("text",text).put("thread",thread).put("epoch",epoch)
            .put("id",UUID.randomUUID().toString()).put("snap",have(thread)))
        return merged(this,thread,reply.getString("epoch"),reply.getJSONObject("data").getJSONObject("snap"),System.currentTimeMillis())
    }

    private fun Host.title() = threads.first { it.getString("id")==thread }.getString("title")
    /** With the names in order, since two equal objects can hold them differently. */
    private fun plain(v: Any?): Any? = when (v) {
        is JSONObject -> v.keys().asSequence().sorted().associateWith { plain(v.get(it)) }
        is JSONArray -> List(v.length()) { plain(v.get(it)) }
        else -> v.toString()
    }
    private fun same(a: Host, b: Host) {
        assertEquals(plain(a.data),plain(b.data))
        assertEquals(plain(a.history.getValue(thread)),plain(b.history.getValue(thread)))
    }

    @Test fun changesArriveWhileARequestWaits() = runBlocking(Dispatchers.IO) {
        val empty = Host(address,key)
        val start = empty.look()
        assertTrue(start.live && start.history.getValue(thread).items("rows").isNotEmpty())
        // Nothing new: it waits out its time.
        assertTrue(measureTimeMillis { assertSame(start.data,start.look(1000).data) } >= 950)
        val waiting = async { start.look(8000) }
        delay(500)
        var after: Host
        val command = measureTimeMillis { after = start.command("rename","From the app") }
        assertTrue("a command doesn't wait for the other request: $command ms",command<1000)
        assertEquals("From the app",after.title())
        val arrived = measureTimeMillis { assertEquals("From the app",waiting.await().title()) }
        assertTrue("$arrived ms",arrived<1000)
        // Put together from changes, it's what a phone that has nothing gets.
        same(empty.look(),after)
    }

    @Test fun anotherNetworkEndsOnlyRequestsThatWait() = runBlocking(Dispatchers.IO) {
        val start = Host(address,key).look()
        val waiting = async { runCatching { start.look(8000) } }
        delay(500)
        val took = measureTimeMillis { Link.moved(); assertTrue(waiting.await().isFailure) }
        assertTrue("$took ms",took<1000)
        assertTrue(start.look().online)
    }
}
