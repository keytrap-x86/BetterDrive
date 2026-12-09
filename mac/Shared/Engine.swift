import FileProvider
import Foundation

/// Error returned by the engine, with its code (`not_found`, `network`, …).
struct EngineError: Error, LocalizedError {
    let code: String
    let message: String
    var errorDescription: String? { message }
}

/// Thread-safe cancellation handle backed by a Rust `BdCancelToken`.
final class CancelHandle: @unchecked Sendable {
    private let lock = NSLock()
    private let token: OpaquePointer?
    private var cancelled = false

    init() {
        self.token = bd_cancel_token_new()
    }

    deinit {
        if let token {
            bd_cancel_token_free(token)
        }
    }

    var isCancelled: Bool {
        lock.lock()
        defer { lock.unlock() }
        return cancelled
    }

    /// Signals cancellation to any in-flight `Engine.callTransfer` using this handle.
    /// Safe to call from any thread (including `Progress.cancellationHandler`).
    func cancel() {
        lock.lock()
        cancelled = true
        lock.unlock()
        if let token {
            bd_cancel(token)
        }
    }

    fileprivate func withRawToken<R>(_ body: (OpaquePointer?) throws -> R) rethrows -> R {
        try withExtendedLifetime(self) {
            try body(token)
        }
    }
}

private final class ProgressBox {
    let handler: (UInt64, UInt64) -> Void
    init(_ handler: @escaping (UInt64, UInt64) -> Void) {
        self.handler = handler
    }
}

private func bdProgressTrampoline(_ completed: UInt64, _ total: UInt64, _ ctx: UnsafeMutableRawPointer?) {
    guard let ctx else { return }
    let box = Unmanaged<ProgressBox>.fromOpaque(ctx).takeUnretainedValue()
    box.handler(completed, total)
}

/// The BetterDrive engine (Rust), called through its C bridge in JSON.
/// Calls can block on the network: never call from the main thread.
/// The bridge protects its state with locks and a read-only SQLite WAL pool:
/// one instance can safely serve concurrent threads.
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

    /// Pure per-domain folder resolution via `bd_ffi::profiles`:
    /// `"onedrive"` uses `root`; `"onedrive-<N>"` (with `N > 1`) uses `root/accounts/<N>`.
    static func domainDirectory(root: URL, domainIdentifier raw: String) -> URL {
        let resolved: String? = root.path.withCString { rootPtr in
            raw.withCString { domainPtr in
                guard let out = bd_profile_dir_for_domain(rootPtr, domainPtr) else { return nil }
                defer { bd_string_free(out) }
                return String(cString: out)
            }
        }
        guard let path = resolved, !path.isEmpty else {
            return root
        }
        return URL(fileURLWithPath: path, isDirectory: true)
    }

    /// Per-domain data folder resolved via `bd_ffi::profiles`:
    /// `"onedrive"` uses the root BetterDrive folder; `"onedrive-<N>"` uses `accounts/<N>`.
    static func dataDirectory(for domain: NSFileProviderDomain) throws -> URL {
        let root = try dataDirectory()
        let dir = domainDirectory(root: root, domainIdentifier: domain.identifier.rawValue)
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
        let text = try encodeRequest(op, params)
        let raw = text.withCString { bd_call(handle, $0) }
        return try decodeResponse(raw)
    }

    /// Runs a transfer operation (`fetch`, `create_file`, `replace`, …) with optional
    /// cancellation and incremental byte progress callbacks.
    /// `onProgress` is invoked on a worker thread without holding any Rust or Swift locks,
    /// and is guaranteed never to be invoked after `callTransfer` returns.
    @discardableResult
    func callTransfer(
        _ op: String,
        _ params: [String: Any] = [:],
        cancel: CancelHandle? = nil,
        onProgress: ((UInt64, UInt64) -> Void)? = nil
    ) throws -> Any {
        let text = try encodeRequest(op, params)
        let retainedBox: Unmanaged<ProgressBox>? = onProgress.map { Unmanaged.passRetained(ProgressBox($0)) }
        defer { retainedBox?.release() }
        let raw: UnsafeMutablePointer<CChar>? = text.withCString { cstr in
            let ctx = retainedBox?.toOpaque()
            if let cancel {
                return cancel.withRawToken { token in
                    if retainedBox != nil {
                        return bd_call_transfer(handle, cstr, token, bdProgressTrampoline, ctx)
                    }
                    return bd_call_transfer(handle, cstr, token, nil, nil)
                }
            }
            if retainedBox != nil {
                return bd_call_transfer(handle, cstr, nil, bdProgressTrampoline, ctx)
            }
            return bd_call_transfer(handle, cstr, nil, nil, nil)
        }
        return try decodeResponse(raw)
    }

    private func encodeRequest(_ op: String, _ params: [String: Any]) throws -> String {
        var request = params
        request["op"] = op
        guard JSONSerialization.isValidJSONObject(request) else {
            throw EngineError(code: "bad_request", message: "invalid request parameters")
        }
        let body = try JSONSerialization.data(withJSONObject: request)
        guard let text = String(data: body, encoding: .utf8) else {
            throw EngineError(code: "bad_request", message: "unreadable request")
        }
        return text
    }

    private func decodeResponse(_ raw: UnsafeMutablePointer<CChar>?) throws -> Any {
        guard let raw else {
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
