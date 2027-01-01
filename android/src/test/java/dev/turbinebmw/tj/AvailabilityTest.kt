package dev.turbinebmw.tj

import org.json.JSONObject
import org.junit.Assert.*
import org.junit.Test

class AvailabilityTest {
    @Test fun fastChecksDebounceTransientLoss() {
        assertFalse(outage(false,0,false,5000))
        assertTrue(outage(false,1,false,10000))
        assertTrue(outage(true,0,false,1000))
    }

    @Test fun periodicCheckWithOldContactAlertsWithoutAnotherInterval() {
        assertTrue(outage(false,0,true,900000))
        assertFalse(outage(false,0,true,10000))
    }

    @Test fun onlyRelayAddressesAreAccepted() {
        assertTrue(relayAddress("tj.example.com/laptop"))
        assertTrue(relayAddress("tj.example.com:8443/laptop"))
        for (bad in listOf("localhost/a","tj.example.com","tj.example.com/a/b","user@tj.example.com/a","tj.example.com/","laptop.example.ts.net:8443"))
            assertFalse(bad,relayAddress(bad))
        assertEquals("laptop",shortName("tj.example.com/laptop"))
    }

    @Test fun retriesSlowDownAndStayBounded() {
        assertEquals(5000L,retryDelay(0))
        assertTrue(retryDelay(3) > retryDelay(1))
        assertEquals(300000L,retryDelay(50))
    }
}

class WatchTest {
    private val pc = "tj.example.com:8443/laptop"
    @Test fun aBellCoversOnlyItsThread() {
        val w = Watch(bells = setOf(bellKey(pc, "a")))
        assertTrue(w.live && w.thread(pc, "a") && w.computer(pc))
        assertFalse(w.thread(pc, "b"))
        assertFalse(w.computer("tj.example.com:8443/desktop"))
        assertTrue("a prompt without a thread may hold it up", w.thread(pc, ""))
        assertFalse(w.thread("tj.example.com:8443/desktop", ""))
    }
    @Test fun withoutBellsEveryThreadCounts() {
        assertTrue(Watch().thread(pc, "a") && !Watch().live)
        assertTrue(Watch(true, setOf(bellKey(pc, "a"))).thread(pc, "b"))
    }
    @Test fun onlyAnUnfoldedScreenGetsTwoPanes() {
        assertNull(listPane(475f, 751f))
        assertNull(listPane(751f, 475f))
        assertEquals(354f, listPane(932f, 704f)!!, 1f)
        assertEquals(290f, listPane(704f, 932f)!!, 0f)
    }
}

class PromptsTest {
    private fun alert(key: String) = JSONObject().put("thread", "t").put("kind", "askpass").put("key", key)
    @Test fun theRelaysWordKeepsWhatTheComputerSaid() {
        val h = Host("tj.example.com/laptop", "", prompts = listOf(JSONObject().put("id", "a").put("kind", "password")))
        val (same, known) = h.withPrompts(listOf(alert("a")))
        assertTrue(same === h && known)
        val (next, all) = h.withPrompts(listOf(alert("a"), alert("b")))
        assertFalse(all)
        assertEquals(listOf("password", ""), next.prompts.map { it.optString("kind") })
        assertTrue(next.withPrompts(emptyList()).first.prompts.isEmpty())
    }
}

class PollingTest {
    @Test fun busyConversationsPollFastAndIdleScreensSlow() {
        assertTrue(pollDelay(conversation = true, lively = true) < pollDelay(conversation = true, lively = false))
        assertTrue(pollDelay(conversation = false, lively = true) < pollDelay(conversation = false, lively = false))
    }
    @Test fun costIsShortAndHiddenWhenFree() {
        assertEquals("", costLabel(0.0))
        assertEquals("<$0.01", costLabel(0.004))
        assertEquals("$1.23", costLabel(1.234))
    }
}

class PairingLinkTest {
    private val key = "0123456789abcdef0123456789abcdef"
    @Test fun readsTheDesktopQrCode() {
        assertEquals("tj.example.com/laptop" to key, pairingLink("tj://pair?host=tj.example.com/laptop&key=$key"))
        assertEquals("tj.example.com/laptop" to key, pairingLink(" tj://pair?key=$key&host=tj.example.com/laptop "))
    }
    @Test fun rejectsOtherCodes() {
        for (bad in listOf("https://example.com", "tj://open/x/y", "tj://pair?host=evil.org&key=$key",
            "tj://pair?host=tj.example.com/laptop&key=12345", "tj://pair?host=tj.example.com/laptop", "not a link"))
            assertNull(bad, pairingLink(bad))
    }
}

class SidebarTest {
    private fun host(vararg threads: String) = Host("tj.example.com/laptop", "",
        data = JSONObject("""{"projects":[{"id":"p","pin":1,"threads":[${threads.joinToString()}]},{"id":"q","pin":0},{"id":"r","pin":null}]}"""))
    private val List<JSONObject>.ids get() = map { it.getString("id") }

    @Test fun openThreadsKeepTheComputersOrder() {
        val h = host("""{"id":"a","open":1}""", """{"id":"b","open":null}""", """{"id":"c","open":0}""",
            """{"id":"d","open":null,"event":{"kind":"question"}}""", """{"id":"e","open":null,"event":{"kind":"finished"}}""")
        assertEquals(listOf("c", "a", "d"), h.open.ids)
        assertEquals(listOf("q", "p"), h.pinned.ids)
    }
    @Test fun anOlderComputerShowsThreadsWithNews() {
        val h = host("""{"id":"a","busy":true,"event":null}""", """{"id":"b","event":null}""", """{"id":"c","event":{"kind":"finished"}}""")
        assertFalse(h.sorted)
        assertEquals(listOf("a", "c"), h.open.ids)
    }
}
