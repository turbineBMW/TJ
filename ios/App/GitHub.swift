import SwiftUI
import TJCore

struct GitHubView: View {
    @Environment(Store.self) private var store
    let place: Place
    @State private var page = "pulls"
    @State private var pulls = "open"
    @State private var runs = "all"
    @State private var switching = false

    private var read: Read { Read(host: place.host, body: place.body("gh")) }

    var body: some View {
        Load(place.host, place.body("gh")) { repo in
            VStack(spacing: 0) {
                Picker("Page", selection: $page) {
                    Text("Pull requests").tag("pulls")
                    Text("Actions").tag("runs")
                }
                .pickerStyle(.segmented)
                .padding(.horizontal)
                .padding(.bottom, 8)
                if page == "pulls" { pullList } else { runList }
            }
            .navigationTitle(repo["repo"].string)
            .navigationSubtitle(subtitle(repo["local"]))
            .toolbar {
                ToolbarItem { filter }
                ToolbarItem { menu(repo) }
            }
            .sheet(isPresented: $switching) { BranchPicker(branches: repo["branches"].array) { git("git_switch", ["branch": $0["name"], "remote_only": $0["remote_only"]], "Switch branch") } }
        }
        .navigationBarTitleDisplayMode(.inline)
    }

    private func subtitle(_ local: JSON) -> String {
        var parts = [local["branch"].filled ?? "No branch"]
        if let n = local["ahead"].int, n > 0 { parts.append("↑\(n)") }
        if let n = local["behind"].int, n > 0 { parts.append("↓\(n)") }
        return parts.joined(separator: " ")
    }

    @ViewBuilder private var filter: some View {
        Menu("Filter", systemImage: "line.3.horizontal.decrease") {
            if page == "pulls" {
                Picker("Show", selection: $pulls) { ForEach(["open", "merged", "closed"], id: \.self) { Text(Format.label($0)).tag($0) } }
            } else {
                Picker("Show", selection: $runs) { ForEach(["all", "running", "failed"], id: \.self) { Text(Format.label($0)).tag($0) } }
            }
        }
    }

    private func menu(_ repo: JSON) -> some View {
        Menu("Repository", systemImage: "ellipsis") {
            Section {
                Button("Pull", systemImage: "arrow.down") { git("git_pull", [:], "Pull") }
                Button("Push", systemImage: "arrow.up") { git("git_push", [:], "Push") }
                Button("Fetch", systemImage: "arrow.clockwise") { git("git_fetch", [:], "Fetch") }
                Button("Switch branch", systemImage: "arrow.triangle.branch") { switching = true }
            }
            Picker(
                "Account", systemImage: "person",
                selection: Binding { repo["chosen"].string } set: { git("gh_account", ["login": $0.isEmpty ? nil : .string($0)], "Change the account") }
            ) {
                Text("Automatic (\(repo["account"].string))").tag("")
                ForEach(repo["accounts"].array, id: \.self) { Text($0.string).tag($0.string) }
            }
            .pickerStyle(.menu)
            if let url = URL(string: repo["url"].string) { Link(destination: url) { Label("Open on GitHub", systemImage: "safari") } }
        }
    }

    private func git(_ op: String, _ fields: JSON, _ reason: String) {
        store.perform(place.host, place.body(op, fields), reason: reason) { reply in
            Task {
                // An account change answers with the repository; the others with a message.
                if !reply["repo"].isNull { store.replies[read] = reply } else if let fresh = try? await store.read(read) { store.replies[read] = fresh }
            }
        }
    }

