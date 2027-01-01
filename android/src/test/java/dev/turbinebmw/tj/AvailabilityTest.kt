package dev.turbinebmw.tj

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
