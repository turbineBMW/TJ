import Foundation

/// How a state from the host reads at a glance.
public enum Tone: Sendable {
    case good, bad, busy, done, neutral

    public init(_ state: String) {
        self = switch state.lowercased() {
        case "passing", "passed", "success", "approved", "open", "clean", "mergeable": .good
        case "failing", "failed", "failure", "closed", "changes_requested", "conflicting", "dirty": .bad
        case "pending", "running", "queued", "review_required", "required", "blocked", "behind", "unstable", "doing": .busy
        case "merged", "done": .done
        default: .neutral
        }
    }
}

public enum Format {
    public static func date(_ iso: String) -> Date? { try? Date(iso, strategy: .iso8601) }

    /// How long something took, as GitHub shows it: `45s`, `3m 12s`, `1h 4m`.
    public static func duration(_ seconds: TimeInterval) -> String {
        let s = max(0, Int(seconds))
        if s < 60 { return "\(s)s" }
        if s < 3600 { return "\(s / 60)m \(s % 60)s" }
        return "\(s / 3600)h \(s % 3600 / 60)m"
    }
    /// Between two GitHub times, or until `now` while the end is missing. Nil when it never started.
    public static func duration(from start: String, to end: String, now: Date = .now) -> String? {
        date(start).map { duration((date(end) ?? now).timeIntervalSince($0)) }
    }

    /// `CHANGES_REQUESTED` as "Changes requested".
    public static func label(_ state: String) -> String {
        let s = state.replacing("_", with: " ").lowercased()
        return s.prefix(1).uppercased() + s.dropFirst()
    }

    /// The prompt that sends comments on the local changes to an agent.
    public static func reviewPrompt(_ comments: [LineComment]) -> String {
        "Address these review comments on the uncommitted changes:\n\n"
            + comments.map { "- `\($0.path):\($0.line)`\($0.side == "LEFT" ? " (removed line)" : ""): \($0.body)" }.joined(separator: "\n")
    }
}
