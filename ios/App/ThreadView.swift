import SwiftUI
import TJCore

struct ThreadView: View {
    @Environment(Store.self) private var store
    let host: String
    let id: String
    @State private var working = false
    @State private var renaming = false
    @State private var answers = Answers()
    @State private var position = ScrollPosition(edge: .bottom)
    @State private var atEnd = true

    private var route: Route { .thread(host: host, id: id) }
    private var state: HostState? { store.host(host) }

    var body: some View {
        let detail = state?.detail(id)
        let thread = state?.thread(id)
        let request = detail?["request"] ?? .null
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 14) {
                if let state, !state.online {
                    Label("\(state.problem ?? "Offline") Showing the conversation as of \(state.last?.ago ?? "before").", systemImage: "wifi.slash")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                }
                ForEach(Array((detail?["rows"].array ?? []).enumerated()), id: \.offset) { _, row in
                    MessageRow(row: row, run: toTerminal)
                }
                if !request.isNull {
                    RequestCard(request: request, kind: detail?["pending"]["kind"].string ?? "", answers: $answers)
                } else if thread?.busy == true {
                    HStack(spacing: 8) {
                        ProgressView()
                        Text("Working").foregroundStyle(.secondary)
                    }
                }
            }
            .padding()
        }
        .scrollPosition($position)
        .defaultScrollAnchor(.bottom)
        .scrollDismissesKeyboard(.interactively)
        .onScrollGeometryChange(for: Bool.self) { $0.visibleRect.maxY >= $0.contentSize.height - 80 } action: { atEnd = $1 }
        .overlay {
            if detail == nil {
                if state?.online == false {
                    ContentUnavailableView("Not on this phone", systemImage: "wifi.slash", description: Text(state?.problem ?? ""))
                } else {
                    ProgressView()
                }
            } else if detail?["rows"].array.isEmpty == true, request.isNull {
                ContentUnavailableView("What should we build?", systemImage: "sparkles")
            }
        }
        .safeAreaBar(edge: .bottom) {
            VStack(alignment: .trailing, spacing: 10) {
                if !atEnd {
                    Button("Go to the end", systemImage: "arrow.down") { withAnimation { position.scrollTo(edge: .bottom) } }
                        .labelStyle(.iconOnly)
                        .buttonStyle(.glass)
                        .buttonBorderShape(.circle)
                }
                if request.isNull {
                    Composer(
                        text: Binding { store.drafts[host + id] ?? "" } set: { store.drafts[host + id] = $0 },
                        busy: thread?.busy == true, enabled: state?.online == true && !working, send: send, stop: stop)
                } else {
                    decisions(detail ?? .null)
                }
            }
            .padding(.horizontal)
            .padding(.bottom, 8)
        }
        .toolbarVisibility(.hidden, for: .tabBar)
        .navigationTitle(thread?.title ?? "Thread")
        .navigationSubtitle(state?.project(ofThread: id)?.name ?? "")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .primaryAction) { menu(detail ?? .null, thread) }
        }
        .sheet(isPresented: $renaming) {
            TextSheet(title: "Rename thread", prompt: "Title", action: "Rename", text: thread?.title ?? "") { command("rename", $0, "Rename the thread") }
        }
        .onAppear { store.open = route }
        .onDisappear { if store.open == route { store.open = nil } }
        .task { await store.refresh(host, thread: id) }
        .task(id: thread?.event?.key) { store.markSeen(host, id) }
        .onChange(of: detail?["pending"]["key"].text) { answers = Answers() }
    }

    // MARK: Actions

    private func command(_ op: String, _ text: String, _ reason: String) {
        store.perform(host, ["op": .string(op), "thread": .string(id), "text": .string(text)], reason: reason)
    }

    private func run(_ body: JSON, _ reason: String, then: @escaping () -> Void = {}) {
        working = true
        Task {
            if await store.performed(host, body, reason: reason) { then() }
            working = false
        }
    }

    private func send() {
        let text = (store.drafts[host + id] ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return }
        // The draft stays until the computer has it.
        run(["op": "send", "thread": .string(id), "text": .string(text)], "Send a message") {
            store.drafts[host + id] = nil
            position.scrollTo(edge: .bottom)
        }
    }

    private func stop() { run(["op": "stop", "thread": .string(id)], "Stop the agent") }

    private func toTerminal(_ command: String) {
        guard let project = state?.project(ofThread: id) else { return }
        let place = Place(host: host, project: project.id)
        Task {
            do {
                let shell = try await store.write(host, place.body("spawn"), reason: "Open a terminal")
                _ = try await store.write(
                    host, place.body("type", ["target": shell["target"], "text": .string(command)]), reason: "Type in the terminal")
                store.show(.terminal(place))
            } catch is CancellationError {
            } catch { store.problem = error.localizedDescription }
        }
    }

    // MARK: Pieces

    @ViewBuilder private func decisions(_ detail: JSON) -> some View {
        let kind = detail["pending"]["kind"].string
        let questions = detail["request"]["input"]["questions"].array
        GlassEffectContainer(spacing: 12) {
            HStack(spacing: 12) {
                Button(role: .destructive) { answer(detail, "decline") } label: { Text("Decline").frame(maxWidth: .infinity) }
                    .buttonStyle(.glass)
                if kind == "question" {
                    Button { answer(detail, "answer", answers.json(questions)) } label: { Text("Answer").frame(maxWidth: .infinity) }
                        .buttonStyle(.glassProminent)
                        .disabled(!answers.complete(questions))
                } else if kind != "input" {
                    Button { answer(detail, "approve") } label: { Text(kind == "plan" ? "Start" : "Approve").frame(maxWidth: .infinity) }
                        .buttonStyle(.glassProminent)
                }
            }
            .controlSize(.large)
            .disabled(working || state?.online != true)
        }
    }

    private func answer(_ detail: JSON, _ choice: String, _ answers: JSON = .null) {
        var body: JSON = ["op": "answer", "thread": .string(id), "key": detail["pending"]["key"], "choice": .string(choice)]
        if !answers.isNull { body["answers"] = answers }
        run(body, choice == "decline" ? "Decline the request" : "Answer the request")
    }

    private func menu(_ detail: JSON, _ thread: ThreadSummary?) -> some View {
        Menu("Thread", systemImage: "ellipsis") {
            let models = detail["models"].array
            let choice = detail["choice"].string
            if !models.isEmpty {
                Picker("Model", systemImage: "cpu", selection: Binding { choice } set: { command("model", $0, "Change the model") }) {
                    Text("Default").tag("")
                    ForEach(models, id: \.self) { Text($0["name"].string).tag($0["value"].string) }
                }
                .pickerStyle(.menu)
                let model = models.first { $0["value"].string == choice } ?? models.first
                let efforts = model?["efforts"].array ?? []
                if !efforts.isEmpty {
                    Picker(
                        "Effort", systemImage: "gauge.with.dots.needle.50percent",
                        selection: Binding { detail["effort"].string } set: { command("effort", $0, "Change the effort") }
                    ) {
                        Text("Default").tag("")
                        ForEach(efforts, id: \.self) { Text($0.string.capitalized).tag($0.string) }
                    }
                    .pickerStyle(.menu)
                }
            }
            if let project = state?.project(ofThread: id) {
                Button("Open project", systemImage: "folder") { store.show(.project(host: host, id: project.id)) }
            }
            Button("Rename", systemImage: "pencil") { renaming = true }
            if let thread {
                Button(thread.archived ? "Restore" : "Archive", systemImage: "archivebox") {
                    store.perform(
                        host, ["op": "archive", "thread": .string(id), "archived": .bool(!thread.archived)],
                        reason: thread.archived ? "Restore the thread" : "Archive the thread")
                }
            }
            Section {
                Text(detail["model"].string)
                if let cost = detail["cost"].double, cost > 0 { Text(cost, format: .currency(code: "USD")) }
            }
        }
    }
}

