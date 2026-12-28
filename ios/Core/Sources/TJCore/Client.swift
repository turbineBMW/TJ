import Foundation
#if canImport(FoundationNetworking)
import FoundationNetworking
#endif

public struct HostError: LocalizedError, Equatable, Sendable {
    public enum Kind: Sendable { case unreachable, rejected, unavailable, host }
    public let kind: Kind
    public let message: String
    public init(_ kind: Kind, _ message: String) { (self.kind, self.message) = (kind, message) }
    public var errorDescription: String? { message }
}

/// The address and code to pair with, typed or read from the QR code (`tj://pair?host=…&code=…`).
public struct PairLink: Equatable, Hashable, Sendable {
    public let address: String
    public let code: String

    public init?(_ url: URL) {
        guard url.scheme == "tj", url.host() == "pair",
            let items = URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems,
            let host = items.first(where: { $0.name == "host" })?.value,
            let code = items.first(where: { $0.name == "code" })?.value
        else { return nil }
        let address = Self.address(host)
        guard Self.valid(address: address), Self.valid(code: code) else { return nil }
        (self.address, self.code) = (address, code)
    }

    /// What was typed, as the host name the app stores.
    public static func address(_ typed: String) -> String {
        var s = typed.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if s.hasPrefix("https://") { s.removeFirst("https://".count) }
        while s.hasSuffix("/") { s.removeLast() }
        return s
    }

    /// Only a full Tailscale Serve name: a pairing key must never go to another host.
    public static func valid(address: String) -> Bool {
        address.wholeMatch(of: /[a-z0-9-]+\.[a-z0-9-]+\.ts\.net(:[0-9]{1,5})?/) != nil
    }
    public static func valid(code: String) -> Bool { code.wholeMatch(of: /[0-9]{6}/) != nil }
}

/// Speaks the host's versioned API (see ANDROID.md, "Client contract").
public struct HostClient: Sendable {
    public let base: URL
    public let key: String
    private let session: URLSession

    public init?(address: String, key: String) {
        guard PairLink.valid(address: address), let url = URL(string: "https://\(address)") else { return nil }
        self.init(base: url, key: key)
    }

    /// For tests against a loopback host. The app only uses `init(address:key:)`.
    public init(base: URL, key: String) {
        (self.base, self.key, self.session) = (base, key, Self.shared)
    }

    private static let shared: URLSession = {
        let config = URLSessionConfiguration.ephemeral
        config.requestCachePolicy = .reloadIgnoringLocalCacheData
        config.httpShouldSetCookies = false
        return URLSession(configuration: config, delegate: NoRedirects(), delegateQueue: nil)
    }()

    /// How long to wait for the reply to `op`. Git and GitHub can take far longer than a snapshot.
    public static func timeout(_ op: String) -> TimeInterval {
        if op.hasPrefix("git_") || op == "pr_merge" || op == "pr_checkout" { return 120 }
        let slow: Set = ["gh", "gh_account", "pulls", "pull", "checks", "runs", "jobs", "log", "fix", "tracked_refresh", "diff"]
        return slow.contains(op) || op.hasPrefix("pr_") || op.hasPrefix("run_") ? 60 : 10
    }

    /// Exchanges a pairing code for this phone's own key.
    public func pair(code: String) async throws -> String {
        let reply = try await post("v1/pair", ["code": .string(code)], timeout: 10)
        guard let key = reply["key"].text, key.wholeMatch(of: /[a-f0-9-]{32,36}\.[a-f0-9-]{64,72}/) != nil else {
            throw HostError(.host, "The computer sent an invalid pairing reply.")
        }
        return key
    }

    /// Sends one request and returns the whole reply, with `epoch` and `data`.
    public func send(_ body: JSON) async throws -> JSON {
        let reply = try await post("v1", body, timeout: Self.timeout(body["op"].string))
        if let error = reply["error"].text { throw HostError(.host, error) }
        return reply
    }

    private func post(_ path: String, _ body: JSON, timeout: TimeInterval) async throws -> JSON {
        var request = URLRequest(url: base.appending(path: path), timeoutInterval: timeout)
        request.httpMethod = "POST"
        request.httpBody = body.data()
        request.setValue("application/json", forHTTPHeaderField: "Content-Type")
        if !key.isEmpty { request.setValue("Bearer \(key)", forHTTPHeaderField: "Authorization") }
        let (data, response): (Data, URLResponse)
        do {
            (data, response) = try await session.data(for: request)
        } catch let error as URLError where error.code == .cancelled {
            throw CancellationError()
        } catch let error as URLError where error.code == .timedOut {
            throw HostError(.unreachable, "The computer didn't answer in time.")
        } catch is URLError {
            throw HostError(.unreachable, "Can't reach the computer. Check Tailscale on both ends.")
        }
        switch (response as? HTTPURLResponse)?.statusCode ?? 0 {
        case 200: return try JSON.parse(data)
        case 401: throw HostError(.rejected, "This phone's key was rejected. Pair again.")
        case 403: throw HostError(.host, "The code is wrong, used or expired. Start pairing again in TJ.")
        case 404: throw HostError(.unavailable, "TJ wasn't found at this address.")
        case 502, 503: throw HostError(.unavailable, "Tailscale reached the computer, but TJ isn't running there.")
        case let code: throw HostError(.unavailable, "The computer answered with HTTP \(code).")
        }
    }
}

/// The key must not follow a redirect to another host.
private final class NoRedirects: NSObject, URLSessionTaskDelegate {
    func urlSession(
        _ session: URLSession, task: URLSessionTask, willPerformHTTPRedirection response: HTTPURLResponse,
        newRequest request: URLRequest, completionHandler: @escaping @Sendable (URLRequest?) -> Void
    ) { completionHandler(nil) }
}
