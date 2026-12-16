package dev.turbinebmw.tj

fun serveName(name: String) =
    name.matches(Regex("[a-z0-9-]+[.][a-z0-9-]+[.]ts[.]net(:[0-9]{1,5})?"))

fun outage(previous: Boolean, failures: Int, periodic: Boolean, elapsed: Long) =
    previous || failures >= 1 || (periodic && elapsed > 120000)

fun pairingAddress(input: String) = input.trim().lowercase().removePrefix("https://").trimEnd('/')
fun validCode(input: String) = input.matches(Regex("[0-9]{6}"))
