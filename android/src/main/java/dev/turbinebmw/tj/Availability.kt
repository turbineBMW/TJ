package dev.turbinebmw.tj

/** A computer's address on the relay: the relay's host name and the computer's name. */
fun relayAddress(name: String) =
    name.matches(Regex("[a-z0-9-]+([.][a-z0-9-]+)+(:[0-9]{1,5})?/[a-z0-9-]{1,63}"))

/** The computer's own name, from its address. */
fun shortName(name: String) = name.substringAfterLast('/')

fun outage(previous: Boolean, failures: Int, periodic: Boolean, elapsed: Long) =
    previous || failures >= 1 || (periodic && elapsed > 120000)

/**
 * What this phone is told about: every thread, or those whose bell is on ([bells] holds
 * [bellKey]s). With neither, nothing is followed live and the periodic check covers every thread.
 */
data class Watch(val everything: Boolean = false, val bells: Set<String> = emptySet()) {
    val live get() = everything || bells.isNotEmpty()
    fun computer(name: String) = !live || everything || bells.any { it.substringBeforeLast(':') == name }
    /** No thread stands for a prompt nobody could be found for, which may hold up any of them. */
    fun thread(name: String, id: String) = if (id.isEmpty()) computer(name) else !live || everything || bellKey(name, id) in bells
}

fun bellKey(name: String, thread: String) = "$name:$thread"

/** The list's share of an unfolded screen, in dp; null on a screen too small for two panes. */
fun listPane(width: Float, height: Float) = if (width < 600 || height < 480) null else (width * 0.38f).coerceIn(290f, 400f)

/** Event kinds that wait on the user, as opposed to a turn that finished or stopped. */
val waiting = setOf("question", "approval", "plan", "input")

/**
 * How long the app waits between polls. A running turn or an open request polls quickly; an
 * idle screen slows down, since nothing changes there until something starts on the computer.
 */
fun pollDelay(conversation: Boolean, lively: Boolean) = when {
    conversation && lively -> 2000L
    conversation -> 6000L
    lively -> 5000L
    else -> 12000L
}

/**
 * Something the user is waiting for. [quiet] is a refresh in the background, which is only worth
 * a mention once it's late. A request that waits for news isn't one of these.
 */
data class Load(val since: Long, val quiet: Boolean = false)

/** What a screen shows about a [Load]: nothing while it's quick, a thin bar, then how long it has been. */
enum class Lag { None, Bar, Late }

fun lag(elapsed: Long, quiet: Boolean) = when {
    elapsed >= 3000 -> Lag.Late
    elapsed >= 400 && !quiet -> Lag.Bar
    else -> Lag.None
}

fun lateText(name: String, elapsed: Long) = "Waiting for ${name.ifEmpty { "the computer" }}… ${elapsed/1000} s"

/** How long live monitoring waits before it connects to the relay again. */
fun retryDelay(failures: Int) = (5000L shl failures.coerceIn(0,6)).coerceAtMost(300000L)

/** "Claude 5.5 · High · $0.123" style details under a thread title. */
fun costLabel(cost: Double) = if (cost <= 0.0) "" else if (cost < 0.01) "<$0.01" else "$%.2f".format(cost)

/**
 * Reads the link in TJ's pairing QR code, tj://pair?host=RELAY/COMPUTER&key=SECRET, into the
 * address and the secret. Anything else gives null.
 */
fun pairingLink(text: String): Pair<String, String>? {
    val uri = runCatching { java.net.URI(text.trim()) }.getOrNull() ?: return null
    if (uri.scheme != "tj" || uri.host != "pair") return null
    val query = uri.rawQuery.orEmpty().split('&').mapNotNull {
        val (k, v) = it.split('=', limit = 2).takeIf { p -> p.size == 2 } ?: return@mapNotNull null
        k to java.net.URLDecoder.decode(v, "UTF-8")
    }.toMap()
    val host = query["host"].orEmpty()
    val key = query["key"].orEmpty()
    return if (relayAddress(host) && key.matches(Regex("[a-f0-9]{32}"))) host to key else null
}
