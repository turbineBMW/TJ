import Foundation

/// A line of a unified diff with its number on each side, or nil where it has none.
public struct DiffLine: Identifiable, Hashable, Sendable {
    public enum Kind: Sendable { case added, removed, context, hunk, header }
    public let id: Int
    public let text: String
    public let old: Int?
    public let new: Int?
    public let kind: Kind

    /// Where a line comment goes: the old side for a removed line, else the new side.
    public var target: (side: String, line: Int)? {
        switch kind {
        case .removed: old.map { ("LEFT", $0) }
        case .added, .context: new.map { ("RIGHT", $0) }
        default: nil
        }
    }

    public static func parse(_ patch: String) -> [DiffLine] {
        var (old, new, inHunk) = (0, 0, false)
        var rows = patch.split(separator: "\n", omittingEmptySubsequences: false)
        if rows.last == "" { rows.removeLast() }
        return rows.enumerated().map { id, row in
            let text = String(row)
            if let m = text.prefixMatch(of: /@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@/) {
                (old, new, inHunk) = (Int(m.1) ?? 0, Int(m.2) ?? 0, true)
                return DiffLine(id: id, text: text, old: nil, new: nil, kind: .hunk)
            }
            if text.hasPrefix("diff --git ") { inHunk = false }
            guard inHunk else { return DiffLine(id: id, text: text, old: nil, new: nil, kind: .header) }
            switch text.first {
            case "+":
                defer { new += 1 }
                return DiffLine(id: id, text: text, old: nil, new: new, kind: .added)
            case "-":
                defer { old += 1 }
                return DiffLine(id: id, text: text, old: old, new: nil, kind: .removed)
            case " ", nil:
                defer { (old, new) = (old + 1, new + 1) }
                return DiffLine(id: id, text: text, old: old, new: new, kind: .context)
            default:  // "\ No newline at end of file"
                return DiffLine(id: id, text: text, old: nil, new: nil, kind: .header)
            }
        }
    }
}

/// A comment on a line of a diff.
public struct LineComment: Identifiable, Hashable, Sendable {
    public let id = UUID()
    public let path: String
    public let side: String
    public let line: Int
    public let body: String

    public init(path: String, side: String, line: Int, body: String) {
        (self.path, self.side, self.line, self.body) = (path, side, line, body)
    }
    /// As a review's draft.
    public var json: JSON {
        ["path": .string(path), "side": .string(side), "start_line": .int(line), "line": .int(line), "body": .string(body)]
    }
}
