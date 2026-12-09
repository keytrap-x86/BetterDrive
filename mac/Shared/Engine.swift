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

    /// Pure per-domain folder resolution matching `bd_ffi::profiles`:
    /// `"onedrive"` uses `root`; `"onedrive-<N>"` (with `N > 1`) uses `root/accounts/<N>`.
    static func domainDirectory(root: URL, domainIdentifier raw: String) -> URL {
        if raw == "onedrive" {
            return root
        }
        let prefix = "onedrive-"
        if raw.hasPrefix(prefix), let num = Int(raw.dropFirst(prefix.count)), num > 1 {
            return root
                .appendingPathComponent("accounts", isDirectory: true)
                .appendingPathComponent(String(num), isDirectory: true)
        }
        return root
    }

    /// Per-domain data folder matching `bd_ffi::profiles`:
    /// `"onedrive"` uses the root BetterDrive folder; `"onedrive-<N>"` uses `accounts/<N>`.
    static func dataDirectory(for domain: NSFileProviderDomain) throws -> URL {
        let root = try dataDirectory()
        let dir = domainDirectory(root: root, domainIdentifier: domain.identifier.rawValue)
        if dir != root {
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

    /// Zero-network lookup of cached Office metadata (including `wopiSrc` remote URL)
    /// via `bd_office_props_for_path`. Returns `nil` when offline metadata is unavailable.
    func officeProps(mountPoint: String? = nil, localPath: String? = nil, itemID: String? = nil) -> [String: Any]? {
        func withOptCString<R>(_ value: String?, _ body: (UnsafePointer<CChar>?) -> R) -> R {
            if let value {
                return value.withCString { body($0) }
            }
            return body(nil)
        }
        let raw: UnsafeMutablePointer<CChar>? = withOptCString(mountPoint) { cMount in
            withOptCString(localPath) { cPath in
                withOptCString(itemID) { cID in
                    bd_office_props_for_path(handle, cMount, cPath, cID)
                }
            }
        }
        guard let raw else { return nil }
        defer { bd_string_free(raw) }
        let replyData = Data(bytesNoCopy: raw, count: strlen(raw), deallocator: .none)
        guard let dict = try? JSONSerialization.jsonObject(with: replyData, options: [.fragmentsAllowed]) as? [String: Any],
              let ok = dict["ok"] as? [String: Any]
        else { return nil }
        return ok
    }
}
