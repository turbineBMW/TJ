import SwiftUI
import TJCore

struct InboxView: View {
    @Environment(Store.self) private var store
    @State private var only: String?

    private struct Entry: Identifiable {
        let host: HostState, project: Project, thread: ThreadSummary
        var id: String { host.address + thread.id }
        var route: Route { .thread(host: host.address, id: thread.id) }
    }

    private var entries: [Entry] {
        store.hosts.filter { only == nil || $0.address == only }.flatMap { host in
            host.projects.flatMap { project in
                project.threads.filter { !$0.archived }.map { Entry(host: host, project: project, thread: $0) }
            }
        }
    }

    var body: some View {
        let entries = entries
        let waiting = entries.filter { $0.thread.event?.waiting == true }
        let running = entries.filter { $0.thread.busy && $0.thread.event?.waiting != true }
        let ended = entries.filter {
            !$0.thread.busy && $0.thread.event.map { !$0.waiting && !store.seen.contains($0.key) } == true
        }
        List {
            group("Waiting for you", waiting)
            group("Working", running)
            group("Finished", ended)
        }
        .overlay {
            if store.hosts.isEmpty {
                ContentUnavailableView {
                    Label("Pair a computer", systemImage: "desktopcomputer")
                } description: {
                    Text("TJ on your phone works with the sessions on your computers.")
                } actions: {
                    Button("Pair a computer") { store.showsPairing = true }.buttonStyle(.glassProminent)
                }
            } else if waiting.isEmpty && running.isEmpty && ended.isEmpty {
                ContentUnavailableView("All caught up", systemImage: "tray", description: Text("Threads that work, finish or need you show here."))
            }
        }
        .navigationTitle("Inbox")
        .refreshable { await store.refreshAll() }
        .toolbar {
            if store.hosts.count > 1 {
                Menu("Computer", systemImage: "line.3.horizontal.decrease") {
                    Picker("Computer", selection: $only) {
                        Text("All computers").tag(String?.none)
                        ForEach(store.hosts, id: \.address) { Text($0.name).tag(Optional($0.address)) }
                    }
                }
            }
        }
    }

    @ViewBuilder private func group(_ title: String, _ entries: [Entry]) -> some View {
        if !entries.isEmpty {
            Section(title) {
                ForEach(entries) { entry in
                    NavigationLink(value: entry.route) {
                        ThreadRow(
                            thread: entry.thread,
                            place: entry.project.name + (store.hosts.count > 1 ? " on \(entry.host.name)" : ""), unseen: true
                        )
                    }
                    .swipeActions {
                        if entry.thread.event?.waiting == false {
                            Button("Mark as seen", systemImage: "checkmark") { store.markSeen(entry.host.address, entry.thread.id) }
                        }
                    }
                }
            }
        }
    }
}

struct ProjectsView: View {
    @Environment(Store.self) private var store
    @State private var adding: String?

    var body: some View {
        List {
            ForEach(store.hosts, id: \.address) { host in
                Section {
                    ForEach(host.projects) { project in
                        NavigationLink(value: Route.project(host: host.address, id: project.id)) {
                            LabeledContent {
                                if project.threads.contains(where: \.busy) { ProgressView() }
                            } label: {
                                Label(project.name, systemImage: "folder")
                            }
                        }
                    }
                } header: {
                    HStack {
                        Text(host.name)
                        if !host.online { Pill("Offline", .bad) }
                    }
                }
            }
        }
        .overlay { if store.hosts.isEmpty { ContentUnavailableView("No computers paired", systemImage: "folder") } }
        .navigationTitle("Projects")
        .refreshable { await store.refreshAll() }
        .toolbar {
            if store.hosts.count == 1, let host = store.hosts.first {
                Button("Add project", systemImage: "plus") { adding = host.address }
            } else if !store.hosts.isEmpty {
                Menu("Add project", systemImage: "plus") {
                    ForEach(store.hosts, id: \.address) { host in Button("On \(host.name)") { adding = host.address } }
                }
            }
        }
        .sheet(isPresented: Binding { adding != nil } set: { if !$0 { adding = nil } }) {
            let host = adding ?? ""
            TextSheet(title: "Add project", prompt: "Folder on the computer, such as ~/Projects/app", action: "Add") { path in
                store.perform(host, ["op": "add", "text": .string(path)], reason: "Add a project")
            }
            .textInputAutocapitalization(.never)
            .autocorrectionDisabled()
        }
    }
}