    private var pullList: some View {
        Load(place.host, place.body("pulls", ["filter": .string(pulls)])) { reply in
            List(reply["prs"].array, id: \.["number"]) { pr in
                NavigationLink(value: Route.pull(place, pr["number"].int ?? 0)) {
                    VStack(alignment: .leading, spacing: 4) {
                        Text(pr["title"].string)
                        Text("#\(pr["number"].int ?? 0) by \(pr["author"].string), \(ago(pr["updated_at"].string))").font(.caption).foregroundStyle(.secondary)
                        PullPills(pr: pr)
                    }
                }
            }
            .overlay { if reply["prs"].array.isEmpty { ContentUnavailableView("No \(pulls) pull requests", systemImage: "arrow.triangle.pull") } }
        }
    }

    private var runList: some View {
        Load(place.host, place.body("runs", ["filter": .string(runs)]), every: { $0["runs"].array.contains { $0["active"].bool } ? 10 : nil }) { reply in
            List(reply["runs"].array, id: \.["id"]) { run in
                NavigationLink(value: Route.run(place, run)) {
                    Label {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(run["title"].string)
                            Text("\(run["workflow"].string) on \(run["branch"].string), \(ago(run["started_at"].string))").font(.caption).foregroundStyle(.secondary)
                        }
                    } icon: {
                        StateIcon(state: run)
                    }
                }
            }
            .overlay { if reply["runs"].array.isEmpty { ContentUnavailableView("No runs", systemImage: "play.circle") } }
        }
    }
}

/// The mark of a run, job, step or check.
private struct StateIcon: View {
    let state: JSON
    var body: some View {
        let tone = Tone(state["state"].string)
        Image(systemName: tone.symbol)
            .foregroundStyle(tone.color)
            .accessibilityLabel(state["state_label"].filled ?? state["status"].filled ?? state["state"].string)
    }
}

private struct PullPills: View {
    let pr: JSON
    var body: some View {
        HStack {
            Pill(Format.label(pr["state"].string), Tone(pr["state"].string))
            if pr["checks_state"].string != "none" { Pill("Checks \(pr["checks_state"].string)", Tone(pr["checks_state"].string)) }
            if let review = pr["review_decision"].filled { Pill(Format.label(review), Tone(review)) }
            Text("+\(pr["additions"].int ?? 0) −\(pr["deletions"].int ?? 0)").font(.caption).foregroundStyle(.secondary)
        }
    }
}

private struct BranchPicker: View {
    @Environment(\.dismiss) private var dismiss
    let branches: [JSON]
    let pick: (JSON) -> Void
    @State private var text = ""

    var body: some View {
        NavigationStack {
            List(branches.filter { text.isEmpty || $0["name"].string.localizedStandardContains(text) }, id: \.self) { branch in
                Button {
                    dismiss()
                    pick(branch)
                } label: {
                    HStack {
                        Text(branch["name"].string)
                        Spacer()
                        if branch["remote_only"].bool { Pill("Remote") }
                        if branch["current"].bool { Image(systemName: "checkmark") }
                    }
                }
                .disabled(branch["current"].bool)
            }
            .tint(.primary)
            .searchable(text: $text)
            .navigationTitle("Switch branch")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { ToolbarItem(placement: .cancellationAction) { Button("Cancel", role: .cancel) { dismiss() } } }
        }
    }
}

struct PullView: View {
    @Environment(Store.self) private var store
    let place: Place
    let number: Int
    @State private var page = "talk"
    @State private var target: Target?
    @State private var sheet: Sheet?

    enum Sheet: Identifiable {
        case comment, close, merge
        case review(String)
        case reply(JSON)
        case fix(JSON)
        var id: String { String(describing: self) }
    }

    private var body_: JSON { place.body("pull", ["number": .int(number)]) }
    private var read: Read { Read(host: place.host, body: body_) }
    private var drafts: [LineComment] { store.comments[read] ?? [] }

