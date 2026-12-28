import Foundation

public struct ThreadEvent: Hashable, Sendable {
    public let kind: String
    public let key: String

    /// Whether it waits on the user, as opposed to a turn that finished or stopped.
    public var waiting: Bool { ["question", "approval", "plan", "input"].contains(kind) }
    public var title: String {
        switch kind {
        case "finished": "Turn finished"
        case "stopped": "Turn stopped"
        case "approval": "Approval requested"
        case "plan": "Plan to review"
        case "question": "Question for you"
        default: "Input needed"
        }
    }
    init?(_ json: JSON) {
        guard let kind = json["kind"].filled, let key = json["key"].filled else { return nil }
        (self.kind, self.key) = (kind, key)
    }
}

public struct ThreadSummary: Identifiable, Hashable, Sendable {
    public let id: String
    public let title: String
    public let agent: String
    public let archived: Bool
    public let busy: Bool
    public let event: ThreadEvent?

    init(_ json: JSON) {
        id = json["id"].string
        title = json["title"].string
        agent = json["agent"].string
        archived = json["archived"].bool
        busy = json["busy"].bool
        event = ThreadEvent(json["event"])
    }
}

public struct Project: Identifiable, Hashable, Sendable {
    public let id: String
    public let name: String
    public let threads: [ThreadSummary]

    init(_ json: JSON) {
        id = json["id"].string
        name = json["name"].string
        threads = json["threads"].array.map(ThreadSummary.init)
    }
}

/// What the phone knows about one paired computer. The key is kept apart, in the keychain.
public struct HostState: Codable, Sendable {
    public let address: String
    public private(set) var epoch = ""
    public private(set) var last: Date?
    public private(set) var failures = 0
    public private(set) var outage = false
    /// Why the last contact failed, or nil while connected.
    public private(set) var problem: String? = "Not checked yet"
    private var tag = ""
    private var projectData: JSON = []
    private var details: [String: Detail] = [:]
    private var recent: [String] = []
    public private(set) var projects: [Project] = []

    private struct Detail: Codable { var tag: String; var data: JSON }
    private enum CodingKeys: String, CodingKey { case address, last, outage, tag, projectData, details, recent }

    /// How many conversations stay on the phone per computer.
    static let kept = 8

    public init(address: String) { self.address = address }

    public init(from decoder: any Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        address = try c.decode(String.self, forKey: .address)
        last = try c.decodeIfPresent(Date.self, forKey: .last)
        outage = try c.decode(Bool.self, forKey: .outage)
        tag = try c.decode(String.self, forKey: .tag)
        projectData = try c.decode(JSON.self, forKey: .projectData)
        details = try c.decode([String: Detail].self, forKey: .details)
        recent = try c.decode([String].self, forKey: .recent)
        projects = projectData.array.map(Project.init)
    }

    public var online: Bool { problem == nil }
    public var name: String { String(address.prefix { $0 != "." }) }
    public var threads: [ThreadSummary] { projects.flatMap(\.threads) }
    /// Whether anything runs or waits, so polls should come quickly.
    public var lively: Bool { threads.contains { $0.busy || $0.event?.waiting == true } }

    public func detail(_ thread: String) -> JSON? { details[thread]?.data }
    public func thread(_ id: String) -> ThreadSummary? { threads.first { $0.id == id } }
    public func project(_ id: String) -> Project? { projects.first { $0.id == id } }
    public func project(ofThread id: String) -> Project? {
        projects.first { $0.threads.contains { $0.id == id } }
    }

    /// The next poll's body. Tags name what the phone holds, so the host leaves out what hasn't changed.
    public func snapshotRequest(thread: String?) -> JSON {
        var body: JSON = ["op": "snapshot", "have": .string(tag)]
        if let thread {
            body["thread"] = .string(thread)
            if let held = details[thread] { body["have_detail"] = .string(held.tag) }
        }
        return body
    }

    /// Takes in a snapshot reply. Returns whether anything on screen can have changed.
    @discardableResult
    public mutating func merge(_ reply: JSON, thread: String?, now: Date = .now) -> Bool {
        let data = reply["data"]
        var changed = !online || outage || epoch != reply["epoch"].string
        (epoch, last, failures, outage, problem) = (reply["epoch"].string, now, 0, false, nil)
        if !data["same"].bool, case .array = data["projects"] {
            projectData = data["projects"]
            tag = data["tag"].string
            projects = projectData.array.map(Project.init)
            changed = true
        }
        if let thread, !data["detail_same"].bool {
            recent.removeAll { $0 == thread }
            if case .object = data["detail"] {
                details[thread] = Detail(tag: data["detail_tag"].string, data: data["detail"])
                recent.append(thread)
                while recent.count > Self.kept { details[recent.removeFirst()] = nil }
            } else {
                details[thread] = nil
            }
            changed = true
        }
        return changed
    }

    /// Notes a failed contact. Two in a row are an outage, as is one background check long after the last contact.
    public mutating func fail(_ reason: String, background: Bool, now: Date = .now) {
        problem = reason
        let stale = now.timeIntervalSince(last ?? .distantPast) > 120
        outage = outage || failures >= 1 || (background && stale)
        failures += 1
    }
}

/// Something worth a notification between two states of a computer.
public struct HostAlert: Hashable, Sendable {
    public let id: String
    public let thread: String?
    /// Nil removes an earlier alert that no longer holds.
    public let title: String?

    public static func between(_ old: HostState, _ new: HostState) -> [HostAlert] {
        var out: [HostAlert] = []
        if old.outage != new.outage {
            out.append(HostAlert(id: new.address, thread: nil, title: new.outage ? "Can't reach \(new.name)" : "\(new.name) is back"))
        }
        let before = Dictionary(old.threads.map { ($0.id, $0) }) { a, _ in a }
        let after = Dictionary(new.threads.map { ($0.id, $0) }) { a, _ in a }
        for id in Set(before.keys).union(after.keys).sorted() where before[id]?.event != after[id]?.event {
            out.append(HostAlert(id: "\(new.address):\(id)", thread: id, title: after[id]?.event?.title))
        }
        return out
    }
}

/// Seconds between polls while the app is on screen.
public func pollDelay(conversation: Bool, lively: Bool) -> Double {
    switch (conversation, lively) {
    case (true, true): 2
    case (true, false): 6
    case (false, true): 5
    case (false, false): 12
    }
}
