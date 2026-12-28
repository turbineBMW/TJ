import SwiftUI
import TJCore

/// A line picked for a comment.
struct Target: Identifiable {
    let path: String, side: String, line: Int, text: String
    var id: String { path + side + String(line) }
}

/// The project's uncommitted changes, with line comments that go to an agent.
struct ChangesView: View {
    @Environment(Store.self) private var store
    let place: Place
    @State private var target: Target?
    @State private var sending = false

    private var read: Read { Read(host: place.host, body: place.body("diff")) }

    var body: some View {
        let comments = store.comments[read] ?? []
        Load(place.host, place.body("diff")) { reply in
            List {
                ForEach(reply["items"].array, id: \.self) { file in
                    // The host sends "path  +1 −2" as the title.
                    let title = file["title"].string
                    let split = title.range(of: "  +", options: .backwards)
                    let path = split.map { String(title[..<$0.lowerBound]) } ?? title
                    FilePatch(
                        path: path, detail: split.map { "+" + title[$0.upperBound...] } ?? "", patch: file["body"].string,
                        comments: comments.filter { $0.path == path }
                    ) { line in
                        if let t = line.target { target = Target(path: path, side: t.side, line: t.line, text: line.text) }
                    }
                }
                CommentList(read: read)
            }
            .overlay { if reply["items"].array.isEmpty { ContentUnavailableView("No changes", systemImage: "checkmark.circle", description: Text("Everything is committed.")) } }
        }
        .navigationTitle("Changes")
        .navigationSubtitle(store.name(place))
        .toolbar {
            if !comments.isEmpty {
                Button("Send \(comments.count) to agent", systemImage: "paperplane") { sending = true }.buttonStyle(.glassProminent)
            }
        }
        .sheet(item: $target) { CommentSheet(target: $0, read: read) }
        .sheet(isPresented: $sending) {
            AgentPicker(place: place, title: "Send comments to", startsNew: false) { thread, _ in
                Task {
                    let body: JSON = ["op": "send", "thread": .string(thread), "text": .string(Format.reviewPrompt(comments))]
                    if await store.performed(place.host, body, reason: "Send comments to the agent") {
                        store.comments[read] = nil
                        store.show(.thread(host: place.host, id: thread))
                    }
                }
            }
        }
    }
}

struct CommentSheet: View {
    @Environment(Store.self) private var store
    let target: Target
    let read: Read

    var body: some View {
        TextSheet(title: "Line \(target.line)", prompt: "Comment on \(target.text.dropFirst().trimmingCharacters(in: .whitespaces))", action: "Add") {
            store.comments[read, default: []].append(LineComment(path: target.path, side: target.side, line: target.line, body: $0))
        }
    }
}

/// The comments that haven't been sent, which can be swiped away.
struct CommentList: View {
    @Environment(Store.self) private var store
    let read: Read

    var body: some View {
        if let comments = store.comments[read], !comments.isEmpty {
            Section("Comments to send") {
                ForEach(comments) { c in
                    VStack(alignment: .leading) {
                        Text("\(c.path):\(c.line)").font(.caption.monospaced()).foregroundStyle(.secondary)
                        Text(c.body)
                    }
                }
                .onDelete { store.comments[read]?.remove(atOffsets: $0) }
            }
        }
    }
}

/// Text snapshots of the project's terminal, with a line of input and the keys a phone lacks.
struct TerminalView: View {
    @Environment(Store.self) private var store
    let place: Place
    @State private var text = ""
    @State private var working = false

    private static let keys: [(String, String)] = [
        ("esc", "\u{1b}"), ("tab", "\t"), ("^C", "\u{03}"), ("^D", "\u{04}"), ("↑", "\u{1b}[A"), ("↓", "\u{1b}[B"),
        ("←", "\u{1b}[D"), ("→", "\u{1b}[C"), ("return", "\r"),
    ]

