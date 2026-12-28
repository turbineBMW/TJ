import BackgroundTasks
import SwiftUI
import TJCore
import UserNotifications

enum Route: Hashable {
    case thread(host: String, id: String)
    case project(host: String, id: String)
    case changes(Place)
    case github(Place)
    case terminal(Place)
    case notes(Place)
    case tracked(Place)
    case pull(Place, Int)
    case run(Place, JSON)
    case log(Place, run: Int, job: JSON)
}

/// A project on a computer.
struct Place: Hashable {
    let host: String
    let project: String

    func body(_ op: String, _ fields: JSON = [:]) -> JSON {
        var body = fields
        body["op"] = .string(op)
        body["project"] = .string(project)
        return body
    }
}

enum Area: Hashable { case inbox, projects, computers, search }

struct Read: Hashable {
    let host: String
    let body: JSON
}

@Observable
final class Store {
    static let refreshTask = "dev.turbinebmw.tj.refresh"

    private(set) var hosts: [HostState] = Vault.load()
    /// Event keys opened on this phone. Finished turns that were seen leave the inbox.
    private(set) var seen = Set(UserDefaults.standard.stringArray(forKey: "seen") ?? [])
    /// Unsent messages per thread, kept while the app runs.
    var drafts: [String: String] = [:]
    /// Line comments not sent yet, per diff.
    var comments: [Read: [LineComment]] = [:]
    /// The last reply to each read, so a screen opened again shows at once.
    var replies: [Read: JSON] = [:]

    var section = Area.inbox
    var paths: [Area: [Route]] = [:]
    var notice: String?
    var problem: String?
    var pairing: PairLink?
    var showsPairing = false
    /// The conversation on screen, which is polled most often.
    var open: Route?

    @ObservationIgnored let gate = Gate()
    @ObservationIgnored private var clients: [String: HostClient] = [:]
    @ObservationIgnored private var polled: [String: Date] = [:]
    @ObservationIgnored private var polling: Set<String> = []
    @ObservationIgnored private var sequence = 0
    @ObservationIgnored private var merged: [String: Int] = [:]
    @ObservationIgnored private var savedAt = Date.distantPast
    @ObservationIgnored private var foreground = false

    // MARK: Reading

    func host(_ address: String) -> HostState? { hosts.first { $0.address == address } }
    func name(_ place: Place) -> String { host(place.host)?.project(place.project)?.name ?? "Project" }

    private func client(_ address: String) throws -> HostClient {
        if let client = clients[address] { return client }
        guard let key = Vault.key(address), let client = HostClient(address: address, key: key) else {
            throw HostError(.rejected, "This phone has no key for the computer. Pair again.")
        }
        clients[address] = client
        return client
    }

    private func update(_ address: String, _ change: (inout HostState) -> Bool) {
        guard let i = hosts.firstIndex(where: { $0.address == address }) else { return }
        var next = hosts[i]
        let changed = change(&next)
        // An unchanged poll leaves the views alone.
        guard changed || next.last.map({ $0.timeIntervalSince(hosts[i].last ?? .distantPast) > 30 }) == true else { return }
        let alerts = HostAlert.between(hosts[i], next)
        hosts[i] = next
        Alerts.post(alerts, host: next, seen: seen, looking: foreground ? open : nil)
        if Date.now.timeIntervalSince(savedAt) > 20 || !foreground { save() }
    }

    func save() {
        savedAt = .now
        Vault.save(hosts)
    }

    /// Asks a computer for what changed, with a thread's conversation when one is named.
    func refresh(_ address: String, thread: String? = nil, background: Bool = false) async {
        guard let state = host(address) else { return }
        sequence += 1
        let turn = sequence
        do {
            let reply = try await client(address).send(state.snapshotRequest(thread: thread))
            // A slower, older reply must not undo a newer one.
            guard turn > merged[address] ?? 0 else { return }
            merged[address] = turn
            update(address) { $0.merge(reply, thread: thread) }
        } catch is CancellationError {
        } catch {
            guard turn > merged[address] ?? 0 else { return }
            update(address) {
                $0.fail(error.localizedDescription, background: background)
                return true
            }
        }
    }

    /// Polls while the app is on screen: the computer in use often, the others every 30 seconds.
    func watch() async {
        foreground = true
        defer { foreground = false }
        while !Task.isCancelled {
            var focus: (host: String, thread: String)?
            if case .thread(let host, let id) = open { focus = (host, id) }
            for state in hosts where !polling.contains(state.address) {
                let address = state.address
                let used = focus.map { $0.host == address } ?? true
                let wait = used ? pollDelay(conversation: focus != nil, lively: state.lively) : 30
                guard Date.now.timeIntervalSince(polled[address] ?? .distantPast) >= wait else { continue }
                polling.insert(address)
                Task {
                    await refresh(address, thread: used ? focus?.thread : nil)
                    polled[address] = .now
                    polling.remove(address)
                }
            }
            try? await Task.sleep(for: .milliseconds(500))
        }
    }

    func refreshAll(background: Bool = false) async {
        await withTaskGroup { group in
            for state in hosts { group.addTask { await self.refresh(state.address, background: background) } }
        }
    }

    /// iOS decides when this runs, often much later than asked.
    static func scheduleRefresh() {
        let request = BGAppRefreshTaskRequest(identifier: refreshTask)
        request.earliestBeginDate = .now.addingTimeInterval(15 * 60)
        try? BGTaskScheduler.shared.submit(request)
    }

    func read(_ read: Read) async throws -> JSON {
        try await client(read.host).send(read.body)["data"]
    }

    // MARK: Writing

