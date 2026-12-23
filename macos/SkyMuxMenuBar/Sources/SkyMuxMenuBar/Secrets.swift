import Foundation
import Security

/// Boost's secrets. They are kept in the Keychain and never written to disk elsewhere.
enum Secret: String {
    /// The pass code. It is the only proof of purchase, so nothing else may overwrite it.
    case pass = "pass_code"
    /// The access key of the person's own server.
    case ownServer = "own_server_key"
    /// A pass code whose payment has not been confirmed yet.
    case pendingPass = "pending_anon_code"
    /// Up to 0.6.7 a pass and a server key shared this one entry.
    case legacy = "relay_auth_token"
}

protocol SecretStore {
    func read(_ secret: Secret) -> String?
    /// Returns false when the value could not be saved.
    @discardableResult func write(_ value: String, to secret: Secret) -> Bool
    func remove(_ secret: Secret)
}

struct Keychain: SecretStore {
    private func query(_ secret: Secret) -> [String: Any] {
        [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: "dev.skymux.menubar",
            kSecAttrAccount as String: secret.rawValue,
        ]
    }

    func read(_ secret: Secret) -> String? {
        var query = query(secret)
        query[kSecReturnData as String] = true
        query[kSecMatchLimit as String] = kSecMatchLimitOne
        var result: AnyObject?
        guard SecItemCopyMatching(query as CFDictionary, &result) == errSecSuccess,
              let data = result as? Data, !data.isEmpty
        else { return nil }
        return String(data: data, encoding: .utf8)
    }

    func write(_ value: String, to secret: Secret) -> Bool {
        let data = [kSecValueData as String: Data(value.utf8)]
        let status = SecItemUpdate(query(secret) as CFDictionary, data as CFDictionary)
        guard status == errSecItemNotFound else { return status == errSecSuccess }
        var item = query(secret).merging(data) { $1 }
        // Never carried to another Mac by a backup or a migration.
        item[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        return SecItemAdd(item as CFDictionary, nil) == errSecSuccess
    }

    func remove(_ secret: Secret) {
        SecItemDelete(query(secret) as CFDictionary)
    }

    /// 128 random bits, or nil if the system could not provide them.
    static func newPassCode() -> String? {
        var bytes = [UInt8](repeating: 0, count: 16)
        guard SecRandomCopyBytes(kSecRandomDefault, bytes.count, &bytes) == errSecSuccess else {
            return nil
        }
        let groups = stride(from: 0, to: bytes.count, by: 2).map {
            String(format: "%02X%02X", bytes[$0], bytes[$0 + 1])
        }
        return "SKYMUX-" + groups.joined(separator: "-")
    }
}
