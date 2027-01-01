package dev.turbinebmw.tj

import java.io.File
import javax.crypto.Cipher
import javax.crypto.Mac
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec
import org.junit.Assert.*
import org.junit.Test

class SealTest {
    private val secret = "0123456789abcdef"
    private val device = ByteArray(16) { 1 }

    /** What a computer does, written out separately. */
    private fun reply(asked: ByteArray, text: String): ByteArray {
        val mac = Mac.getInstance("HmacSHA256").apply { init(SecretKeySpec(secret.toByteArray(),"HmacSHA256")) }
        val nonce = ByteArray(12) { 9 }
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE,SecretKeySpec(mac.doFinal("tj1 reply".toByteArray()),"AES"),GCMParameterSpec(128,nonce))
        cipher.updateAAD(asked.copyOfRange(17,29))
        return nonce+cipher.doFinal(text.toByteArray())
    }

    @Test fun requestsMatchWhatTheComputerOpens() {
        // The same fixed message as in src/relay.rs.
        val fixture = File("../tests/fixtures/sealed-request.hex").readText().trim()
        val request = Seal.request(device,secret,"{\"op\":\"snapshot\"}".toByteArray(),ByteArray(12) { 7 })
        assertEquals(fixture,request.drop(29).joinToString("") { "%02x".format(it) })
        assertEquals(1,request[0].toInt())
        assertArrayEquals(device,request.copyOfRange(1,17))
    }

    @Test fun onlyTheReplyToThisRequestOpens() {
        val asked = Seal.request(device,secret,ByteArray(0))
        val sealed = reply(asked,"yes")
        assertEquals("yes",String(Seal.reply(asked,secret,sealed)))
        assertThrows(IllegalStateException::class.java) { Seal.reply(Seal.request(device,secret,ByteArray(0)),secret,sealed) }
        assertThrows(IllegalStateException::class.java) { Seal.reply(asked,"other",sealed) }
        sealed[sealed.size-1] = (sealed.last()+1).toByte()
        assertThrows(IllegalStateException::class.java) { Seal.reply(asked,secret,sealed) }
    }
}
