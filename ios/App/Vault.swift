import Foundation
import Security
import TJCore

/// Pairing keys live in the keychain; the cached projects and conversations in a protected file.
/// Neither leaves this device in a backup.
enum Vault {
    private static let service = "dev.turbinebmw.tj.host"

    private static func query(_ address: String) -> [CFString: Any] {
        [kSecClass: kSecClassGenericPassword, kSecAttrService: service, kSecAttrAccount: address]
    }

    static func key(_ address: String) -> String? {
        var query = query(address)
        query[kSecReturnData] = true
        var out: CFTypeRef?
        guard SecItemCopyMatching(query as CFDictionary, &out) == errSecSuccess, let data = out as? Data else { return nil }
        return String(decoding: data, as: UTF8.self)
    }

    static func save(key: String, for address: String) throws {
        SecItemDelete(query(address) as CFDictionary)
        var item = query(address)
        item[kSecValueData] = Data(key.utf8)
        // Background checks run while the phone is locked, so it can't need the phone unlocked.
        item[kSecAttrAccessible] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        let status = SecItemAdd(item as CFDictionary, nil)
        guard status == errSecSuccess else { throw HostError(.host, "Can't save the key on this phone (\(status)).") }
    }

    static func forget(_ address: String) { SecItemDelete(query(address) as CFDictionary) }

    private static var file: URL { URL.applicationSupportDirectory.appending(path: "hosts.json") }

    static func load() -> [HostState] {
        guard let data = try? Data(contentsOf: file) else { return [] }
        return (try? JSONDecoder().decode([HostState].self, from: data)) ?? []
    }

    static func save(_ hosts: [HostState]) {
        do {
            try FileManager.default.createDirectory(at: .applicationSupportDirectory, withIntermediateDirectories: true)
            try JSONEncoder().encode(hosts).write(to: file, options: [.atomic, .completeFileProtectionUntilFirstUserAuthentication])
            var (url, values) = (file, URLResourceValues())
            values.isExcludedFromBackup = true
            try url.setResourceValues(values)
        } catch {
            print("Can't save the cache: \(error)")
        }
    }
}