    var body: some View {
        Load(place.host, body_, every: { $0["pr"]["checks_state"].string == "pending" ? 20 : nil }) { d in
            List {
                Section {
                    VStack(alignment: .leading, spacing: 6) {
                        Text(d["pr"]["title"].string).font(.title3.bold())
                        Text("\(d["pr"]["author"].string) wants to merge \(d["pr"]["head"].string) into \(d["pr"]["base"].string)")
                            .font(.subheadline).foregroundStyle(.secondary)
                        PullPills(pr: d["pr"])
                    }
                    Picker("Page", selection: $page) {
                        Text("Conversation").tag("talk")
                        Text("Files (\(d["files"].array.count))").tag("files")
                        Text("Commits").tag("commits")
                    }
                    .pickerStyle(.segmented)
                }
                switch page {
                case "files": files(d)
                case "commits": commits(d)
                default: conversation(d)
                }
            }
            .toolbar {
                ToolbarItem { reviewMenu(d) }
                ToolbarItem { menu(d) }
            }
            .safeAreaBar(edge: .bottom) {
                if d["pr"]["state"].string == "open" {
                    Button { sheet = .merge } label: { Label("Merge", systemImage: "arrow.triangle.merge").frame(maxWidth: .infinity) }
                        .buttonStyle(.glassProminent)
                        .controlSize(.large)
                        .disabled(d["mergeable"].string == "CONFLICTING")
                        .padding(.horizontal)
                        .padding(.bottom, 8)
                }
            }
            .sheet(item: $sheet) { sheetView($0, d) }
        }
        .toolbarVisibility(.hidden, for: .tabBar)
        .navigationTitle("#\(number)")
        .navigationBarTitleDisplayMode(.inline)
        .sheet(item: $target) { CommentSheet(target: $0, read: read) }
    }

    // MARK: Writing

    private func write(_ op: String, _ fields: JSON, _ reason: String, then: @escaping () -> Void = {}) {
        var fields = fields
        fields["number"] = .int(number)
        store.perform(place.host, place.body(op, fields), reason: reason) { _ in
            then()
            Task { if let fresh = try? await store.read(read) { store.replies[read] = fresh } }
        }
    }

    @ViewBuilder private func sheetView(_ sheet: Sheet, _ d: JSON) -> some View {
        switch sheet {
        case .comment:
            TextSheet(title: "Comment", prompt: "Comment", action: "Post") { write("pr_comment", ["text": .string($0)], "Post a comment") }
        case .close:
            TextSheet(title: "Close #\(number)", prompt: "Comment (optional)", action: "Close", allowsEmpty: true) {
                write("pr_open", ["open": false, "text": .string($0)], "Close the pull request")
            }
        case .reply(let thread):
            TextSheet(title: "Reply", prompt: "Reply", action: "Post") { write("pr_reply", ["to": thread["root"], "text": .string($0)], "Post a reply") }
        case .review(let event):
            let needsText = event != "approve" && drafts.isEmpty
            TextSheet(title: Self.reviews.first { $0.0 == event }?.1 ?? "Review", prompt: needsText ? "Review" : "Review (optional)", action: "Send", allowsEmpty: !needsText) {
                write(
                    "pr_review",
                    ["event": .string(event), "text": .string($0), "drafts": .array(drafts.map(\.json)), "sha": d["head_sha"]], "Send a review"
                ) { store.comments[read] = nil }
            }
        case .merge:
            MergeSheet(detail: d, repo: store.replies[Read(host: place.host, body: place.body("gh"))] ?? .null) { method, delete, tidy in
                write(
                    "pr_merge",
                    ["method": .string(method), "delete_branch": .bool(delete), "tidy": .bool(tidy), "sha": d["head_sha"]],
                    "Merge pull request #\(number)")
            }
        case .fix(let what):
            AgentPicker(place: place, title: "Send to agent") { thread, agent in
                var fields = what
                fields["to"] = .string(thread)
                if let agent { fields["agent"] = .string(agent) }
                write("fix", fields, "Send feedback to an agent")
            }
        }
    }

    private static let reviews = [("comment", "Comment"), ("approve", "Approve"), ("request_changes", "Request changes")]