    var body: some View {
        Load(place.host, place.body("terminal"), every: { _ in 1.5 }) { reply in
            let shell = reply["items"].array.first
            ScrollView([.vertical, .horizontal]) {
                Text(shell?["body"].string ?? "")
                    .font(.caption.monospaced())
                    .textSelection(.enabled)
                    .fixedSize()
                    .padding()
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            .defaultScrollAnchor(.bottomLeading)
            .overlay {
                if shell == nil {
                    ContentUnavailableView {
                        Label("No terminal open", systemImage: "terminal")
                    } actions: {
                        Button("New terminal", action: spawn).buttonStyle(.glassProminent)
                    }
                }
            }
            .safeAreaBar(edge: .bottom) { if shell != nil { input(reply["target"].string) } }
            .navigationSubtitle(shell?["title"].string ?? "")
        }
        .toolbarVisibility(.hidden, for: .tabBar)
        .navigationTitle("Terminal")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar { Button("New terminal", systemImage: "plus", action: spawn) }
    }

    private func input(_ target: String) -> some View {
        GlassEffectContainer(spacing: 8) {
            VStack(spacing: 8) {
                ScrollView(.horizontal) {
                    HStack(spacing: 8) {
                        ForEach(Self.keys, id: \.0) { name, code in
                            Button(name) { type(code, target) }.font(.footnote.monospaced())
                        }
                    }
                    .buttonStyle(.glass)
                }
                .scrollIndicators(.hidden)
                .scrollClipDisabled()
                HStack(alignment: .bottom, spacing: 8) {
                    TextField("Command", text: $text)
                        .font(.body.monospaced())
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                        .submitLabel(.send)
                        .onSubmit { type(text + "\r", target) { text = "" } }
                        .padding(.horizontal, 18)
                        .padding(.vertical, 12)
                        .glassEffect(.regular.interactive(), in: .capsule)
                    Button("Run", systemImage: "return") { type(text + "\r", target) { text = "" } }
                        .labelStyle(.iconOnly)
                        .buttonStyle(.glassProminent)
                        .buttonBorderShape(.circle)
                        .controlSize(.large)
                }
            }
            .disabled(working)
        }
        .padding(.horizontal)
        .padding(.bottom, 8)
    }

    private func type(_ text: String, _ target: String, then: @escaping () -> Void = {}) {
        working = true
        Task {
            defer { working = false }
            do {
                let body = place.body("type", ["target": .string(target), "text": .string(text)])
                store.replies[Read(host: place.host, body: place.body("terminal"))] =
                    try await store.write(place.host, body, reason: "Type in the terminal")
                then()
            } catch is CancellationError {
            } catch { store.problem = error.localizedDescription }
        }
    }

    private func spawn() {
        store.perform(place.host, place.body("spawn"), reason: "Open a terminal") {
            store.replies[Read(host: place.host, body: place.body("terminal"))] = $0
        }
    }
}

struct NotesView: View {
    @Environment(Store.self) private var store
    let place: Place
    @State private var filter = "pending"
    @State private var editing: Draft?
    @State private var turningOff = false

    struct Draft: Identifiable {
        var number: Int?
        var title = ""
        var body = ""
        var kind = "deferred"
        var id: Int { number ?? 0 }
    }

    private var read: Read { Read(host: place.host, body: place.body("notebook")) }

