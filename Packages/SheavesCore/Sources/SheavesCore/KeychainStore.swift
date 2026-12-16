import Foundation
import Security

/// Stores the Kimai server's address and API token in the Keychain.
///
/// The token is a bearer credential for the user's whole Kimai account, so it never
/// touches UserDefaults or the app's container — only the data-protection Keychain,
/// which keeps the macOS and iOS behaviour the same.
///
/// The Rust core asks for the credentials through `CredentialStore`; this is the
/// Mac's answer.
public final class KeychainStore: CredentialStore, Sendable {
    public enum Failure: Error, Sendable, Equatable {
        case status(OSStatus)
        case malformedData
    }

    private let service: String
    private let account: String

    /// The Harvest era's login is kept under the account `harvest-credentials`,
    /// and stays there, unread, until the switch-over has drained its queue.
    public init(service: String = "com.rainhead.Sheaves", account: String = "kimai-credentials") {
        self.service = service
        self.account = account
    }

    private var baseQuery: [String: Any] {
        var query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]
        #if os(iOS)
        // iOS has only the data-protection keychain. Asking for it on macOS as well
        // would be tidier, but macOS grants it only to apps signed with a keychain
        // access group — which needs a real team — so an ad-hoc build would be
        // refused outright. macOS therefore uses the file-based keychain.
        query[kSecUseDataProtectionKeychain as String] = true
        query[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlock
        #endif
        return query
    }

    /// The stored form.
    private struct Stored: Codable {
        var server: String
        var token: String
        /// The Kimai user the token was verified to belong to.
        var userID: Int64?
    }

    public func read() throws -> Login? {
        do {
            return try readStored()
        } catch {
            throw CredentialError.Failed(message: error.localizedDescription)
        }
    }

    public func write(login: Login) throws {
        do {
            try writeStored(login)
        } catch {
            throw CredentialError.Failed(message: error.localizedDescription)
        }
    }

    public func delete() throws {
        do {
            try deleteStored()
        } catch {
            throw CredentialError.Failed(message: error.localizedDescription)
        }
    }

    func readStored() throws -> Login? {
        var query = baseQuery
        query[kSecReturnData as String] = true
        query[kSecMatchLimit as String] = kSecMatchLimitOne

        var item: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &item)
        switch status {
        case errSecSuccess:
            guard let data = item as? Data,
                  let stored = try? JSONDecoder().decode(Stored.self, from: data)
            else { throw Failure.malformedData }
            return Login(
                credentials: Credentials(server: stored.server, token: stored.token),
                userId: stored.userID
            )
        case errSecItemNotFound:
            return nil
        default:
            throw Failure.status(status)
        }
    }

    func writeStored(_ login: Login) throws {
        let data = try JSONEncoder().encode(Stored(
            server: login.credentials.server,
            token: login.credentials.token,
            userID: login.userId
        ))
        let attributes: [String: Any] = [kSecValueData as String: data]

        let updateStatus = SecItemUpdate(baseQuery as CFDictionary, attributes as CFDictionary)
        if updateStatus == errSecSuccess { return }
        guard updateStatus == errSecItemNotFound else { throw Failure.status(updateStatus) }

        var insert = baseQuery
        insert[kSecValueData as String] = data
        let addStatus = SecItemAdd(insert as CFDictionary, nil)
        guard addStatus == errSecSuccess else { throw Failure.status(addStatus) }
    }

    func deleteStored() throws {
        let status = SecItemDelete(baseQuery as CFDictionary)
        guard status == errSecSuccess || status == errSecItemNotFound else {
            throw Failure.status(status)
        }
    }
}

extension KeychainStore.Failure: LocalizedError {
    public var errorDescription: String? {
        switch self {
        case .malformedData:
            return "The saved Kimai credentials could not be read. Disconnect and paste the token again."
        case .status(let status):
            let detail = SecCopyErrorMessageString(status, nil) as String? ?? "Keychain error"
            switch status {
            case errSecMissingEntitlement:
                return "macOS refused Keychain access. Sheaves needs to be signed with a development team — set DEVELOPMENT_TEAM in project.yml. (\(status))"
            case errSecUserCanceled, errSecAuthFailed:
                return "Keychain access was denied. Allow Sheaves to use the login keychain and try again. (\(status))"
            default:
                return "\(detail) (\(status))"
            }
        }
    }
}
