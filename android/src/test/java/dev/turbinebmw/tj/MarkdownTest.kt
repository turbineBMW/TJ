package dev.turbinebmw.tj

import org.junit.Assert.*
import org.junit.Test

class MarkdownTest {
    @Test fun blocksSplitFencesListsAndParagraphs() {
        val parsed = blocks("# Title\n\nSome *text*\nwraps here.\n\n- one\n  - two\n1. first\n```kotlin\nval x = 1\n\nval y = 2\n```\n> quoted\n---")
        assertEquals(Block.Heading(1, "Title"), parsed[0])
        assertEquals(Block.Paragraph("Some *text* wraps here."), parsed[1])
        assertEquals(Block.Item("•", "one", 0), parsed[2])
        assertEquals(Block.Item("•", "two", 1), parsed[3])
        assertEquals(Block.Item("1.", "first", 0), parsed[4])
        assertEquals(Block.Code("val x = 1\n\nval y = 2", "kotlin"), parsed[5])
        assertEquals(Block.Quote("quoted"), parsed[6])
        assertEquals(Block.Rule, parsed[7])
    }

    @Test fun tablesKeepTheirRowsWithoutTheSeparator() {
        assertEquals(listOf(Block.Code("| a | b |\n| 1 | 2 |")), blocks("| a | b |\n|---|---|\n| 1 | 2 |"))
    }

    @Test fun inlineMarkupIsRemovedFromTheText() {
        assertEquals("run ls with care and see docs", styled("run `ls` with **care** and see [docs](https://x)").text)
        assertEquals("a * b and snake_case_name", styled("a * b and snake_case_name").text)
        assertEquals("unclosed **bold", styled("unclosed **bold").text)
    }

    @Test fun unclosedFenceKeepsTheRest() {
        assertEquals(listOf(Block.Paragraph("hi"), Block.Code("code", "")), blocks("hi\n```\ncode"))
    }
}