    var body: some View {
        Load(place.host, place.body("notebook")) { book in
            let on = book["enabled"].bool
            let notes = book["notes"].array.filter {
                filter == "all" || (filter == "pending" ? $0["status"].string != "done" : $0["status"].string == filter)
            }
            List {
                if on {
                    Picker("Show", selection: $filter) {
                        Text("Pending").tag("pending")
                        Text("Done").tag("done")
                        Text("All").tag("all")
                    }
                    .pickerStyle(.segmented)
                    .listRowBackground(Color.clear)
                    .listRowInsets(EdgeInsets())
                    ForEach(notes, id: \.["number"]) { note($0) }
                }
                orphans(book["orphans"].array)
            }
            .overlay {
                if !on, book["orphans"].array.isEmpty {
                    ContentUnavailableView {
                        Label("Notes are off", systemImage: "note.text")
                    } description: {
                        Text("Notes keep the work you put off, and agents in this project can read and add them.")
                    } actions: {
                        Button("Turn on") { write("notes_on", ["enabled": true], "Turn on notes") }.buttonStyle(.glassProminent)
                    }
                } else if on, notes.isEmpty {
                    ContentUnavailableView("No notes here", systemImage: "note.text")
                }
            }
            .toolbar {
                if on {
                    ToolbarItem(placement: .primaryAction) { Button("New note", systemImage: "plus") { editing = Draft() } }
                    ToolbarItem(placement: .secondaryAction) {
                        Button("Turn off notes", systemImage: "xmark.bin", role: .destructive) { turningOff = true }
                    }
                } else if !book["orphans"].array.isEmpty {
                    ToolbarItem(placement: .primaryAction) {
                        Button("Turn on notes") { write("notes_on", ["enabled": true], "Turn on notes") }
                    }
                }
            }
        }
        .navigationTitle("Notes")
        .navigationSubtitle(store.name(place))
        .sheet(item: $editing) { draft in
            NoteEditor(draft: draft) { d in
                var fields: JSON = ["title": .string(d.title), "body": .string(d.body), "kind": .string(d.kind)]
                if let number = d.number { fields["number"] = .int(number) }
                write(d.number == nil ? "note_add" : "note_edit", fields, "Save the note")
            }
        }
        .confirmationDialog("Turn off notes?", isPresented: $turningOff) {
            Button("Delete all notes and turn off", role: .destructive) { write("notes_on", ["enabled": false], "Delete the project's notes") }
        } message: {
            Text("This deletes every note in the project.")
        }
    }

    private func write(_ op: String, _ fields: JSON, _ reason: String) {
        store.perform(place.host, place.body(op, fields), reason: reason) { store.replies[read] = $0 }
    }

    private func note(_ n: JSON) -> some View {
        let number: JSON = ["number": n["number"]]
        let status = n["status"].string
        func set(_ status: String) {
            var fields = number
            fields["status"] = .string(status)
            write("note_status", fields, "Change the note")
        }
        return DisclosureGroup {
            if let body = n["body"].filled { MarkdownView(body) }
            if let done = n["resolution"].filled { Label(done, systemImage: "checkmark").font(.footnote) }
            if let thread = n["work_thread"].filled, let title = n["work_thread_title"].filled {
                NavigationLink(title, value: Route.thread(host: place.host, id: thread))
            }
            if status != "done" {
                Button("Start a thread on this", systemImage: "play") { write("note_work", number, "Start a thread on the note") }
                Button("Mark as done", systemImage: "checkmark") { set("done") }
            } else {
                Button("Reopen", systemImage: "arrow.uturn.backward") { set("open") }
            }
        } label: {
            VStack(alignment: .leading, spacing: 4) {
                Text(n["title"].string)
                HStack {
                    Pill(Format.label(n["kind"].string))
                    Pill(Format.label(status), Tone(status == "open" ? "" : status))
                    Text("#\(n["number"].int ?? 0)").font(.caption).foregroundStyle(.secondary)
                }
            }
        }
        .swipeActions {
            Button("Delete", systemImage: "trash", role: .destructive) { write("note_delete", number, "Delete the note") }
            Button("Edit", systemImage: "pencil") {
                editing = Draft(number: n["number"].int, title: n["title"].string, body: n["body"].string, kind: n["kind"].string)
            }
        }
    }

    @ViewBuilder private func orphans(_ books: [JSON]) -> some View {
        if !books.isEmpty {
            Section("From removed projects") {
                ForEach(books, id: \.self) { book in
                    LabeledContent(book["name"].string, value: "\(book["notes"].int ?? 0) notes")
                        .swipeActions {
                            Button("Delete", systemImage: "trash", role: .destructive) { write("notes_discard", ["from": book["id"]], "Delete the notes") }
                            Button("Move here", systemImage: "tray.and.arrow.down") { write("notes_adopt", ["from": book["id"]], "Move the notes") }
                        }
                }
            }
        }
    }
}

private struct NoteEditor: View {
    @Environment(\.dismiss) private var dismiss
    @State var draft: NotesView.Draft
    let save: (NotesView.Draft) -> Void