    private func reviewMenu(_ d: JSON) -> some View {
        Menu("Review", systemImage: "text.bubble") {
            Button("Add a comment", systemImage: "bubble.left") { sheet = .comment }
            Section(drafts.isEmpty ? "Review" : "Review with \(drafts.count) line comments") {
                ForEach(Self.reviews, id: \.0) { event, title in
                    // GitHub refuses a verdict on your own pull request.
                    Button(title) { sheet = .review(event) }.disabled(event != "comment" && d["me"].string == d["pr"]["author"].string)
                }
            }
        }
    }

    private func menu(_ d: JSON) -> some View {
        let state = d["pr"]["state"].string
        return Menu("Pull request", systemImage: "ellipsis") {
            Button("Send feedback to agent", systemImage: "paperplane") { sheet = .fix(["kind": "feedback"]) }
            Button("Check out", systemImage: "arrow.down.to.line") { write("pr_checkout", [:], "Check out the branch") }.disabled(d["checked_out"].bool)
            if state == "draft" { Button("Ready for review", systemImage: "eye") { write("pr_ready", [:], "Mark as ready") } }
            if let behind = d["behind_by"].int, behind > 0, state == "open" || state == "draft" {
                Button("Update branch (\(behind) behind)", systemImage: "arrow.clockwise") { write("pr_update_branch", ["sha": d["head_sha"]], "Update the branch") }
            }
            if let url = URL(string: d["pr"]["url"].string) {
                ShareLink(item: url)
                Link(destination: url) { Label("Open on GitHub", systemImage: "safari") }
            }
            if state == "open" || state == "draft" {
                Button("Close", systemImage: "xmark", role: .destructive) { sheet = .close }
            } else if state == "closed" {
                Button("Reopen", systemImage: "arrow.uturn.backward") { write("pr_open", ["open": true], "Reopen the pull request") }
            }
        }
    }

    // MARK: Pages

    @ViewBuilder private func conversation(_ d: JSON) -> some View {
        Section { MarkdownView(d["body"].filled ?? "No description.") }
        let checks = d["pr"]["checks"].array
        if !checks.isEmpty {
            Section {
                DisclosureGroup("\(checks.count) checks") {
                    ForEach(checks, id: \.self) { check in
                        let row = Label { Text(check["name"].string) } icon: { StateIcon(state: check) }
                        if let url = check["url"].filled.flatMap(URL.init(string:)) { Link(destination: url) { row } } else { row }
                    }
                }
            }
        }
        ForEach(d["timeline"].array, id: \.["index"]) { item in
            Section {
                HStack {
                    Text(item["author"].string).font(.subheadline.bold())
                    if let review = item["review"].filled { Pill(Format.label(review), Tone(review)) }
                    Spacer()
                    Text(ago(item["at"].string)).font(.caption).foregroundStyle(.secondary)
                }
                if let body = item["body"].filled { MarkdownView(body) }
                if !item["review"].isNull, item["body"].filled != nil {
                    Button("Send to agent", systemImage: "paperplane") { sheet = .fix(["kind": "review", "index": item["index"]]) }
                }
            }
        }
        ForEach(d["threads"].array, id: \.["root"]) { thread($0) }
    }

    private func thread(_ t: JSON) -> some View {
        Section {
            DisclosureGroup {
                PatchView(lines: DiffLine.parse(t["diff_hunk"].string).suffix(8))
                ForEach(t["comments"].array, id: \.["id"]) { c in
                    VStack(alignment: .leading, spacing: 4) {
                        Text("\(c["author"].string) \(ago(c["at"].string))").font(.caption).foregroundStyle(.secondary)
                        MarkdownView(c["body"].string)
                    }
                }
                Button("Reply", systemImage: "arrowshape.turn.up.left") { sheet = .reply(t) }
                if let node = t["node"].filled {
                    Button(t["resolved"].bool ? "Reopen conversation" : "Resolve", systemImage: "checkmark.bubble") {
                        write("pr_resolve", ["thread": .string(node), "resolved": .bool(!t["resolved"].bool)], "Change the conversation")
                    }
                }
                Button("Send to agent", systemImage: "paperplane") { sheet = .fix(["kind": "thread", "root": t["root"]]) }
            } label: {
                VStack(alignment: .leading, spacing: 4) {
                    Text(t["path"].string + (t["line"].int.map { ":\($0)" } ?? "")).font(.caption.monospaced()).lineLimit(1).truncationMode(.head)
                    Text(t["comments"].array.first?["body"].string ?? "").lineLimit(2)
                    if t["resolved"].bool { Pill("Resolved", .done) }
                }
            }
        }
    }

