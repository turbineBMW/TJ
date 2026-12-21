package dev.turbinebmw.tj

import org.junit.Assert.*
import org.junit.Test

class AvailabilityTest {
    @Test fun pairingInput() {
        assertTrue(validCode("012345"))
        assertFalse(validCode("12345"))
        assertFalse(validCode("12345x"))
        assertEquals("host.example.ts.net:8443",pairingAddress(" HTTPS://Host.example.ts.net:8443/ "))
    }
    @Test fun fastChecksDebounceTransientLoss() {
        assertFalse(outage(false,0,false,5000))
        assertTrue(outage(false,1,false,10000))
        assertTrue(outage(true,0,false,1000))
    }

    @Test fun periodicCheckWithOldContactAlertsWithoutAnotherInterval() {
        assertTrue(outage(false,0,true,900000))
        assertFalse(outage(false,0,true,10000))
    }

    @Test fun onlyServeNamesAreAccepted() {
        assertTrue(serveName("laptop.example.ts.net:8443"))
        for (bad in listOf("localhost","example.ts.net.evil.org","evil.org/path?x=a.b.ts.net","user@a.b.ts.net"))
            assertFalse(serveName(bad))
    }
}

class PollingTest {
    @Test fun busyConversationsPollFastAndIdleScreensSlow() {
        assertTrue(pollDelay(conversation = true, lively = true) < pollDelay(conversation = true, lively = false))
        assertTrue(pollDelay(conversation = false, lively = true) < pollDelay(conversation = false, lively = false))
        assertTrue(monitorDelay(true) < monitorDelay(false))
    }
    @Test fun costIsShortAndHiddenWhenFree() {
        assertEquals("", costLabel(0.0))
        assertEquals("<$0.01", costLabel(0.004))
        assertEquals("$1.23", costLabel(1.234))
    }
}

class PairingLinkTest {
    @Test fun readsTheDesktopQrCode() {
        assertEquals("laptop.example.ts.net:8443" to "012345", pairingLink("tj://pair?host=laptop.example.ts.net:8443&code=012345"))
        assertEquals("laptop.example.ts.net:8443" to "012345", pairingLink(" tj://pair?code=012345&host=Laptop.Example.ts.net:8443 "))
    }
    @Test fun rejectsOtherCodes() {
        for (bad in listOf("https://example.com", "tj://open/x/y", "tj://pair?host=evil.org&code=012345",
            "tj://pair?host=laptop.example.ts.net:8443&code=12345", "tj://pair?host=laptop.example.ts.net:8443", "not a link"))
            assertNull(bad, pairingLink(bad))
    }
}
