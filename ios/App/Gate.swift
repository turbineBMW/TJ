import Foundation
import LocalAuthentication
import TJCore

/// Asks for Face ID, Touch ID or the passcode before a command. One check covers the next five
/// minutes while the app stays on screen.
final class Gate {
    private var until = Date.distantPast

    func close() { until = .distantPast }

    func pass(_ reason: String, always: Bool = false) async throws {
        if !always, Date.now < until { return }
        let context = LAContext()
        var problem: NSError?
        guard context.canEvaluatePolicy(.deviceOwnerAuthentication, error: &problem) else {
            throw HostError(.host, "Set a passcode on this phone to send commands from it.")
        }
        do {
            guard try await context.evaluatePolicy(.deviceOwnerAuthentication, localizedReason: reason) else {
                throw CancellationError()
            }
        } catch is LAError {
            throw CancellationError()
        }
        until = .now.addingTimeInterval(300)
    }
}