    @ViewBuilder private func files(_ d: JSON) -> some View {
        CommentList(read: read)
        Section {
            ForEach(d["files"].array, id: \.["path"]) { file in
                let path = file["path"].string
                FilePatch(
                    path: path, detail: "\(Format.label(file["kind"].string)), +\(file["additions"].int ?? 0) −\(file["deletions"].int ?? 0)",
                    patch: file["patch"].string, comments: drafts.filter { $0.path == path }
                ) { line in
                    if let t = line.target { target = Target(path: path, side: t.side, line: t.line, text: line.text) }
                }
            }
        } footer: {
            Text("Tap a line to comment on it. Comments go out with your next review.")
        }
    }

    private func commits(_ d: JSON) -> some View {
        ForEach(d["commits"].array, id: \.["sha"]) { c in
            VStack(alignment: .leading, spacing: 2) {
                Text(c["headline"].string)
                Text("\(c["sha"].string.prefix(7)) by \(c["author"].string), \(ago(c["at"].string))").font(.caption).foregroundStyle(.secondary)
            }
        }
    }
}

private struct MergeSheet: View {
    @Environment(\.dismiss) private var dismiss
    let detail: JSON
    let repo: JSON
    let merge: (String, Bool, Bool) -> Void
    @State private var method = ""
    @State private var delete = true
    @State private var tidy = true

    private var methods: [(String, String)] {
        [("squash", "Squash and merge"), ("merge", "Merge commit"), ("rebase", "Rebase and merge")].filter {
            repo["info"].isNull || repo["info"]["allow_\($0.0)"].bool
        }
    }

    var body: some View {
        NavigationStack {
            Form {
                Picker("Method", selection: $method) { ForEach(methods, id: \.0) { Text($0.1).tag($0.0) } }.pickerStyle(.inline)
                Section {
                    Toggle("Delete the branch", isOn: $delete)
                    Toggle("Tidy up the local checkout", isOn: $tidy)
                } footer: {
                    if let note = detail["stacked_notes"][method].filled { Text(note) }
                }
                let checks = detail["pr"]["checks_state"].string
                if checks == "failing" || checks == "pending" {
                    Label("Checks are \(checks).", systemImage: "exclamationmark.triangle").foregroundStyle(.orange)
                }
            }
            .navigationTitle("Merge #\(detail["pr"]["number"].int ?? 0)")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .cancellationAction) { Button("Cancel", role: .cancel) { dismiss() } }
                ToolbarItem(placement: .confirmationAction) {
                    Button("Merge", role: .confirm) {
                        dismiss()
                        merge(method, delete, tidy)
                    }
                    .disabled(method.isEmpty)
                }
            }
        }
        .presentationDetents([.medium, .large])
        .onAppear {
            method = repo["merge_method"].filled ?? methods.first?.0 ?? "squash"
            tidy = repo["pull_after_merge"].isNull || repo["pull_after_merge"].bool
        }
    }
}

struct RunView: View {
    @Environment(Store.self) private var store
    let place: Place
    let run: JSON
    @State private var fixing = false

