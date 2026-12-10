import FileProvider
import Foundation

/// Error returned by the engine, with its code (`not_found`, `network`, …).
struct EngineError: Error, LocalizedError {
    let code: String
    let message: String
    var errorDescription: String? { message }
}

// MARK: - Typed RPC models (matching `crates/bd-ffi/src/lib.rs`)

struct EngineItem: Decodable, Sendable {
    let id: String
    let parent: String?
    let name: String
    let folder: Bool
    let size: Int64?
    let modified: String?
    let version: String?
    let contentVersion: String?
    let canWrite: Bool?
    let canAdd: Bool?
    let canDelete: Bool?
    let readOnly: Bool?
    let locked: Bool?
    let shared: Bool?
}

struct EngineReplaceResponse: Decodable, Sendable {
    let item: EngineItem
    let conflict: EngineItem?

    private enum CodingKeys: String, CodingKey {
        case conflict
    }

    init(from decoder: Decoder) throws {
        self.item = try EngineItem(from: decoder)
        let container = try decoder.container(keyedBy: CodingKeys.self)
        self.conflict = try container.decodeIfPresent(EngineItem.self, forKey: .conflict)
    }
}

struct EngineMatchChildResponse: Decodable, Sendable {
    let item: EngineItem
    let matches: Bool
}

struct EngineChildrenResponse: Decodable, Sendable {
    let items: [EngineItem]
    let next: Int64?
}

struct EngineChangesResponse: Decodable, Sendable {
    let updated: [EngineItem]
    let deleted: [String]
    let anchor: Int64
    let more: Bool
}

struct EngineStatusResponse: Decodable, Sendable {
    let signedIn: Bool
    let ready: Bool
}

struct EngineRefreshResponse: Decodable, Sendable {
    let skipped: Bool?
    let pages: Int?
    let upserted: Int?
    let deleted: Int?
    let permsUpdated: Int?
    let anchor: Int64?
}

struct EngineWaitPushResponse: Decodable, Sendable {
    let reason: String
    let pushConnected: Bool
}

struct EngineWebUrlResponse: Decodable, Sendable {
    let url: String
}

struct EngineShareLinkResponse: Decodable, Sendable {
    let url: String
    let scope: String
}

struct EngineItemActionsResponse: Decodable, Sendable {
    let viewOnline: String?
    let share: String?
    let manageAccess: String?
    let versionHistory: String?
}

struct EngineOfficeProps: Decodable, Sendable {
    let wopiSrc: String?
    let fileIdentifier: String?
    let wopiUserId: String?
    let wopiServiceId: String?
    let hashBase64: String?
    let hashAlgorithm: String?
    let supportsCoauth: Bool?
    let syncClientId: String?
    let sessionId: String?
}

private struct EngineEnvelope<T: Decodable>: Decodable {
    let ok: T?
    let error: String?
    let code: String?
}

private struct EngineErrorEnvelope: Decodable {
    let error: String?
    let code: String?
}

private struct OpOnlyRequest: Encodable {
    let op: String
}

private struct ItemRequest: Encodable {
    let op = "item"
    let id: String
}

private struct ChildRequest: Encodable {
    let op = "child"
    let parent: String
    let name: String
}

private struct MatchChildRequest: Encodable {
    let op = "match_child"
    let parent: String
    let name: String
    let folder: Bool
    let src: String?
}

private struct ChildrenRequest: Encodable {
    let op = "children"
    let parent: String
    let cursor: Int64?
    let limit: Int
}

private struct ChangesRequest: Encodable {
    let op = "changes"
    let anchor: Int64
    let parent: String?
    let limit: Int
}

private struct RefreshRequest: Encodable {
    let op = "refresh"
    let min_interval: UInt64?
}

private struct WaitPushRequest: Encodable {
    let op = "wait_push"
    let connected_ms: UInt64
    let fallback_ms: UInt64
}

private struct FetchRequest: Encodable {
    let op = "fetch"
    let id: String
    let dest: String
}

private struct CreateFolderRequest: Encodable {
    let op = "create_folder"
    let parent: String
    let name: String
}

private struct CreateFileRequest: Encodable {
    let op = "create_file"
    let parent: String
    let name: String
    let src: String
}

