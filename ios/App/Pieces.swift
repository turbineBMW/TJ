import SwiftUI
import TJCore

extension Tone {
    var color: Color {
        switch self {
        case .good: .green
        case .bad: .red
        case .busy: .orange
        case .done: .purple
        case .neutral: .secondary
        }
    }
    var symbol: String {
        switch self {
        case .good: "checkmark.circle.fill"
        case .bad: "xmark.circle.fill"
        case .busy: "clock.fill"
        case .done: "checkmark.seal.fill"
        case .neutral: "circle"
        }
    }
}

struct Pill: View {
    let text: String
    let tone: Tone
    init(_ text: String, _ tone: Tone = .neutral) { (self.text, self.tone) = (text, tone) }

    var body: some View {
        if !text.isEmpty {
            Text(text)
                .font(.caption2.weight(.medium))
                .lineLimit(1)
                .padding(.horizontal, 7)
                .padding(.vertical, 2)
                .foregroundStyle(tone.color)
                .background(tone.color.opacity(0.15), in: .capsule)
        }
    }
}

/// A read from the computer: the last reply at once, then the new one, again every `every` seconds.
struct Load<Content: View>: View {
    @Environment(Store.self) private var store
    let read: Read
    var every: (JSON) -> Double? = { _ in nil }
    @ViewBuilder let content: (JSON) -> Content
    @State private var failure: String?
    @State private var revision = 0

    init(_ host: String, _ body: JSON, every: @escaping (JSON) -> Double? = { _ in nil }, @ViewBuilder content: @escaping (JSON) -> Content) {
        read = Read(host: host, body: body)
        (self.every, self.content) = (every, content)
    }

    var body: some View {
        Group {
            if let reply = store.replies[read] {
                content(reply)
                    .safeAreaInset(edge: .top) {
                        if let failure {
                            Label("Showing the last reply. \(failure)", systemImage: "exclamationmark.triangle")
                                .font(.footnote)
                                .foregroundStyle(.secondary)
                                .padding(.horizontal)
                        }
                    }
            } else if let failure {
                ContentUnavailableView {
                    Label("Couldn't load", systemImage: "exclamationmark.triangle")
                } description: {
                    Text(failure)
                } actions: {
                    Button("Try again") { revision += 1 }.buttonStyle(.glass)
                }
            } else {
                ProgressView().frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .refreshable { await load() }
        .task(id: Attempt(read: read, revision: revision, epoch: store.host(read.host)?.epoch)) {
            while !Task.isCancelled {
                await load()
                guard let reply = store.replies[read], let wait = every(reply) else { return }
                try? await Task.sleep(for: .seconds(failure == nil ? wait : max(wait, 10)))
            }
        }
    }

    private struct Attempt: Hashable { let read: Read, revision: Int, epoch: String? }

    private func load() async {
        do {
            let reply = try await store.read(read)
            if store.replies[read] != reply { store.replies[read] = reply }
            failure = nil
        } catch is CancellationError {
        } catch {
            failure = error.localizedDescription
        }
    }
}

struct MarkdownView: View {
    let blocks: [MarkdownBlock]
    /// Puts a one-line shell command on a terminal's command line, without running it.
    var run: ((String) -> Void)?

    init(_ text: String, run: ((String) -> Void)? = nil) {
        (blocks, self.run) = (MarkdownBlock.parse(text), run)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            ForEach(Array(blocks.enumerated()), id: \.offset) { _, block in view(block) }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .textSelection(.enabled)
    }

    @ViewBuilder private func view(_ block: MarkdownBlock) -> some View {
        switch block {
        case .heading(let level, let text):
            Text(inline(text))
                .font(level == 1 ? .title2.bold() : level == 2 ? .title3.bold() : .headline)
                .accessibilityAddTraits(.isHeader)
        case .paragraph(let text): Text(inline(text))
        case .item(let marker, let depth, let text):
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Text(marker).foregroundStyle(.secondary).monospacedDigit()
                Text(inline(text))
            }
            .padding(.leading, CGFloat(min(depth, 5)) * 16)
        case .quote(let text):
            Text(inline(text))
                .foregroundStyle(.secondary)
                .padding(.leading, 12)
                .overlay(alignment: .leading) { Capsule().fill(.tertiary).frame(width: 3) }
        case .rule: Divider()
        case .code(let language, let text): CodeBlock(language: language, text: text, run: run)
        case .table(let rows):
            ScrollView(.horizontal) {
                Grid(alignment: .topLeading, horizontalSpacing: 16, verticalSpacing: 6) {
                    ForEach(Array(rows.enumerated()), id: \.offset) { i, row in
                        GridRow {
                            ForEach(Array(row.enumerated()), id: \.offset) { _, cell in
                                Text(inline(cell)).fontWeight(i == 0 ? .semibold : nil).frame(maxWidth: 260, alignment: .leading)
                            }
                        }
                        if i == 0 { Divider() }
                    }
                }
                .font(.subheadline)
            }
        }
    }

    private func inline(_ text: String) -> AttributedString {
        let options = AttributedString.MarkdownParsingOptions(interpretedSyntax: .inlineOnlyPreservingWhitespace)
        return (try? AttributedString(markdown: text, options: options)) ?? AttributedString(text)
    }
}

struct CodeBlock: View {
    let language: String
    let text: String
    var run: ((String) -> Void)?

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack {
                Text(language).font(.caption).foregroundStyle(.secondary)
                Spacer()
                if let run, let command = MarkdownBlock.command(language: language, text: text) {
                    Button("Put in terminal", systemImage: "terminal") { run(command) }
                }
                Button("Copy", systemImage: "doc.on.doc") { UIPasteboard.general.string = text }
            }
            .labelStyle(.iconOnly)
            .buttonStyle(.borderless)
            .padding(.horizontal, 12)
            .padding(.top, 8)
            ScrollView(.horizontal) {
                Text(text).font(.footnote.monospaced()).fixedSize().padding(12)
            }
        }
        .background(.fill.quaternary, in: .rect(cornerRadius: 14))
    }
}