    var body: some View {
        NavigationStack {
            Form {
                TextField("Title", text: $draft.title)
                Picker("Kind", selection: $draft.kind) {
                    ForEach(["deferred", "bug", "idea", "question"], id: \.self) { Text(Format.label($0)).tag($0) }
                }
                TextField("What, why and where", text: $draft.body, axis: .vertical).lineLimit(6...)
            }
            .navigationTitle(draft.number == nil ? "New note" : "Edit note")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel", role: .cancel) { dismiss() } }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Save", role: .confirm) {
                        dismiss()
                        save(draft)
                    }
                    .disabled(draft.title.trimmingCharacters(in: .whitespaces).isEmpty)
                }
            }
        }
    }
}

/// Pull requests and patches the project sent to other repositories.
struct TrackedView: View {
    @Environment(Store.self) private var store
    @Environment(\.openURL) private var openURL
    let place: Place
    @State private var adding = false
    @State private var noting: JSON?

    private var read: Read { Read(host: place.host, body: place.body("tracked")) }

    var body: some View {
        Load(place.host, place.body("tracked")) { reply in
            List {
                ForEach(reply["prs"].array, id: \.["url"]) { pr in
                    Button { URL(string: pr["url"].string).map { openURL($0) } } label: {
                        VStack(alignment: .leading, spacing: 4) {
                            Text(pr["title"].filled ?? pr["url"].string).foregroundStyle(Color.primary)
                            Text(pr["reference"].string).font(.caption).foregroundStyle(.secondary)
                            HStack {
                                Pill(pr["status_label"].string, Tone(pr["status"].string))
                                if pr["checks"].string != "none" { Pill(pr["checks_label"].string, Tone(pr["checks"].string)) }
                                if pr["review"].string != "none" { Pill(pr["review_label"].string, Tone(pr["review"].string)) }
                            }
                            if let note = pr["note"].filled { Text(note).font(.footnote).foregroundStyle(.secondary) }
                        }
                    }
                    .contextMenu { actions(pr) }
                    .swipeActions { Button("Stop tracking", systemImage: "trash", role: .destructive) { write("untrack", ["url": pr["url"]], "Stop tracking") } }
                }
            }
            .overlay {
                if reply["prs"].array.isEmpty {
                    ContentUnavailableView("Nothing tracked", systemImage: "arrow.up.forward.square", description: Text("Pull requests sent to other repositories show here."))
                }
            }
        }
        .navigationTitle("Other repositories")
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            Button("Check now", systemImage: "arrow.clockwise") {
                Task {
                    do { store.replies[read] = try await store.read(Read(host: place.host, body: place.body("tracked_refresh"))) }
                    catch is CancellationError {} catch { store.problem = error.localizedDescription }
                }
            }
            Button("Track a pull request", systemImage: "plus") { adding = true }
        }
        .sheet(isPresented: $adding) {
            TextSheet(title: "Track a pull request", prompt: "Its web address", action: "Track") { write("track", ["url": .string($0)], "Track a pull request") }
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled()
        }
        .sheet(isPresented: Binding { noting != nil } set: { if !$0 { noting = nil } }) {
            let pr = noting ?? .null
            TextSheet(title: "Note", prompt: "What it's for", action: "Save", allowsEmpty: true, text: pr["note"].string) {
                write("tracked_note", ["url": pr["url"], "text": .string($0)], "Save the note")
            }
        }
    }

    private func write(_ op: String, _ fields: JSON, _ reason: String) {
        store.perform(place.host, place.body(op, fields), reason: reason) { store.replies[read] = $0 }
    }

    @ViewBuilder private func actions(_ pr: JSON) -> some View {
        Menu("Set status") {
            ForEach(["open", "draft", "merged", "closed"], id: \.self) { status in
                Button(Format.label(status)) { write("tracked_status", ["url": pr["url"], "status": .string(status)], "Change the status") }
            }
        }
        Button("Edit note", systemImage: "pencil") { noting = pr }
        if let thread = pr["thread"].filled, pr["thread_title"].filled != nil {
            Button("Open its thread", systemImage: "bubble.left") { store.show(.thread(host: place.host, id: thread)) }
        }
    }
}
