import FileProvider
import Foundation

/// Error returned by the engine, with its code (`not_found`, `network`, …).
struct EngineError: Error, LocalizedError {
    let code: String
    let message: String
    var errorDescription: String? { message }
}

/// The BetterDrive engine (Rust), called through its C bridge in JSON.
/// Calls can block on the network: never call from the main thread.
/// The bridge protects its state with locks: one instance can serve several threads.
final class Engine: @unchecked Sendable {
    private let handle: OpaquePointer

    /// Folder shared by the app and the extension: state database and token.
    static func dataDirectory() throws -> URL {
        guard let group = Bundle.main.object(forInfoDictionaryKey: "BDAppGroup") as? String,
              let url = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: group)
        else {
            throw EngineError(code: "no_group", message: "App group not found (BDAppGroup key).")
        }
        let dir = url.appendingPathComponent("BetterDrive", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    /// Canonical primary File Provider domain identifier from `bd_ffi::profiles`.
    static let primaryDomainID: String = {
        guard let raw = bd_primary_domain_id() else { return "onedrive" }
        defer { bd_string_free(raw) }
        return String(cString: raw)
    }()

    /// Canonical default Finder display name for a File Provider domain ID from `bd_ffi::profiles`.
    static func defaultDisplayName(forDomainID domainID: String) -> String {
        guard let raw = domainID.withCString({ bd_domain_default_display_name($0) }) else {
            return "OneDrive"
        }
        defer { bd_string_free(raw) }
        return String(cString: raw)
    }

    /// Per-domain data folder resolved via `bd_ffi::profiles`.
    static func dataDirectory(for domain: NSFileProviderDomain) throws -> URL {
        let root = try dataDirectory()
        let rawID = domain.identifier.rawValue
        let resolved: String? = root.path.withCString { rootPtr in
            rawID.withCString { domainPtr in
                guard let out = bd_profile_dir_for_domain(rootPtr, domainPtr) else { return nil }
                defer { bd_string_free(out) }
                return String(cString: out)
            }
        }
        guard let path = resolved, !path.isEmpty else {
            return root
        }
        let dir = URL(fileURLWithPath: path, isDirectory: true)
        if dir.standardizedFileURL != root.standardizedFileURL {
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        }
        return dir
    }

    init(dataDirectory: URL) throws {
        guard let h = dataDirectory.path.withCString({ bd_open($0) }) else {
            let raw = bd_last_error()
            defer { bd_string_free(raw) }
            let message = raw.map { String(cString: $0) } ?? "could not open engine"
            throw EngineError(code: "open_failed", message: message)
        }
        handle = h
    }

    deinit { bd_close(handle) }

    /// Runs an operation and returns the value of `ok`.
    @discardableResult
    func call(_ op: String, _ params: [String: Any] = [:]) throws -> Any {
        var request = params
        request["op"] = op
        guard JSONSerialization.isValidJSONObject(request) else {
            throw EngineError(code: "bad_request", message: "invalid request parameters")
        }
        let body = try JSONSerialization.data(withJSONObject: request)
        guard let text = String(data: body, encoding: .utf8) else {
            throw EngineError(code: "bad_request", message: "unreadable request")
        }
        guard let raw = text.withCString({ bd_call(handle, $0) }) else {
            throw EngineError(code: "internal", message: "no response from the engine")
        }
        defer { bd_string_free(raw) }
        // Parse directly from the C buffer without an intermediate Swift String copy.
        let replyData = Data(bytesNoCopy: raw, count: strlen(raw), deallocator: .none)
        let reply = try JSONSerialization.jsonObject(with: replyData, options: [.fragmentsAllowed])
        guard let dict = reply as? [String: Any] else {
            throw EngineError(code: "internal", message: "unexpected response from the engine")
        }
        if let message = dict["error"] as? String {
            throw EngineError(code: dict["code"] as? String ?? "internal", message: message)
        }
        return dict["ok"] ?? NSNull()
    }
}
