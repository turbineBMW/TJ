package dev.turbinebmw.tj

import androidx.compose.foundation.Canvas
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import kotlin.math.round

/**
 * What a thread is up to, and how Clawd, Claude's pixel crab, acts it out. The frames are the
 * desktop's (src/clawd.rs, where a test compares them): 16 by 16 characters, one per pixel. `o` is
 * Clawd, `x` its eyes, `l` the laptop and other props, `a` the state's color.
 */
enum class Pose(vararg frames: String) {
    /** Nothing going on and nothing new. */
    Idle(
        """
        ................
        ................
        ................
        ................
        ..oooooooooooo..
        ..oooooooooooo..
        ..ooxooooooxoo..
        ooooxooooooxoooo
        oooooooooooooooo
        ..oooooooooooo..
        ..oooooooooooo..
        ...o.o....o.o...
        ...o.o....o.o...
        ................
        ................
        ................
        """,
    ),
    /** At its laptop. */
    Working(
        """
        ................
        ..oooooooooooo..
        ..oooooooooooo..
        ..oooooooooooo..
        ..ooxooooooxoo..
        ..ooxooooooxoo..
        oooooooooooooo..
        oooooooooooooo..
        ...llllllllll...
        ...llllllllllooo
        ...lllloollllooo
        ...llllllllll...
        ...llllllllll...
        .llllllllllllll.
        ................
        ................
        """,
        """
        ................
        ..oooooooooooo..
        ..oooooooooooo..
        ..oooooooooooo..
        ..ooxooooooxoo..
        ..ooxooooooxoo..
        ..oooooooooooooo
        ..oooooooooooooo
        ...llllllllll...
        ooollllllllll...
        ooolllloollll...
        ...llllllllll...
        ...llllllllll...
        .llllllllllllll.
        ................
        ................
        """,
    ),
    /** The turn is over, but a shell or subagent it started is still going. */
    Background(
        """
        ................
        ................
        ................
        .....ooooooooooo
        lll..ooooooooooo
        .....oooooxoooxo
        .....oooooxoooxo
        .ll.oooooooooooo
        ....oooooooooooo
        lll..ooooooooooo
        .....ooooooooooo
        .....oo......oo.
        ....oo........oo
        ................
        ................
        ................
        """,
        """
        ................
        ................
        ................
        ................
        .....ooooooooooo
        .ll..ooooooooooo
        .....oooooxoooxo
        .....oooooxoooxo
        lll.oooooooooooo
        ....oooooooooooo
        .ll..ooooooooooo
        .....ooooooooooo
        .......oo..oo...
        .......oo..oo...
        ................
        ................
        """,
    ),
    /** It waits for the user. */
    Asking(
        """
        ..........aaaa..
        .........aa..aa.
        ............aa..
        ...........aa...
        ................
        oo.........aa...
        oo..............
        oooooooooooooo..
        ..oooooooooooo..
        ..ooxooooooxoo..
        ..ooxooooooxoooo
        ..oooooooooooooo
        ..oooooooooooo..
        ..oooooooooooo..
        ...o.o....o.o...
        ...o.o....o.o...
        """,
    ),
    /** Finished, and not looked at yet. */
    Done(
        """
        ...........aa...
        ..........aa....
        ....aa...aa.....
        .....aa.aa......
        ......aaa.......
        oo............oo
        oo............oo
        oooooooooooooooo
        ..oooooooooooo..
        ..ooxooooooxoo..
        ..oxoxooooxoxo..
        ..oooooooooooo..
        ..oooooooooooo..
        ..oooooooooooo..
        ...o.o....o.o...
        ...o.o....o.o...
        """,
    ),
    /** Ended on a problem. */
    Stopped(
        """
        .......aa.......
        .......aa.......
        .......aa.......
        ................
        .......aa.......
        ................
        ..oooooooooooo..
        ..oooooooooooo..
        ..oxoxooooxoxo..
        ..ooxooooooxoo..
        ..oxoxooooxoxo..
        ..oooooooooooo..
        oooooooooooooooo
        oooooooooooooooo
        ...o.o....o.o...
        ................
        """,
    );

    val frames = frames.map { it.trimIndent().trim().lines() }

    /** Only while something is going on. */
    val moves get() = frames.size > 1
}

/** One frame of Clawd, with its `?`, `✓` or `!` in [accent]. */
@Composable
fun Clawd(pose: Pose, step: Long, accent: Color, modifier: Modifier = Modifier) {
    val frame = pose.frames[(step % pose.frames.size).toInt()]
    Canvas(modifier) {
        val pixel = size.minDimension / 16
        frame.forEachIndexed { y, row ->
            var x = 0
            while (x < row.length) {
                val start = x
                while (x < row.length && row[x] == row[start]) x++
                val color = when (row[start]) {
                    'o' -> Color(0xFFD97757)
                    'x' -> Color(0xFF1F1E1D)
                    'l' -> Color(0xFF8B93A1)
                    'a' -> accent
                    else -> continue
                }
                // Edges on whole pixels, so runs and rows meet without a seam.
                val left = round(start * pixel)
                val top = round(y * pixel)
                drawRect(color, Offset(left, top), Size(round(x * pixel) - left, round((y + 1) * pixel) - top))
            }
        }
    }
}
