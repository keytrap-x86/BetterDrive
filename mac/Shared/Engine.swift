import FileProvider
import Foundation

/// Error returned by the engine, with its code (`not_found`, `network`, …).
struct EngineError: Error, LocalizedError {
    let code: String
    let message: String
    var errorDescription: String? { message }
}

/// Decision returned by the offline Office URI resolver (`bd_office_open_uri`).
enum OfficeOpenDecision: Equatable {
    /// Open directly in desktop Office with AutoSave ON (`ms-word:` / `ms-excel:` / `ms-powerpoint:`).
    case openCloudUri(String)
    /// Open locally (or fall back to `web_url` when `reason` indicates uncached metadata).
    case openLocal(reason: String)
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

    /// Per-domain data folder matching `bd_ffi::profiles`:
    /// `"onedrive"` uses the root BetterDrive folder; `"onedrive-<N>"` uses `accounts/<N>`.
    static func dataDirectory(for domain: NSFileProviderDomain) throws -> URL {
        let root = try dataDirectory()
        let raw = domain.identifier.rawValue
        if raw == "onedrive" {
            return root
        }
        let prefix = "onedrive-"
        if raw.hasPrefix(prefix), let num = Int(raw.dropFirst(prefix.count)), num > 1 {
            let dir = root
                .appendingPathComponent("accounts", isDirectory: true)
                .appendingPathComponent(String(num), isDirectory: true)
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            return dir
        }
        return root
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

    /// Resolves whether an Office file can be opened directly via `ms-word:` / `ms-excel:` /
    /// `ms-powerpoint:` from local `state.db` + `account.json` with zero network I/O,
    /// while enforcing dirty-file and 0-byte safety checks.
    func officeOpenDecision(
        itemID: String?,
        mountPoint: String? = nil,
        localPath: String? = nil,
        isDehydrated: Bool = false
    ) throws -> OfficeOpenDecision {
        let raw: UnsafeMutablePointer<CChar>? = withOptionalCString(mountPoint) { mp in
            withOptionalCString(localPath) { lp in
                withOptionalCString(itemID) { id in
                    bd_office_open_uri(handle, mp, lp, id, isDehydrated)
                }
            }
        }
        guard let raw else {
            throw EngineError(code: "internal", message: "no response from the engine")
        }
        defer { bd_string_free(raw) }
        let replyData = Data(bytesNoCopy: raw, count: strlen(raw), deallocator: .none)
        let reply = try JSONSerialization.jsonObject(with: replyData, options: [.fragmentsAllowed])
        guard let dict = reply as? [String: Any] else {
            throw EngineError(code: "internal", message: "unexpected response from the engine")
        }
        if let message = dict["error"] as? String {
            throw EngineError(code: dict["code"] as? String ?? "internal", message: message)
        }
        guard let ok = dict["ok"] as? [String: Any],
              let action = ok["action"] as? String
        else {
            throw EngineError(code: "internal", message: "unexpected office URI response")
        }
        if action == "open_cloud_uri", let uri = ok["uri"] as? String {
            return .openCloudUri(uri)
        }
        return .openLocal(reason: ok["reason"] as? String ?? "unknown")
    }

    /// Pure zero-network helper building a percent-encoded Office URI (`ms-word:`,
    /// `ms-excel:`, `ms-powerpoint:`) from an `https://` URL and filename.
    static func officeURI(remoteURL: String, filename: String, readOnly: Bool = false) -> String? {
        let raw: UnsafeMutablePointer<CChar>? = remoteURL.withCString { urlPtr in
            filename.withCString { namePtr in
                bd_office_build_uri(urlPtr, namePtr, readOnly)
            }
        }
        guard let raw else { return nil }
        defer { bd_string_free(raw) }
        let replyData = Data(bytesNoCopy: raw, count: strlen(raw), deallocator: .none)
        guard let dict = (try? JSONSerialization.jsonObject(with: replyData, options: [.fragmentsAllowed])) as? [String: Any] else {
            return nil
        }
        return dict["ok"] as? String
    }

    private func withOptionalCString<R>(_ string: String?, _ body: (UnsafePointer<CChar>?) -> R) -> R {
        guard let string else { return body(nil) }
        return string.withCString { body($0) }
    }
}
