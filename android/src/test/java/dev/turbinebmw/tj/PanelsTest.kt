package dev.turbinebmw.tj

import org.junit.Assert.*
import org.junit.Test

class PanelsTest {
    private val patch = """
        diff --git a/src/a.rs b/src/a.rs
        index 1111111..2222222 100644
        --- a/src/a.rs
        +++ b/src/a.rs
        @@ -10,4 +10,5 @@ fn main() {
         keep
        -old
        +new one
        +new two
         tail
        \ No newline at end of file
        @@ -40 +41 @@
        --- removed dashes
        +++ added pluses
    """.trimIndent() + "\n"

    @Test fun linesAreNumberedFromHunkHeaders() {
        val lines = diffLines(patch)
        assertEquals(DiffLine("diff --git a/src/a.rs b/src/a.rs", null, null), lines[0])
        // The file headers before the first hunk aren't removals or additions.
        assertNull(lines[2].target)
        assertNull(lines[3].target)
        assertTrue(lines[4].hunk)
        assertEquals(DiffLine(" keep", 10, 10), lines[5])
        assertEquals(DiffLine("-old", 11, null), lines[6])
        assertEquals(DiffLine("+new one", null, 11), lines[7])
        assertEquals(DiffLine("+new two", null, 12), lines[8])
        assertEquals(DiffLine(" tail", 12, 13), lines[9])
        assertNull(lines[10].target)
        // A hunk header without counts, and content that looks like file headers inside a hunk.
        assertEquals(DiffLine("--- removed dashes", 40, null), lines[12])
        assertEquals(DiffLine("+++ added pluses", null, 41), lines[13])
        assertEquals(14, lines.size)
    }

    @Test fun commentsGoOnTheOldSideOnlyForRemovedLines() {
        val lines = diffLines(patch)
        assertEquals("RIGHT" to 10, lines[5].target)
        assertEquals("LEFT" to 11, lines[6].target)
        assertEquals("RIGHT" to 12, lines[8].target)
        assertNull(lines[4].target)
    }

    @Test fun durationsReadLikeGitHub() {
        assertEquals("45s", durationText(45_000))
        assertEquals("3m 12s", durationText(192_000))
        assertEquals("1h 4m", durationText(3_840_000))
        assertEquals("0s", durationText(-5))
        assertEquals("2m 0s", durationBetween("2026-12-21T10:00:00Z", "2026-12-21T10:02:00Z"))
        assertEquals("", durationBetween("", "2026-12-21T10:02:00Z"))
        assertEquals("30s", durationBetween("2026-12-21T10:00:00Z", null, isoMillis("2026-12-21T10:00:30Z")!!))
    }

    @Test fun isoTimesParseOrGiveNull() {
        assertEquals(0L, isoMillis("1970-01-01T00:00:00Z"))
        assertNull(isoMillis("yesterday"))
        assertNull(isoMillis(null))
    }

    @Test fun statesMapToTones() {
        assertEquals(Tone.Good, tone("passing"))
        assertEquals(Tone.Bad, tone("CHANGES_REQUESTED"))
        assertEquals(Tone.Busy, tone("queued"))
        assertEquals(Tone.Done, tone("merged"))
        assertEquals(Tone.Neutral, tone(null))
    }

    @Test fun mergeStatesExplainThemselves() {
        assertEquals(Tone.Bad, mergeText("CONFLICTING", "DIRTY").second)
        assertEquals("Ready to merge", mergeText("MERGEABLE", "CLEAN").first)
        assertEquals(Tone.Busy, mergeText("MERGEABLE", "BLOCKED").second)
    }

    @Test fun slowOperationsWaitLonger() {
        assertEquals(9000, readTimeout("snapshot"))
        assertEquals(60000, readTimeout("pull"))
        assertEquals(60000, readTimeout("pr_comment"))
        assertEquals(120000, readTimeout("git_push"))
        assertEquals(120000, readTimeout("pr_merge"))
    }
}