private struct MoveRequest: Encodable {
    let op = "move"
    let id: String
    let parent: String
    let name: String
    let base: String?
}

private struct ReplaceRequest: Encodable {
    let op = "replace"
    let id: String
    let src: String
    let base: String?
}

private struct DeleteRequest: Encodable {
    let op = "delete"
    let id: String
    let base: String?
    let recursive: Bool
}

private struct ShareLinkRequest: Encodable {
    let op = "share_link"
    let id: String
}

private struct WebUrlRequest: Encodable {
    let op = "web_url"
    let id: String
}

private struct ItemActionsRequest: Encodable {
    let op = "item_actions"
    let id: String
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

    /// Signals cancellation to any in-flight transfer using this handle.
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

    // MARK: - Typed RPC transport

    private func encodeRequest<Req: Encodable>(_ request: Req) throws -> String {
        let body = try JSONEncoder().encode(request)
        guard let text = String(data: body, encoding: .utf8) else {
            throw EngineError(code: "bad_request", message: "unreadable request")
        }
        return text
    }

    private func sendRaw<Req: Encodable>(_ request: Req) throws -> UnsafeMutablePointer<CChar> {
        let text = try encodeRequest(request)
        guard let raw = text.withCString({ bd_call(handle, $0) }) else {
            throw EngineError(code: "internal", message: "no response from the engine")
        }
        return raw
    }

    private func sendTransferRaw<Req: Encodable>(
        _ request: Req,
        cancel: CancelHandle? = nil,
        onProgress: ((UInt64, UInt64) -> Void)? = nil
    ) throws -> UnsafeMutablePointer<CChar> {
        let text = try encodeRequest(request)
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
        guard let raw else {
            throw EngineError(code: "internal", message: "no response from the engine")
        }
        return raw
    }

    private func decodeEnvelope<Res: Decodable>(_ raw: UnsafeMutablePointer<CChar>, as _: Res.Type = Res.self) throws -> Res {
        defer { bd_string_free(raw) }
        let replyData = Data(bytesNoCopy: raw, count: strlen(raw), deallocator: .none)
        let envelope = try JSONDecoder().decode(EngineEnvelope<Res>.self, from: replyData)
        if let message = envelope.error {
            throw EngineError(code: envelope.code ?? "internal", message: message)
        }
        guard let value = envelope.ok else {
            throw EngineError(code: "internal", message: "unexpected response from the engine")
        }
        return value
    }

    private func decodeVoid(_ raw: UnsafeMutablePointer<CChar>) throws {
        defer { bd_string_free(raw) }
        let replyData = Data(bytesNoCopy: raw, count: strlen(raw), deallocator: .none)
        let envelope = try JSONDecoder().decode(EngineErrorEnvelope.self, from: replyData)
        if let message = envelope.error {
            throw EngineError(code: envelope.code ?? "internal", message: message)
        }
    }

    private func invoke<Req: Encodable, Res: Decodable>(_ request: Req, as _: Res.Type = Res.self) throws -> Res {
        try decodeEnvelope(try sendRaw(request), as: Res.self)
    }

    private func invokeOptional<Req: Encodable, Res: Decodable>(_ request: Req, as _: Res.Type = Res.self) throws -> Res? {
        let raw = try sendRaw(request)
        defer { bd_string_free(raw) }
        let replyData = Data(bytesNoCopy: raw, count: strlen(raw), deallocator: .none)
        let envelope = try JSONDecoder().decode(EngineEnvelope<Res>.self, from: replyData)
        if let message = envelope.error {
            throw EngineError(code: envelope.code ?? "internal", message: message)
        }
        return envelope.ok
    }

    private func invokeVoid<Req: Encodable>(_ request: Req) throws {
        try decodeVoid(try sendRaw(request))
    }

    // MARK: - Typed RPC operations

    func root() throws -> EngineItem {
        try invoke(OpOnlyRequest(op: "root"), as: EngineItem.self)
    }

    func item(id: String) throws -> EngineItem? {
        try invokeOptional(ItemRequest(id: id), as: EngineItem.self)
    }

    func child(parent: String, name: String) throws -> EngineItem? {
        try invokeOptional(ChildRequest(parent: parent, name: name), as: EngineItem.self)
    }

