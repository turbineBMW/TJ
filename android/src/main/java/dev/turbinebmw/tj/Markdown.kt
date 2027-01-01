package dev.turbinebmw.tj

import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.*
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp

/** The block structure of an agent reply: just enough Markdown to read well on a phone. */
sealed interface Block {
    data class Paragraph(val text: String) : Block
    data class Heading(val level: Int, val text: String) : Block
    data class Item(val marker: String, val text: String, val depth: Int) : Block
    data class Quote(val text: String) : Block
    /** Fenced code, and tables (without a language), which only line up in a fixed-width font. */
    data class Code(val text: String, val language: String? = null) : Block
    data object Rule : Block
}

private val heading = Regex("^(#{1,6})\\s+(.*)$")
private val item = Regex("^(\\s*)([-*+]|\\d{1,3}[.)])\\s+(.*)$")
private val rule = Regex("^\\s*([-*_])(\\s*\\1){2,}\\s*$")

fun blocks(markdown: String): List<Block> {
    val out = mutableListOf<Block>()
    val paragraph = mutableListOf<String>()
    fun flush() {
        if (paragraph.isNotEmpty()) out += Block.Paragraph(paragraph.joinToString(" ") { it.trim() })
        paragraph.clear()
    }
    val lines = markdown.lines()
    var i = 0
    while (i < lines.size) {
        val line = lines[i]
        val trimmed = line.trimStart()
        when {
            trimmed.startsWith("```") || trimmed.startsWith("~~~") -> {
                flush()
                val fence = trimmed.take(3)
                val language = trimmed.trimStart('`', '~').trim().substringBefore(' ')
                val code = mutableListOf<String>()
                i++
                while (i < lines.size && !lines[i].trimStart().startsWith(fence)) code += lines[i++]
                out += Block.Code(code.joinToString("\n"), language)
            }
            trimmed.startsWith("|") -> {
                flush()
                val table = mutableListOf<String>()
                while (i < lines.size && lines[i].trimStart().startsWith("|")) table += lines[i++].trim()
                i--
                out += Block.Code(table.filterNot { it.matches(Regex("^[|:\\-\\s]+$")) }.joinToString("\n"))
            }
            line.isBlank() -> flush()
            rule.matches(line) && paragraph.isEmpty() -> out += Block.Rule
            heading.matches(trimmed) -> {
                flush()
                val m = heading.find(trimmed)!!
                out += Block.Heading(m.groupValues[1].length, m.groupValues[2].trimEnd('#', ' '))
            }
            item.matches(line) -> {
                flush()
                val m = item.find(line)!!
                val marker = m.groupValues[2].let { if (it.first().isDigit()) it else "•" }
                out += Block.Item(marker, m.groupValues[3], m.groupValues[1].length / 2)
            }
            trimmed.startsWith(">") -> {
                flush()
                out += Block.Quote(trimmed.removePrefix(">").trim())
            }
            else -> paragraph += line
        }
        i++
    }
    flush()
    return out
}

/** Inline styling: `code`, **bold**, *italic* and [links](url), shown as their label. */
fun styled(text: String, code: SpanStyle = SpanStyle(fontFamily = FontFamily.Monospace)): AnnotatedString = buildAnnotatedString {
    var i = 0
    while (i < text.length) {
        val c = text[i]
        fun closing(token: String) = text.indexOf(token, i + token.length).takeIf { it >= 0 }
        when {
            c == '`' -> {
                val end = text.indexOf('`', i + 1)
                if (end > i + 1) {
                    withStyle(code) { append(text, i + 1, end) }
                    i = end + 1
                } else { append(c); i++ }
            }
            text.startsWith("**", i) || text.startsWith("__", i) -> {
                val token = text.substring(i, i + 2)
                val end = closing(token)
                if (end != null && end > i + 2) {
                    withStyle(SpanStyle(fontWeight = FontWeight.SemiBold)) { append(styled(text.substring(i + 2, end), code)) }
                    i = end + 2
                } else { append(token); i += 2 }
            }
            (c == '*' || c == '_') && i + 1 < text.length && !text[i + 1].isWhitespace() &&
                (i == 0 || !text[i - 1].isLetterOrDigit()) -> {
                val end = text.indexOf(c, i + 1)
                if (end > i + 1 && !text[end - 1].isWhitespace()) {
                    withStyle(SpanStyle(fontStyle = FontStyle.Italic)) { append(styled(text.substring(i + 1, end), code)) }
                    i = end + 1
                } else { append(c); i++ }
            }
            c == '[' -> {
                val close = text.indexOf("](", i)
                val end = if (close > i) text.indexOf(')', close) else -1
                if (close > i && end > close) {
                    withStyle(SpanStyle(textDecoration = androidx.compose.ui.text.style.TextDecoration.Underline)) {
                        append(text.substring(i + 1, close))
                    }
                    i = end + 1
                } else { append(c); i++ }
            }
            else -> { append(c); i++ }
        }
    }
}

@Composable
fun Markdown(text: String, modifier: Modifier = Modifier, color: Color = LocalContentColor.current) {
    val parsed = remember(text) { blocks(text) }
    val scheme = MaterialTheme.colorScheme
    val code = SpanStyle(fontFamily = FontFamily.Monospace, background = scheme.surfaceContainerHighest)
    val body = MaterialTheme.typography.bodyLarge.copy(color = color)
    SelectionContainer(modifier) {
        Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
            for (block in parsed) when (block) {
                is Block.Paragraph -> Text(styled(block.text, code), style = body)
                is Block.Heading -> Text(styled(block.text, code), color = color, fontWeight = FontWeight.SemiBold,
                    style = if (block.level <= 2) MaterialTheme.typography.titleMedium else MaterialTheme.typography.titleSmall)
                is Block.Item -> Row(Modifier.padding(start = (block.depth * 16).dp)) {
                    Text(block.marker, style = body, modifier = Modifier.width(if (block.marker == "•") 16.dp else 24.dp))
                    Text(styled(block.text, code), style = body)
                }
                is Block.Quote -> Row(Modifier.height(IntrinsicSize.Min)) {
                    VerticalDivider(thickness = 3.dp, color = scheme.outlineVariant)
                    Text(styled(block.text, code), style = body, color = scheme.onSurfaceVariant,
                        modifier = Modifier.padding(start = 10.dp))
                }
                is Block.Code -> if (block.language == null) CodeBlock(block.text) else CodeCard(block.text, block.language)
                Block.Rule -> HorizontalDivider()
            }
        }
    }
}

@Composable
fun CodeBlock(text: String, modifier: Modifier = Modifier, annotated: AnnotatedString? = null) {
    Surface(color = MaterialTheme.colorScheme.surfaceContainerHighest, shape = MaterialTheme.shapes.small,
        modifier = modifier.fillMaxWidth()) {
        Text(annotated ?: AnnotatedString(text), fontFamily = FontFamily.Monospace,
            style = MaterialTheme.typography.bodySmall, softWrap = false,
            modifier = Modifier.horizontalScroll(rememberScrollState()).padding(12.dp))
    }
}

/** Colors a unified diff: additions green, removals red, hunk headers in the accent color. */
fun diff(text: String, added: Color, removed: Color, hunk: Color) = buildAnnotatedString {
    text.lines().forEachIndexed { n, line ->
        if (n > 0) append('\n')
        val color = when {
            line.startsWith("+++") || line.startsWith("---") -> null
            line.startsWith("+") -> added
            line.startsWith("-") -> removed
            line.startsWith("@@") -> hunk
            else -> null
        }
        if (color == null) append(line) else withStyle(SpanStyle(color = color)) { append(line) }
    }
}