private struct Composer: View {
    @Binding var text: String
    let busy: Bool
    let enabled: Bool
    let send: () -> Void
    let stop: () -> Void

    var body: some View {
        GlassEffectContainer(spacing: 8) {
            HStack(alignment: .bottom, spacing: 8) {
                TextField("Message", text: $text, axis: .vertical)
                    .lineLimit(1...8)
                    .padding(.horizontal, 18)
                    .padding(.vertical, 12)
                    .glassEffect(.regular.interactive(), in: .rect(cornerRadius: 24))
                if busy {
                    Button("Stop", systemImage: "stop.fill", action: stop).buttonStyle(.glass)
                }
                Button("Send", systemImage: "arrow.up", action: send)
                    .buttonStyle(.glassProminent)
                    .disabled(text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    .keyboardShortcut(.return, modifiers: .command)
            }
            .labelStyle(.iconOnly)
            .buttonBorderShape(.circle)
            .controlSize(.large)
            .disabled(!enabled)
        }
    }
}

private struct MessageRow: View {
    let row: JSON
    let run: (String) -> Void

    var body: some View {
        let text = row["text"].string
        switch row["role"].string {
        case "You":
            Text(text)
                .textSelection(.enabled)
                .padding(.horizontal, 14)
                .padding(.vertical, 10)
                .background(.tint.opacity(0.16), in: .rect(cornerRadius: 20))
                .frame(maxWidth: .infinity, alignment: .trailing)
                .padding(.leading, 40)
        case "Agent": MarkdownView(text, run: run)
        case "TJ":
            Text(text).font(.footnote).foregroundStyle(.secondary).frame(maxWidth: .infinity).multilineTextAlignment(.center)
        case let tool: ToolRow(name: tool, text: text, truncated: row["truncated"].bool)
        }
    }
}

private struct ToolRow: View {
    let name: String
    let text: String
    let truncated: Bool
    @State private var open = false

