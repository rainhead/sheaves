import Foundation
import Security
import Testing
@testable import SheavesCore

/// These run unsandboxed, so they cover the store's own logic rather than the app's
/// entitlements. The entitlement mistake they follow — asking macOS for the
/// data-protection keychain, which it grants only to team-signed apps — showed up as
/// errSecMissingEntitlement in the real app and could not have been caught here.
@Suite("KeychainStore", .serialized)
struct KeychainStoreTests {
    private func makeStore() -> KeychainStore {
        KeychainStore(service: "com.rainhead.Sheaves.tests.\(UUID().uuidString)")
    }

    @Test("returns nil before anything is stored")
    func readsNothingInitially() throws {
        let store = makeStore()
        defer { try? store.delete() }
        #expect(try store.read() == nil)
    }

    @Test("round-trips credentials")
    func roundTrip() throws {
        let store = makeStore()
        defer { try? store.delete() }
        let credentials = Credentials(server: "https://kimai.example", token: "sekrit")

        try store.write(login: Login(credentials: credentials, userId: 7))

        #expect(try store.read() == Login(credentials: credentials, userId: 7))
    }

    /// The second write has to update in place; a blind add would fail with
    /// errSecDuplicateItem and leave the old token behind.
    @Test("overwrites an existing token")
    func overwrites() throws {
        let store = makeStore()
        defer { try? store.delete() }

        try store.write(login: Login(credentials: Credentials(server: "https://one.example", token: "old"), userId: 1))
        try store.write(login: Login(credentials: Credentials(server: "https://two.example", token: "new"), userId: 2))

        let stored = try store.read()
        #expect(stored?.credentials.token == "new")
        #expect(stored?.credentials.server == "https://two.example")
        #expect(stored?.userId == 2)
    }

    @Test("deletes, and deleting twice is not an error")
    func deletes() throws {
        let store = makeStore()
        try store.write(login: Login(credentials: Credentials(server: "https://one.example", token: "t"), userId: nil))

        try store.delete()
        try store.delete()

        #expect(try store.read() == nil)
    }

    /// The Harvest era's login names Harvest ids. Read as a Kimai login, it would
    /// send its token to no server at all, so it must stay out of sight.
    @Test("does not read the Harvest login")
    func ignoresTheHarvestLogin() throws {
        let service = "com.rainhead.Sheaves.tests.\(UUID().uuidString)"
        let store = KeychainStore(service: service)
        let harvest = KeychainStore(service: service, account: "harvest-credentials")
        defer {
            try? store.delete()
            try? harvest.delete()
        }
        let saved = Data(#"{"accountID":"12345","token":"sekrit"}"#.utf8)
        let status = SecItemAdd([
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: "harvest-credentials",
            kSecValueData as String: saved,
        ] as CFDictionary, nil)
        try #require(status == errSecSuccess)

        #expect(try store.read() == nil)
    }

    @Test("explains a keychain failure in words")
    func describesFailures() {
        let missing = KeychainStore.Failure.status(errSecMissingEntitlement)
        #expect(missing.localizedDescription.contains("development team"))
        // The default `Error` description would have said "error 0", which is what
        // hid this failure the first time.
        #expect(!missing.localizedDescription.contains("error 0"))
        #expect(KeychainStore.Failure.malformedData.localizedDescription.contains("token"))
    }
}
