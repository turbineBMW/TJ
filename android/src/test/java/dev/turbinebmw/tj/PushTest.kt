package dev.turbinebmw.tj

import org.junit.Assert.*
import org.junit.Test

class PushTest {
    private val names = listOf("r.example.com/b","r.example.com/a","other.example.com:8443/c")

    @Test fun asksEachRelayOnlyForItsOwnComputers() {
        assertEquals(mapOf("a" to null,"b" to null),wish(Watch(everything=true),names,"r.example.com"))
        assertEquals(mapOf("c" to null),wish(Watch(everything=true),names,"other.example.com:8443"))
    }

    @Test fun asksOnlyForThreadsWithABell() {
        val watch = Watch(bells=setOf(bellKey(names[0],"2"),bellKey(names[0],"1"),bellKey(names[2],"3")))
        assertEquals(mapOf("b" to listOf("1","2")),wish(watch,names,"r.example.com"))
        assertEquals(mapOf("c" to listOf("3")),wish(watch,names,"other.example.com:8443"))
    }

    @Test fun asksForNothingWithoutAlerts() = assertTrue(wish(Watch(),names,"r.example.com").isEmpty())
}