/// A patch with colored lines. Tapping a line writes a comment on it when `comment` is set.
struct PatchView: View {
    let lines: [DiffLine]
    var marked: Set<String> = []
    var comment: ((DiffLine) -> Void)?

    static func mark(_ side: String, _ line: Int) -> String { "\(side)\(line)" }

    var body: some View {
        ScrollView(.horizontal) {
            LazyVStack(alignment: .leading, spacing: 0) {
                ForEach(lines.filter { $0.kind != .header }) { line in
                    HStack(spacing: 8) {
                        Text((line.new ?? line.old).map(String.init) ?? "")
                            .foregroundStyle(.tertiary)
                            .frame(width: 40, alignment: .trailing)
                        Text(line.text.isEmpty ? " " : line.text).fixedSize()
                        if let target = line.target, marked.contains(Self.mark(target.side, target.line)) {
                            Image(systemName: "text.bubble.fill").foregroundStyle(.tint)
                        }
                    }
                    .frame(minWidth: 700, minHeight: 20, alignment: .leading)
                    .background(background(line.kind))
                    .foregroundStyle(line.kind == .hunk ? .secondary : .primary)
                    .contentShape(.rect)
                    .onTapGesture { if line.target != nil { comment?(line) } }
                    .accessibilityAddTraits(line.target != nil && comment != nil ? .isButton : [])
                }
            }
            .font(.caption.monospaced())
        }
    }

    private func background(_ kind: DiffLine.Kind) -> Color {
        switch kind {
        case .added: .green.opacity(0.16)
        case .removed: .red.opacity(0.16)
        case .hunk: .blue.opacity(0.08)
        default: .clear
        }
    }
}

/// One file of a diff, folded until it's opened.
struct FilePatch: View {
    let path: String
    let detail: String
    let patch: String
    let comments: [LineComment]
    var comment: ((DiffLine) -> Void)?
    @State private var open = false

