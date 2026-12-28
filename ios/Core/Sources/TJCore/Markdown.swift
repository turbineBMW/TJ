import Foundation

/// The blocks of a Markdown text. Inline styling is left to `AttributedString`.
public enum MarkdownBlock: Hashable, Sendable {
    case heading(Int, String)
    case paragraph(String)
    case item(marker: String, depth: Int, text: String)
    case quote(String)
    case code(language: String, text: String)
    case table([[String]])
    case rule

    public static func parse(_ source: String) -> [MarkdownBlock] {
        var out: [MarkdownBlock] = []
        var paragraph: [String] = []
        func flush() {
            if !paragraph.isEmpty { out.append(.paragraph(paragraph.joined(separator: "\n"))) }
            paragraph = []
        }
        let lines = source.replacing("\r\n", with: "\n").split(separator: "\n", omittingEmptySubsequences: false).map(String.init)
        var i = 0
        while i < lines.count {
            let line = lines[i]
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            i += 1
            if let fence = trimmed.prefixMatch(of: /(`{3,}|~{3,})\s*([^\s`]*)[^`]*$/) {
                flush()
                let indent = line.prefix { $0 == " " }.count
                var body: [String] = []
                while i < lines.count {
                    let end = lines[i].trimmingCharacters(in: .whitespaces)
                    if end.hasPrefix(fence.1), end.allSatisfy({ $0 == fence.1.first }) { break }
                    body.append(String(lines[i].dropFirst(min(indent, lines[i].prefix { $0 == " " }.count))))
                    i += 1
                }
                i += 1  // The closing fence, or past the end while a reply still streams.
                out.append(.code(language: String(fence.2), text: body.joined(separator: "\n")))
            } else if trimmed.isEmpty {
                flush()
            } else if let m = trimmed.wholeMatch(of: /(#{1,6})\s+(.+?)\s*#*/) {
                flush()
                out.append(.heading(m.1.count, String(m.2)))
            } else if trimmed.wholeMatch(of: /(\*\s*){3,}|(-\s*){3,}|(_\s*){3,}/) != nil {
                flush()
                out.append(.rule)
            } else if trimmed.hasPrefix(">") {
                flush()
                var body = [unquote(trimmed)]
                while i < lines.count, lines[i].trimmingCharacters(in: .whitespaces).hasPrefix(">") {
                    body.append(unquote(lines[i].trimmingCharacters(in: .whitespaces)))
                    i += 1
                }
                out.append(.quote(body.joined(separator: "\n")))
            } else if trimmed.contains("|"), i < lines.count, isDivider(lines[i]) {
                flush()
                var rows = [cells(trimmed)]
                i += 1
                while i < lines.count, lines[i].contains("|") {
                    rows.append(cells(lines[i]))
                    i += 1
                }
                out.append(.table(rows))
            } else if let m = line.wholeMatch(of: /(\s*)([-*+]|\d{1,9}[.)])\s+(.*)/) {
                flush()
                var (marker, text) = (m.2.count == 1 ? "•" : String(m.2), String(m.3))
                if let task = text.prefixMatch(of: /\[([ xX])\]\s+/) {
                    marker = task.1 == " " ? "☐" : "☑"
                    text = String(text[task.range.upperBound...])
                }
                // Lines that go on from the item, indented or not, up to a blank line or a new block.
                while i < lines.count, continues(lines[i]) {
                    text += "\n" + lines[i].trimmingCharacters(in: .whitespaces)
                    i += 1
                }
                out.append(.item(marker: marker, depth: m.1.count / 2, text: text))
            } else {
                paragraph.append(trimmed)
            }
        }
        flush()
        return out
    }

    private static func unquote(_ line: String) -> String {
        line.dropFirst().trimmingCharacters(in: .whitespaces)
    }
    private static func isDivider(_ line: String) -> Bool {
        line.contains("|") && line.contains("-") && line.allSatisfy { "|-: \t".contains($0) }
    }
    private static func cells(_ line: String) -> [String] {
        var s = Substring(line.trimmingCharacters(in: .whitespaces))
        if s.hasPrefix("|") { s.removeFirst() }
        if s.hasSuffix("|") { s.removeLast() }
        return s.split(separator: "|", omittingEmptySubsequences: false).map { $0.trimmingCharacters(in: .whitespaces) }
    }
    private static func continues(_ line: String) -> Bool {
        let t = line.trimmingCharacters(in: .whitespaces)
        return !t.isEmpty && t.prefixMatch(of: /```|~~~|#{1,6}\s|>|[-*+]\s|\d{1,9}[.)]\s|\|/) == nil
    }

    /// Whether a code block is one shell command, so it can go on a terminal's command line without running.
    public static func command(language: String, text: String) -> String? {
        let line = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard ["bash", "sh", "zsh", "shell", "console"].contains(language.lowercased()), !line.isEmpty,
            line.unicodeScalars.allSatisfy({ $0.value >= 32 && $0.value != 127 })
        else { return nil }
        return line
    }
}