    var body: some View {
        DisclosureGroup(isExpanded: $open) {
            ScrollView(.horizontal) {
                Text((truncated ? "…" : "") + text).font(.caption.monospaced()).textSelection(.enabled).padding(.top, 8)
            }
        } label: {
            HStack {
                Text(name).font(.subheadline.weight(.medium))
                Text(text.prefix(200).split(separator: "\n").first ?? "").font(.caption).foregroundStyle(.secondary).lineLimit(1)
            }
        }
        .padding(12)
        .background(.fill.quaternary, in: .rect(cornerRadius: 14))
    }
}

/// What was picked and typed for a request's questions.
struct Answers {
    var picked: [String: [String]] = [:]
    var typed: [String: String] = [:]

    func text(_ question: String) -> String {
        let own = (typed[question] ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        return ((picked[question] ?? []) + (own.isEmpty ? [] : [own])).joined(separator: ", ")
    }
    func complete(_ questions: [JSON]) -> Bool {
        !questions.isEmpty && questions.allSatisfy { !text($0["question"].string).isEmpty }
    }
    func json(_ questions: [JSON]) -> JSON {
        .object(Dictionary(questions.map { ($0["question"].string, .string(text($0["question"].string))) }) { a, _ in a })
    }
    mutating func toggle(_ option: String, in question: String, several: Bool) {
        var now = picked[question] ?? []
        if let i = now.firstIndex(of: option) { now.remove(at: i) } else { now = several ? now + [option] : [option] }
        picked[question] = now
        if !several { typed[question] = nil }
    }
}

private struct RequestCard: View {
    let request: JSON
    let kind: String
    @Binding var answers: Answers

    var body: some View {
        let input = request["input"]
        VStack(alignment: .leading, spacing: 14) {
            switch kind {
            case "question": ForEach(input["questions"].array, id: \.self) { question($0) }
            case "plan":
                Label("Review the plan", systemImage: "list.bullet.clipboard").font(.headline)
                MarkdownView(input["plan"].string)
            case "input":
                Label("\(request["tool_name"].string) needs input", systemImage: "rectangle.and.pencil.and.ellipsis").font(.headline)
                Text("Fill this in on the computer. From the phone you can only decline it.").foregroundStyle(.secondary)
            default:
                Label("Allow \(request["tool_name"].string)?", systemImage: "hand.raised").font(.headline)
                if let about = request["description"].filled { Text(about) }
                if let reason = request["reason"].filled { Text(reason).font(.subheadline).foregroundStyle(.secondary) }
                CodeBlock(language: input["command"].filled == nil ? "" : "bash", text: input["command"].filled ?? input.pretty)
            }
        }
        .padding()
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.fill.tertiary, in: .rect(cornerRadius: 20))
    }

    @ViewBuilder private func question(_ q: JSON) -> some View {
        let name = q["question"].string
        let several = q["multiSelect"].bool
        VStack(alignment: .leading, spacing: 10) {
            Text(name).font(.headline)
            if several { Text("Pick one or more").font(.caption).foregroundStyle(.secondary) }
            ForEach(q["options"].array, id: \.self) { option in
                let label = option["label"].string
                let on = answers.picked[name]?.contains(label) == true
                Button { answers.toggle(label, in: name, several: several) } label: {
                    HStack(alignment: .firstTextBaseline, spacing: 10) {
                        Image(systemName: on ? "checkmark.circle.fill" : "circle").foregroundStyle(on ? AnyShapeStyle(.tint) : AnyShapeStyle(.secondary))
                        VStack(alignment: .leading, spacing: 2) {
                            Text(label)
                            if let about = option["description"].filled { Text(about).font(.caption).foregroundStyle(.secondary) }
                        }
                        Spacer(minLength: 0)
                    }
                    .contentShape(.rect)
                }
                .buttonStyle(.plain)
                .accessibilityAddTraits(on ? .isSelected : [])
            }
            TextField(
                "Other", text: Binding { answers.typed[name] ?? "" } set: {
                    answers.typed[name] = $0
                    if !several, !$0.isEmpty { answers.picked[name] = nil }
                }, axis: .vertical
            )
            .textFieldStyle(.roundedBorder)
        }
    }
}