    /// Sends a command after the identity check. Commands are never queued or sent twice.
    func write(_ address: String, _ body: JSON, reason: String) async throws -> JSON {
        guard let state = host(address), state.online else {
            throw HostError(.unreachable, "The computer isn't connected. Nothing was sent.")
        }
        let epoch = state.epoch
        try await gate.pass(reason)
        guard host(address)?.epoch == epoch else {
            throw HostError(.host, "TJ restarted on the computer. Check the thread, then try again.")
        }
        var body = body
        body["epoch"] = .string(epoch)
        body["id"] = .string(UUID().uuidString.lowercased())
        do {
            return try await client(address).send(body)["data"]
        } catch let error as HostError where error.kind == .unreachable {
            throw HostError(.unreachable, error.message + " The command may have arrived, so check before you repeat it.")
        }
    }

    /// Sends a command from a button: shows what the host says, and opens the thread it started or used.
    func perform(_ address: String, _ body: JSON, reason: String, then: @escaping (JSON) -> Void = { _ in }) {
        Task { await performed(address, body, reason: reason, then: then) }
    }

    @discardableResult
    func performed(_ address: String, _ body: JSON, reason: String, then: (JSON) -> Void = { _ in }) async -> Bool {
        do {
            let reply = try await write(address, body, reason: reason)
            if let message = reply["message"].filled { notice = message }
            then(reply)
            let started = reply["thread"].filled
            await refresh(address, thread: started ?? body["thread"].filled)
            if let started { show(.thread(host: address, id: started)) }
            return true
        } catch is CancellationError {
            return false
        } catch {
            problem = error.localizedDescription
            return false
        }
    }

    // MARK: Moving around

    func show(_ route: Route) {
        if paths[section]?.last != route { paths[section, default: []].append(route) }
    }

    func path(_ section: Area) -> Binding<[Route]> {
        Binding { self.paths[section] ?? [] } set: { self.paths[section] = $0 }
    }

    /// Opens what a notification is about.
    func open(host: String, thread: String?) {
        guard self.host(host) != nil else { return }
        showsPairing = false
        section = thread == nil ? .computers : .inbox
        paths[section] = thread.map { [.thread(host: host, id: $0)] } ?? []
    }

    func open(_ url: URL) {
        guard let link = PairLink(url) else {
            problem = "That isn't a TJ pairing code."
            return
        }
        // A link only fills in the form: pairing still takes a tap and the identity check.
        (pairing, showsPairing) = (link, true)
    }

    func markSeen(_ address: String, _ thread: String) {
        guard let event = host(address)?.thread(thread)?.event, !seen.contains(event.key) else { return }
        let live = Set(hosts.flatMap(\.threads).compactMap(\.event?.key))
        seen = seen.intersection(live).union([event.key])
        UserDefaults.standard.set(Array(seen), forKey: "seen")
        Alerts.clear("\(address):\(thread)")
    }

    // MARK: Pairing

    func pair(address: String, code: String) async throws {
        guard let client = HostClient(address: address, key: "") else {
            throw HostError(.host, "Enter the full Tailscale name shown in TJ, such as laptop.example.ts.net:8443.")
        }
        guard PairLink.valid(code: code) else { throw HostError(.host, "The code has six digits.") }
        try await gate.pass("Pair this phone with \(address)", always: true)
        let key = try await client.pair(code: code)
        try Vault.save(key: key, for: address)
        clients[address] = nil
        hosts.removeAll { $0.address == address }
        hosts.append(HostState(address: address))
        save()
        await refresh(address)
        await Alerts.ask()
    }

    func forget(_ address: String) async {
        do { try await gate.pass("Forget \(address)", always: true) } catch { return }
        Vault.forget(address)
        clients[address] = nil
        host(address)?.threads.forEach { Alerts.clear("\(address):\($0.id)") }
        Alerts.clear(address)
        hosts.removeAll { $0.address == address }
        replies = replies.filter { $0.key.host != address }
        paths = [:]
        save()
    }
}

/// Notifications say what kind of thing happened and on which computer, never what was said.
enum Alerts {
    static func ask() async {
        _ = try? await UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound, .badge])
    }

    static func clear(_ id: String) {
        UNUserNotificationCenter.current().removeDeliveredNotifications(withIdentifiers: [id])
    }

    static func post(_ alerts: [HostAlert], host: HostState, seen: Set<String>, looking: Route?) {
        for alert in alerts {
            guard let title = alert.title else {
                clear(alert.id)
                continue
            }
            if let thread = alert.thread {
                if looking == .thread(host: host.address, id: thread) { continue }
                if let key = host.thread(thread)?.event?.key, seen.contains(key) { continue }
            }
            let content = UNMutableNotificationContent()
            content.title = title
            content.body = host.name
            content.sound = .default
            content.threadIdentifier = host.address
            content.userInfo = ["host": host.address, "thread": alert.thread ?? ""]
            UNUserNotificationCenter.current().add(UNNotificationRequest(identifier: alert.id, content: content, trigger: nil))
        }
    }
}

final class NotificationTaps: NSObject, UNUserNotificationCenterDelegate {
    let store: Store
    init(_ store: Store) { self.store = store }

    nonisolated func userNotificationCenter(
        _ center: UNUserNotificationCenter, willPresent notification: UNNotification
    ) async -> UNNotificationPresentationOptions { [.banner, .sound, .list] }

    nonisolated func userNotificationCenter(_ center: UNUserNotificationCenter, didReceive response: UNNotificationResponse) async {
        let info = response.notification.request.content.userInfo
        guard let host = info["host"] as? String else { return }
        let thread = (info["thread"] as? String).flatMap { $0.isEmpty ? nil : $0 }
        await MainActor.run { store.open(host: host, thread: thread) }
    }
}
