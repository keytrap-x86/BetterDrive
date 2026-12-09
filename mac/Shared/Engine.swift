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
    let limit: Int
}

private struct RefreshRequest: Encodable {
    let op = "refresh"
    let min_interval: UInt64?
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

private struct ItemActionsRequest: Encodable {
    let op = "item_actions"
    let id: String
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

    // MARK: - Typed RPC transport

    private func sendRaw<Req: Encodable>(_ request: Req) throws -> UnsafeMutablePointer<CChar> {
        let body = try JSONEncoder().encode(request)
        guard let text = String(data: body, encoding: .utf8) else {
            throw EngineError(code: "bad_request", message: "unreadable request")
        }
        guard let raw = text.withCString({ bd_call(handle, $0) }) else {
            throw EngineError(code: "internal", message: "no response from the engine")
        }
        return raw
    }

    private func invoke<Req: Encodable, Res: Decodable>(_ request: Req, as _: Res.Type = Res.self) throws -> Res {
        let raw = try sendRaw(request)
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
        let raw = try sendRaw(request)
        defer { bd_string_free(raw) }
        let replyData = Data(bytesNoCopy: raw, count: strlen(raw), deallocator: .none)
        let envelope = try JSONDecoder().decode(EngineErrorEnvelope.self, from: replyData)
        if let message = envelope.error {
            throw EngineError(code: envelope.code ?? "internal", message: message)
        }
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

    func changes(anchor: Int64, limit: Int = 500) throws -> EngineChangesResponse {
        try invoke(ChangesRequest(anchor: anchor, limit: limit), as: EngineChangesResponse.self)
    }

    func status() throws -> EngineStatusResponse {
        try invoke(OpOnlyRequest(op: "status"), as: EngineStatusResponse.self)
    }

    func refresh(minInterval: UInt64? = nil) throws -> EngineRefreshResponse {
        try invoke(RefreshRequest(min_interval: minInterval), as: EngineRefreshResponse.self)
    }

    func fetch(id: String, dest: String) throws {
        try invokeVoid(FetchRequest(id: id, dest: dest))
    }

    func createFolder(parent: String, name: String) throws -> EngineItem {
        try invoke(CreateFolderRequest(parent: parent, name: name), as: EngineItem.self)
    }

    func createFile(parent: String, name: String, src: String) throws -> EngineItem {
        try invoke(CreateFileRequest(parent: parent, name: name, src: src), as: EngineItem.self)
    }

    func move(id: String, parent: String, name: String, base: String? = nil) throws -> EngineItem {
        try invoke(MoveRequest(id: id, parent: parent, name: name, base: base), as: EngineItem.self)
    }

    func replace(id: String, src: String, base: String?) throws -> EngineItem {
        try invoke(ReplaceRequest(id: id, src: src, base: base), as: EngineItem.self)
    }

    func delete(id: String, base: String?, recursive: Bool) throws {
        try invokeVoid(DeleteRequest(id: id, base: base, recursive: recursive))
    }

    func shareLink(id: String) throws -> EngineShareLinkResponse {
        try invoke(ShareLinkRequest(id: id), as: EngineShareLinkResponse.self)
    }

    func itemActions(id: String) throws -> EngineItemActionsResponse {
        try invoke(ItemActionsRequest(id: id), as: EngineItemActionsResponse.self)
    }
}