struct ProjectView: View {
    @Environment(Store.self) private var store
    let place: Place

    var body: some View {
        let project = store.host(place.host)?.project(place.project)
        List {
            Section {
                NavigationLink(value: Route.changes(place)) { Label("Changes", systemImage: "plus.forwardslash.minus") }
                NavigationLink(value: Route.github(place)) { Label("GitHub", systemImage: "arrow.triangle.pull") }
                NavigationLink(value: Route.terminal(place)) { Label("Terminal", systemImage: "terminal") }
                NavigationLink(value: Route.notes(place)) { Label("Notes", systemImage: "note.text") }
                NavigationLink(value: Route.tracked(place)) { Label("Other repositories", systemImage: "arrow.up.forward.square") }
            }
            threads("Threads", project?.threads.filter { !$0.archived } ?? [])
            threads("Archived", project?.threads.filter(\.archived) ?? [])
        }
        .navigationTitle(project?.name ?? "Project")
        .refreshable { await store.refresh(place.host) }
        .toolbar {
            Menu("New thread", systemImage: "square.and.pencil") {
                ForEach(agents, id: \.self) { agent in Button("With \(agent)") { start(agent) } }
            } primaryAction: {
                start(nil)
            }
            .disabled(store.host(place.host)?.online != true)
        }
    }

    private func start(_ agent: String?) {
        store.perform(place.host, place.body("new", agent.map { ["agent": .string($0)] } ?? [:]), reason: "Start a thread")
    }

    @ViewBuilder private func threads(_ title: String, _ threads: [ThreadSummary]) -> some View {
        if !threads.isEmpty {
            Section(title) {
                ForEach(threads) { thread in
                    NavigationLink(value: Route.thread(host: place.host, id: thread.id)) {
                        ThreadRow(thread: thread, unseen: thread.event.map { !store.seen.contains($0.key) } ?? false)
                    }
                    .swipeActions {
                        Button(thread.archived ? "Restore" : "Archive", systemImage: thread.archived ? "tray.and.arrow.up" : "archivebox") {
                            store.perform(
                                place.host, ["op": "archive", "thread": .string(thread.id), "archived": .bool(!thread.archived)],
                                reason: thread.archived ? "Restore a thread" : "Archive a thread")
                        }
                    }
                }
            }
        }
    }
}

struct SearchView: View {
    @Environment(Store.self) private var store
    @State private var text = ""

    var body: some View {
        List {
            if !text.isEmpty {
                ForEach(store.hosts, id: \.address) { host in
                    let projects = host.projects.filter { matches($0.name) }
                    let threads = host.projects.flatMap { p in p.threads.filter { matches($0.title) }.map { (p, $0) } }
                    if !projects.isEmpty || !threads.isEmpty {
                        Section(host.name) {
                            ForEach(projects) { project in
                                NavigationLink(value: Route.project(host: host.address, id: project.id)) {
                                    Label(project.name, systemImage: "folder")
                                }
                            }
                            ForEach(threads, id: \.1.id) { project, thread in
                                NavigationLink(value: Route.thread(host: host.address, id: thread.id)) {
                                    ThreadRow(thread: thread, place: project.name)
                                }
                            }
                        }
                    }
                }
            }
        }
        .overlay {
            if text.isEmpty { ContentUnavailableView("Find a thread or project", systemImage: "magnifyingglass") }
        }
        .navigationTitle("Search")
        .searchable(text: $text, prompt: "Threads and projects")
    }

    private func matches(_ name: String) -> Bool { name.localizedStandardContains(text) }
}
