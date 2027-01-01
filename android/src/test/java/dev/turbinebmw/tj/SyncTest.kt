package dev.turbinebmw.tj

import java.io.ByteArrayOutputStream
import java.util.zip.DeflaterOutputStream
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test

class SyncTest {
    private fun row(text: String) = """{"role":"Agent","text":"$text"}"""
    private val first = Host("tj.example.com/laptop","k").let { it.merged(it,"t","e",JSONObject("""{"seq":5,"tag":"P1","detail_tag":"D1","askpass_tag":"A1",
        "projects":[{"id":"p","threads":[]},{"id":"q","threads":[]}],"askpass":[{"id":"x","kind":"confirm"}],
        "detail":{"rows":[${row("a")},${row("b")}],"models":[{"value":"m"}],"cost":1}}"""),1000) }

    @Test fun aFullSnapshotIsTakenAsItIs() {
        assertEquals(listOf("p","q"),first.projects.map { it.getString("id") })
        assertTrue(first.online && first.live)
        assertEquals(listOf("x"),first.prompts.map { it.getString("id") })
        val have = first.have("t")
        assertEquals(listOf("P1","D1","A1"),listOf("have","have_detail","have_askpass").map { have.getString(it) })
        assertFalse(first.have("other").has("have_detail"))
    }

    @Test fun changesAreAppliedToWhatTheRequestHad() {
        val next = first.merged(first,"t","e",JSONObject("""{"seq":6,"tag":"P2","detail_tag":"D2","askpass_tag":"A1","askpass_same":true,
            "projects_delta":[1,{"id":"r","threads":[]}],"detail_delta":{"rows":[1,${row("c")}],"cost":2}}"""),2000)
        assertEquals(listOf("q","r"),next.projects.map { it.getString("id") })
        val detail = next.history.getValue("t")
        assertEquals(listOf("b","c"),detail.items("rows").map { it.getString("text") })
        assertEquals("m",detail.items("models").single().getString("value"))
        assertEquals("D2",detail.getString("tag"))
        assertSame(first.prompts,next.prompts)
    }

    @Test fun anOlderReplyThatArrivesLateChangesNothing() {
        val late = JSONObject("""{"seq":4,"tag":"P0","projects":[],"detail_tag":"D0","askpass":[]}""")
        assertSame(first,first.merged(first,"","e",late,2000))
        // After a restart the count starts over.
        assertEquals(0,first.merged(first,"","new",late,2000).projects.size)
    }

    @Test fun promptsFromTheRelayAreAskedForAgain() {
        val (next,known) = first.withPrompts(listOf(JSONObject("""{"kind":"askpass","key":"y","thread":""}""")))
        assertFalse(known)
        assertEquals("",next.have("").getString("have_askpass"))
    }

    @Test fun anOlderComputerStillWorks() {
        val old = JSONObject("""{"tag":"P1","projects":[{"id":"p","threads":[]}],"detail_tag":"D","detail":null,"askpass":[],"windowed":true}""")
        val h = Host("tj.example.com/laptop","k").let { it.merged(it,"","e",old,1000) }
        assertTrue(h.online && !h.live)
        val same = JSONObject("""{"tag":"P1","same":true,"detail_same":true,"askpass":[]}""")
        assertSame("nothing to draw again",h,h.merged(h,"","e",same,2000))
    }

    @Test fun repliesAreUnpackedWithinALimit() {
        fun packed(text: String) = ByteArrayOutputStream().apply {
            write(1)
            DeflaterOutputStream(this).use { it.write(text.toByteArray()) }
        }.toByteArray()
        assertEquals("""{"a":1}""",Seal.unpack("""{"a":1}""".toByteArray()))
        val text = JSONObject().put("rows",JSONArray(List(5000) { "wörd" })).toString()
        assertEquals(text,Seal.unpack(packed(text)))
        assertThrows(IllegalStateException::class.java) { Seal.unpack(packed(text),1000) }
        assertThrows(IllegalStateException::class.java) { Seal.unpack(packed(text).copyOf(20)) }
        assertThrows(IllegalStateException::class.java) { Seal.unpack(byteArrayOf(1,2,3,4)) }
    }

    @Test fun onlyWhatIsSlowIsShownAsLoading() {
        assertEquals(Lag.None,lag(399,false))
        assertEquals(Lag.Bar,lag(400,false))
        assertEquals(Lag.None,lag(2999,true))
        assertEquals(Lag.Late,lag(3000,true))
        assertEquals("Waiting for laptop… 5 s",lateText("laptop",5400))
        assertEquals("Waiting for the computer… 3 s",lateText("",3000))
    }
}
