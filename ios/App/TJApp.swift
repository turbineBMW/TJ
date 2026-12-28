import SwiftUI
import TJCore
import UserNotifications

@main
struct TJApp: App {
    @State private var store: Store
    @Environment(\.scenePhase) private var phase
    private let taps: NotificationTaps

    init() {
        let store = Store()
        taps = NotificationTaps(store)
        UNUserNotificationCenter.current().delegate = taps
        _store = State(initialValue: store)
    }

    var body: some Scene {
        WindowGroup {
            RootView()
                .environment(store)
                .onOpenURL { store.open($0) }
                .task(id: phase == .active) { if phase == .active { await store.watch() } }
        }
        .onChange(of: phase) {
            guard phase == .background else { return }
            store.gate.close()
            store.save()
            Store.scheduleRefresh()
        }
        .backgroundTask(.appRefresh(Store.refreshTask)) {
            await Store.scheduleRefresh()
            await store.refreshAll(background: true)
            await store.save()
        }
    }
}

struct RootView: View {
    @Environment(Store.self) private var store

    private var waiting: Int {
        store.hosts.flatMap(\.threads).count { $0.event?.waiting == true && !$0.archived }
    }

    var body: some View {
        @Bindable var store = store
        TabView(selection: $store.section) {
            Tab("Inbox", systemImage: "tray", value: Area.inbox) { Stack(section: .inbox) { InboxView() } }
                .badge(waiting)
            Tab("Projects", systemImage: "folder", value: Area.projects) { Stack(section: .projects) { ProjectsView() } }
            Tab("Computers", systemImage: "desktopcomputer", value: Area.computers) {
                Stack(section: .computers) { ComputersView() }
            }
            Tab(value: Area.search, role: .search) { Stack(section: .search) { SearchView() } }
        }
        .tabViewStyle(.sidebarAdaptable)
        .tabBarMinimizeBehavior(.onScrollDown)
        .overlay(alignment: .top) { NoticeView() }
        .sheet(isPresented: $store.showsPairing, onDismiss: { store.pairing = nil }) { PairView(link: store.pairing) }
        .alert("Something went wrong", isPresented: Binding { store.problem != nil } set: { if !$0 { store.problem = nil } }) {
        } message: {
            Text(store.problem ?? "")
        }
    }
}

/// A tab's own navigation, with every screen the app can open.
struct Stack<Root: View>: View {
    @Environment(Store.self) private var store
    let section: Area
    @ViewBuilder let root: Root

    var body: some View {
        NavigationStack(path: store.path(section)) {
            root.navigationDestination(for: Route.self) { route in
                switch route {
                case .thread(let host, let id): ThreadView(host: host, id: id).id(route)
                case .project(let host, let id): ProjectView(place: Place(host: host, project: id))
                case .changes(let place): ChangesView(place: place)
                case .github(let place): GitHubView(place: place)
                case .terminal(let place): TerminalView(place: place)
                case .notes(let place): NotesView(place: place)
                case .tracked(let place): TrackedView(place: place)
                case .pull(let place, let number): PullView(place: place, number: number)
                case .run(let place, let run): RunView(place: place, run: run)
                case .log(let place, let run, let job): LogView(place: place, run: run, job: job)
                }
            }
        }
    }
}

/// What the computer said about the last command.
private struct NoticeView: View {
    @Environment(Store.self) private var store

    var body: some View {
        ZStack {
            if let notice = store.notice {
                Label(notice, systemImage: "checkmark.circle")
                    .font(.subheadline)
                    .padding(.horizontal, 16)
                    .padding(.vertical, 10)
                    .glassEffect()
                    .padding(.horizontal)
                    .transition(.move(edge: .top).combined(with: .opacity))
                    .onTapGesture { store.notice = nil }
                    .task(id: notice) {
                        AccessibilityNotification.Announcement(notice).post()
                        try? await Task.sleep(for: .seconds(4))
                        if !Task.isCancelled { store.notice = nil }
                    }
            }
        }
        .animation(.smooth, value: store.notice)
    }
}