    func matchChild(parent: String, name: String, folder: Bool, src: String?) throws -> EngineMatchChildResponse? {
        try invokeOptional(
            MatchChildRequest(parent: parent, name: name, folder: folder, src: src),
            as: EngineMatchChildResponse.self
        )
    }

    func children(parent: String, cursor: Int64?, limit: Int = 500) throws -> EngineChildrenResponse {
        try invoke(ChildrenRequest(parent: parent, cursor: cursor, limit: limit), as: EngineChildrenResponse.self)
    }

    func anchor() throws -> Int64 {
        try invoke(OpOnlyRequest(op: "anchor"), as: Int64.self)
    }

    func changes(anchor: Int64, parent: String? = nil, limit: Int = 500) throws -> EngineChangesResponse {
        try invoke(ChangesRequest(anchor: anchor, parent: parent, limit: limit), as: EngineChangesResponse.self)
    }

    func status() throws -> EngineStatusResponse {
        try invoke(OpOnlyRequest(op: "status"), as: EngineStatusResponse.self)
    }

    func refresh(minInterval: UInt64? = nil) throws -> EngineRefreshResponse {
        try invoke(RefreshRequest(min_interval: minInterval), as: EngineRefreshResponse.self)
    }

    func waitPush(connectedMs: UInt64 = 60_000, fallbackMs: UInt64 = 10_000) throws -> EngineWaitPushResponse {
        try invoke(
            WaitPushRequest(connected_ms: connectedMs, fallback_ms: fallbackMs),
            as: EngineWaitPushResponse.self
        )
    }

    func stopPush() throws {
        try invokeVoid(OpOnlyRequest(op: "stop_push"))
    }

    func fetch(
        id: String,
        dest: String,
        cancel: CancelHandle? = nil,
        onProgress: ((UInt64, UInt64) -> Void)? = nil
    ) throws {
        try decodeVoid(try sendTransferRaw(FetchRequest(id: id, dest: dest), cancel: cancel, onProgress: onProgress))
    }

    func createFolder(parent: String, name: String) throws -> EngineItem {
        try invoke(CreateFolderRequest(parent: parent, name: name), as: EngineItem.self)
    }

    func createFile(
        parent: String,
        name: String,
        src: String,
        cancel: CancelHandle? = nil,
        onProgress: ((UInt64, UInt64) -> Void)? = nil
    ) throws -> EngineItem {
        try decodeEnvelope(
            try sendTransferRaw(CreateFileRequest(parent: parent, name: name, src: src), cancel: cancel, onProgress: onProgress),
            as: EngineItem.self
        )
    }

    func move(id: String, parent: String, name: String, base: String? = nil) throws -> EngineItem {
        try invoke(MoveRequest(id: id, parent: parent, name: name, base: base), as: EngineItem.self)
    }

    func replace(
        id: String,
        src: String,
        base: String?,
        cancel: CancelHandle? = nil,
        onProgress: ((UInt64, UInt64) -> Void)? = nil
    ) throws -> EngineReplaceResponse {
        try decodeEnvelope(
            try sendTransferRaw(ReplaceRequest(id: id, src: src, base: base), cancel: cancel, onProgress: onProgress),
            as: EngineReplaceResponse.self
        )
    }

    func delete(id: String, base: String?, recursive: Bool) throws {
        try invokeVoid(DeleteRequest(id: id, base: base, recursive: recursive))
    }

    func shareLink(id: String) throws -> EngineShareLinkResponse {
        try invoke(ShareLinkRequest(id: id), as: EngineShareLinkResponse.self)
    }

    func webUrl(id: String) throws -> EngineWebUrlResponse {
        try invoke(WebUrlRequest(id: id), as: EngineWebUrlResponse.self)
    }

    func itemActions(id: String) throws -> EngineItemActionsResponse {
        try invoke(ItemActionsRequest(id: id), as: EngineItemActionsResponse.self)
    }

    /// Zero-network lookup of cached Office metadata (including `wopiSrc` remote URL)
    /// via `bd_office_props_for_path`. Returns `nil` when offline metadata is unavailable.
    func officeProps(mountPoint: String? = nil, localPath: String? = nil, itemID: String? = nil) -> EngineOfficeProps? {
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
        return (try? JSONDecoder().decode(EngineEnvelope<EngineOfficeProps>.self, from: replyData))?.ok
    }
}
