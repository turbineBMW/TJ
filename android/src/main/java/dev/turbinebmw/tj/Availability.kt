package dev.turbinebmw.tj

fun serveName(name: String) =
    name.matches(Regex("[a-z0-9-]+[.][a-z0-9-]+[.]ts[.]net(:[0-9]{1,5})?"))

fun outage(previous: Boolean, failures: Int, periodic: Boolean, elapsed: Long) =
    previous || failures >= 1 || (periodic && elapsed > 120000)

fun pairingAddress(input: String) = input.trim().lowercase().removePrefix("https://").trimEnd('/')
fun validCode(input: String) = input.matches(Regex("[0-9]{6}"))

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

/** Live monitoring checks every 10 seconds while something runs and every 30 seconds otherwise. */
fun monitorDelay(lively: Boolean) = if (lively) 10000L else 30000L

/** "Claude 5.5 · High · $0.123" style details under a thread title. */
fun costLabel(cost: Double) = if (cost <= 0.0) "" else if (cost < 0.01) "<$0.01" else "$%.2f".format(cost)

/**
 * Reads the link in TJ's pairing QR code, tj://pair?host=NAME&code=DIGITS, into the address and
 * code. Anything else, including a host that isn't a Tailscale Serve name, gives null.
 */
fun pairingLink(text: String): Pair<String, String>? {
    val uri = runCatching { java.net.URI(text.trim()) }.getOrNull() ?: return null
    if (uri.scheme != "tj" || uri.host != "pair") return null
    val query = uri.rawQuery.orEmpty().split('&').mapNotNull {
        val (k, v) = it.split('=', limit = 2).takeIf { p -> p.size == 2 } ?: return@mapNotNull null
        k to java.net.URLDecoder.decode(v, "UTF-8")
    }.toMap()
    val host = pairingAddress(query["host"].orEmpty())
    val code = query["code"].orEmpty()
    return if (serveName(host) && validCode(code)) host to code else null
}