    var body: some View {
        let fields: JSON = ["run": run["id"]]
        Load(place.host, place.body("jobs", fields), every: { $0["jobs"].array.contains { ["running", "queued"].contains($0["state"].string) } ? 5 : nil }) { reply in
            let jobs = reply["jobs"].array
            List {
                ForEach(jobs, id: \.["id"]) { job in
                    Section {
                        NavigationLink(value: Route.log(place, run: run["id"].int ?? 0, job: job)) {
                            Label {
                                VStack(alignment: .leading) {
                                    Text(job["name"].string)
                                    Text(Format.duration(from: job["started_at"].string, to: job["completed_at"].string) ?? job["state_label"].string)
                                        .font(.caption).foregroundStyle(.secondary)
                                }
                            } icon: {
                                StateIcon(state: job)
                            }
                        }
                        DisclosureGroup("\(job["steps"].array.count) steps") {
                            ForEach(Array(job["steps"].array.enumerated()), id: \.offset) { _, step in
                                Label { Text(step["name"].string).font(.subheadline) } icon: { StateIcon(state: step) }
                            }
                        }
                    }
                }
            }
            .toolbar {
                Menu("Run", systemImage: "ellipsis") {
                    if jobs.contains(where: { $0["state"].string == "failed" }) {
                        Button("Send failed jobs to agent", systemImage: "paperplane") { fixing = true }
                        Button("Rerun failed jobs", systemImage: "arrow.clockwise") { write("run_rerun", ["failed_only": true], "Rerun failed jobs") }
                    }
                    Button("Rerun all", systemImage: "arrow.clockwise") { write("run_rerun", ["failed_only": false], "Rerun the workflow") }
                    if jobs.contains(where: { ["running", "queued"].contains($0["state"].string) }) {
                        Button("Cancel run", systemImage: "stop", role: .destructive) { write("run_cancel", [:], "Cancel the run") }
                    }
                    if let url = URL(string: run["url"].string) { Link(destination: url) { Label("Open on GitHub", systemImage: "safari") } }
                }
            }
        }
        .navigationTitle(run["workflow"].string)
        .navigationSubtitle(run["branch"].string)
        .navigationBarTitleDisplayMode(.inline)
        .sheet(isPresented: $fixing) { FixPicker(place: place, fields: ["kind": "run", "run": run["id"]]) }
    }

    private func write(_ op: String, _ fields: JSON, _ reason: String) {
        var fields = fields
        fields["run"] = run["id"]
        store.perform(place.host, place.body(op, fields), reason: reason)
    }
}

private struct FixPicker: View {
    @Environment(Store.self) private var store
    let place: Place
    let fields: JSON

    var body: some View {
        AgentPicker(place: place, title: "Send to agent") { thread, agent in
            var body = place.body("fix", fields)
            body["to"] = .string(thread)
            if let agent { body["agent"] = .string(agent) }
            store.perform(place.host, body, reason: "Send the failure to an agent")
        }
    }
}

struct LogView: View {
    let place: Place
    let run: Int
    let job: JSON
    @State private var fixing = false

    var body: some View {
        Load(place.host, place.body("log", ["job": job["id"]])) { reply in
            ScrollView([.vertical, .horizontal]) {
                LazyVStack(alignment: .leading, spacing: 1) {
                    ForEach(Array(reply["lines"].array.enumerated()), id: \.offset) { _, line in
                        Text(line.string).foregroundStyle(line.string.localizedStandardContains("error") ? .red : .primary).fixedSize()
                    }
                }
                .font(.caption2.monospaced())
                .padding()
            }
            .defaultScrollAnchor(.bottomLeading)
        }
        .navigationTitle(job["name"].string)
        .navigationBarTitleDisplayMode(.inline)
        .toolbar { if job["state"].string == "failed" { Button("Send to agent", systemImage: "paperplane") { fixing = true } } }
        .sheet(isPresented: $fixing) { FixPicker(place: place, fields: ["kind": "job", "run": .int(run), "job": job["id"]]) }
    }
}
