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
