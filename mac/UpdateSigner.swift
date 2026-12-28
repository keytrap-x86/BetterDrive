// Build once on the release Mac. Never run this from a GitHub Actions runner.
// The login keychain stores two device-wrapped references, not private key bytes.
import CryptoKit
import Foundation
import LocalAuthentication
import Security

private let domain = Data("BetterDrive updates v1".utf8)
private let query: [String: Any] = [
    kSecClass as String: kSecClassGenericPassword,
    kSecAttrService as String: "io.github.keytrap-x86.betterdrive.release",
    kSecAttrAccount as String: "updates-v1",
    kSecAttrSynchronizable as String: false
]

private struct Refusal: Error, CustomStringConvertible {
    let description: String
    init(_ reason: String) { description = reason }
}

private struct References: Codable {
    let ec: Data
    let pq: Data

    func save() throws {
        var item = query
        item[kSecValueData as String] = try PropertyListEncoder().encode(self)
        item[kSecAttrLabel as String] = "BetterDrive update signing (Secure Enclave)"
        let status = SecItemAdd(item as CFDictionary, nil)
        guard status == errSecSuccess else {
            throw Refusal("Keychain add failed (\(status)). Existing keys are never replaced.")
        }
    }

    static func load() throws -> Self {
        var request = query
        request[kSecReturnData as String] = true
        var item: CFTypeRef?
        let status = SecItemCopyMatching(request as CFDictionary, &item)
        guard status == errSecSuccess, let bytes = item as? Data else {
            throw Refusal("Signing keys unavailable in this Mac's login keychain (\(status)).")
        }
        return try PropertyListDecoder().decode(Self.self, from: bytes)
    }
}

private struct Keys {
    let ec: SecureEnclave.P256.Signing.PrivateKey
    let pq: SecureEnclave.MLDSA65.PrivateKey
    var publicBytes: Data { ec.publicKey.x963Representation + pq.publicKey.rawRepresentation }

    init(newWith access: SecAccessControl) throws {
        ec = try SecureEnclave.P256.Signing.PrivateKey(accessControl: access)
        pq = try SecureEnclave.MLDSA65.PrivateKey(accessControl: access)
    }

    init(restoring refs: References, reason: String) throws {
        let context = LAContext()
        context.localizedReason = reason
        ec = try SecureEnclave.P256.Signing.PrivateKey(dataRepresentation: refs.ec, authenticationContext: context)
        pq = try SecureEnclave.MLDSA65.PrivateKey(dataRepresentation: refs.pq, authenticationContext: context)
    }

    func sign(_ message: Data) throws -> Data {
        let prefixed = domain + Data([0]) + message
        let first = try ec.signature(for: prefixed)
        let second = try pq.signature(for: message, context: domain)
        guard ec.publicKey.isValidSignature(first, for: prefixed),
              pq.publicKey.isValidSignature(second, for: message, context: domain),
              second.count == 3309 else { throw Refusal("Signature self-check failed.") }
        return first.rawRepresentation + second
    }
}

private func accessControl(_ flags: SecAccessControlCreateFlags) throws -> SecAccessControl {
    guard let access = SecAccessControlCreateWithFlags(nil, kSecAttrAccessibleWhenUnlockedThisDeviceOnly,
                                                      flags, nil) else {
        throw Refusal("Cannot protect Secure Enclave keys.")
    }
    return access
}

private func run() throws {
    guard ProcessInfo.processInfo.environment["GITHUB_ACTIONS"] == nil, SecureEnclave.isAvailable else {
        throw Refusal("Requires the local signing Mac and its Secure Enclave.")
    }
    let args = CommandLine.arguments
    guard args.count >= 3 else { throw Refusal("Expected init, check, proof, test-vector or sign, and a public key path.") }
    let path = URL(fileURLWithPath: args[2])
    if args[1] == "test-vector" {
        // A disposable, in-memory pair for cross-implementation tests. Never queries the keychain.
        let keys = try Keys(newWith: accessControl([]))
        let message = Data("BetterDrive interoperability test".utf8)
        try keys.publicBytes.write(to: path, options: .withoutOverwriting)
        try keys.sign(message).write(to: path.appendingPathExtension("sig"), options: .withoutOverwriting)
        return
    }
    if args[1] == "init" {
        guard !FileManager.default.fileExists(atPath: path.path) else {
            throw Refusal("Public key file already exists. Refusing to rotate keys.")
        }
        let keys = try Keys(newWith: accessControl([.privateKeyUsage, .userPresence]))
        guard keys.publicBytes.count == 2017 else { throw Refusal("Unexpected key format.") }
        try References(ec: keys.ec.dataRepresentation, pq: keys.pq.dataRepresentation).save()
        try keys.publicBytes.write(to: path, options: .withoutOverwriting)
    }
    var reason = "Verify BetterDrive update signing keys"
    var bytes = Data()
    if args[1] == "sign" {
        guard args.count == 4, let commit = ProcessInfo.processInfo.environment["CONFIRM_UPDATE_COMMIT"],
              commit.range(of: "^[0-9a-f]{40}$", options: .regularExpression) != nil else {
            throw Refusal("Missing reviewed commit.")
        }
        bytes = try Data(contentsOf: URL(fileURLWithPath: args[3]))
        guard bytes.count <= 65536,
              let manifest = try JSONSerialization.jsonObject(with: bytes) as? [String: Any],
              let version = manifest["version"] as? String,
              version.range(of: "^[0-9]+[.][0-9]+[.][0-9]+$", options: .regularExpression) != nil,
              let assets = manifest["assets"] as? [[String: String]], assets.count == 4 else {
            throw Refusal("Invalid BetterDrive update manifest.")
        }
        reason = "Sign BetterDrive \(version) updates for Windows and Linux (\(commit.prefix(12)))"
    }
    let keys = try Keys(restoring: References.load(), reason: reason)
    guard try keys.publicBytes == Data(contentsOf: path) else {
        throw Refusal("Public keys differ from those pinned in the client.")
    }
    switch args[1] {
    case "sign":
        let target = URL(fileURLWithPath: args[3]).appendingPathExtension("sig")
        try keys.sign(bytes).write(to: target, options: .withoutOverwriting)
    case "proof":
        // Never signs supplied data in proof mode. This is not a valid update manifest.
        let proof = try keys.sign(Data("BetterDrive key possession check".utf8))
        try proof.write(to: path.appendingPathExtension("proof"), options: .withoutOverwriting)
    case "check", "init":
        print("Keychain and pinned BetterDrive public keys agree.")
    default:
        throw Refusal("Invalid operation.")
    }
}

do { try run() } catch {
    FileHandle.standardError.write(Data("BetterDrive signing failed: \(error)\n".utf8))
    exit(1)
}