    var body: some View {
        DisclosureGroup(isExpanded: $open) {
            if open {
                PatchView(
                    lines: DiffLine.parse(patch), marked: Set(comments.map { PatchView.mark($0.side, $0.line) }), comment: comment
                )
                .listRowInsets(EdgeInsets())
            }
        } label: {
            VStack(alignment: .leading, spacing: 2) {
                Text(path).font(.subheadline.monospaced()).lineLimit(2).truncationMode(.head)
                Text(detail + (comments.isEmpty ? "" : " · \(comments.count) to send"))
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }
        }
    }
}

/// A sheet that asks for text, for comments, titles and the like.
struct TextSheet: View {
    @Environment(\.dismiss) private var dismiss
    let title: String
    let prompt: String
    let action: String
    var allowsEmpty = false
    @State var text = ""
    let done: (String) -> Void
    @FocusState private var focused: Bool

    private var trimmed: String { text.trimmingCharacters(in: .whitespacesAndNewlines) }

    var body: some View {
        NavigationStack {
            Form { TextField(prompt, text: $text, axis: .vertical).lineLimit(4...14).focused($focused) }
                .navigationTitle(title)
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) { Button("Cancel", role: .cancel) { dismiss() } }
                    ToolbarItem(placement: .confirmationAction) {
                        Button(action, role: .confirm) {
                            dismiss()
                            done(trimmed)
                        }
                        .disabled(trimmed.isEmpty && !allowsEmpty)
                    }
                }
        }
        .presentationDetents([.medium, .large])
        .onAppear { focused = true }
    }
}

/// Picks where a prompt goes: a new thread with an agent, or one of the project's threads.
struct AgentPicker: View {
    @Environment(Store.self) private var store
    @Environment(\.dismiss) private var dismiss
    let place: Place
    let title: String
    /// Whether a new thread can be started; otherwise only existing threads are offered.
    var startsNew = true
    /// The thread, empty for a new one, and the agent, nil for the project's default.
    let pick: (String, String?) -> Void

    var body: some View {
        NavigationStack {
            List {
                if startsNew {
                    Section("New thread") {
                        Button("Project default") { choose("", nil) }
                        ForEach(agents, id: \.self) { agent in Button(agent) { choose("", agent) } }
                    }
                }
                Section("Threads") {
                    ForEach(store.host(place.host)?.project(place.project)?.threads.filter { !$0.archived } ?? []) { thread in
                        Button { choose(thread.id, nil) } label: { ThreadRow(thread: thread) }
                    }
                }
            }
            .tint(.primary)
            .navigationTitle(title)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { ToolbarItem(placement: .cancellationAction) { Button("Cancel", role: .cancel) { dismiss() } } }
        }
        .presentationDetents([.medium, .large])
    }

    private func choose(_ thread: String, _ agent: String?) {
        dismiss()
        pick(thread, agent)
    }
}

let agents = ["Claude", "Codex", "Antigravity"]

struct ThreadRow: View {
    let thread: ThreadSummary
    var place: String?
    var unseen = false

    var body: some View {
        HStack(spacing: 12) {
            Group {
                if thread.busy && thread.event?.waiting != true {
                    ProgressView()
                } else {
                    Image(systemName: symbol).foregroundStyle(color)
                }
            }
            .frame(width: 24)
            VStack(alignment: .leading, spacing: 2) {
                Text(thread.title).fontWeight(unseen ? .semibold : nil).lineLimit(2)
                Text([thread.event?.title, thread.agent, place].compactMap(\.self).joined(separator: " · "))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
        }
        .accessibilityElement(children: .combine)
        .accessibilityValue(thread.busy ? "Working" : "")
    }

    private var symbol: String {
        switch thread.event?.kind {
        case "question", "input": "questionmark.circle.fill"
        case "approval": "hand.raised.fill"
        case "plan": "list.bullet.clipboard.fill"
        case "stopped": "exclamationmark.circle.fill"
        case "finished": "checkmark.circle"
        default: "bubble.left"
        }
    }
    private var color: Color {
        switch thread.event?.kind {
        case "stopped": .red
        case "finished": .green
        case nil: .secondary
        default: .orange
        }
    }
}

extension Date {
    var ago: String { formatted(.relative(presentation: .named)) }
}
func ago(_ iso: String) -> String { Format.date(iso)?.ago ?? "" }
