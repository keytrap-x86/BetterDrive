@preconcurrency import FileProvider

/// Answers Finder: “what does this folder contain?” and “what is new?”.
final class Enumerator: NSObject, NSFileProviderEnumerator, @unchecked Sendable {
    private let engine: Engine
    private let rootID: String
    /// OneDrive identifier of the enumerated folder; `nil` for the working set.
    private let containerID: String?
    private let queue: DispatchQueue
    private let onError: ((Error) -> Void)?

    init(
        engine: Engine,
        rootID: String,
        containerID: String?,
        queue: DispatchQueue,
        onError: ((Error) -> Void)? = nil
    ) {
        self.engine = engine
        self.rootID = rootID
        self.containerID = containerID
        self.queue = queue
        self.onError = onError
    }

    func invalidate() {}

    func enumerateItems(for observer: NSFileProviderEnumerationObserver, startingAt page: NSFileProviderPage) {
        queue.async {
            guard let container = self.containerID else {
                // Working set: nothing to list up front, only changes.
                observer.finishEnumerating(upTo: nil)
                return
            }
            do {
                var params: [String: Any] = ["parent": container, "limit": 500]
                if let cursor = Enumerator.cursor(from: page) { params["cursor"] = cursor }
                guard let reply = try self.engine.call("children", params) as? [String: Any] else {
                    throw EngineError(code: "internal", message: "unexpected response")
                }
                let items = (reply["items"] as? [Any] ?? []).compactMap { Item(json: $0, rootID: self.rootID) }
                observer.didEnumerate(items)
                if let next = reply["next"] as? NSNumber {
                    observer.finishEnumerating(upTo: Enumerator.page(for: next.int64Value))
                } else {
                    observer.finishEnumerating(upTo: nil)
                }
            } catch {
                self.onError?(error)
                observer.finishEnumeratingWithError(Enumerator.providerError(error))
            }
        }
    }

    func enumerateChanges(for observer: NSFileProviderChangeObserver, from anchor: NSFileProviderSyncAnchor) {
        queue.async {
            do {
                guard let from = Enumerator.number(from: anchor, expectedRoot: self.rootID) else {
                    // Unreadable or different-account anchor: Finder starts again from a full enumeration.
                    observer.finishEnumeratingWithError(NSFileProviderError(.syncAnchorExpired))
                    return
                }
                // Detect change_seq reset (e.g. sign-out + re-sign-in to the same account).
                if let current = (try? self.engine.call("anchor")) as? NSNumber, from > current.int64Value {
                    observer.finishEnumeratingWithError(NSFileProviderError(.syncAnchorExpired))
                    return
                }
                var params: [String: Any] = ["anchor": from, "limit": 500]
                if let container = self.containerID {
                    params["parent"] = container
                }
                guard let reply = try self.engine.call("changes", params) as? [String: Any] else {
                    throw EngineError(code: "internal", message: "unexpected response")
                }
                let updated = (reply["updated"] as? [Any] ?? []).compactMap { Item(json: $0, rootID: self.rootID) }
                let deleted = (reply["deleted"] as? [String] ?? []).map { NSFileProviderItemIdentifier($0) }
                if !updated.isEmpty { observer.didUpdate(updated) }
                if !deleted.isEmpty { observer.didDeleteItems(withIdentifiers: deleted) }
                let newAnchor = (reply["anchor"] as? NSNumber)?.int64Value ?? from
                let more = reply["more"] as? Bool ?? false
                observer.finishEnumeratingChanges(
                    upTo: Enumerator.anchor(for: newAnchor, rootID: self.rootID),
                    moreComing: more
                )
            } catch {
                self.onError?(error)
                observer.finishEnumeratingWithError(Enumerator.providerError(error))
            }
        }
    }

    func currentSyncAnchor(completionHandler: @escaping (NSFileProviderSyncAnchor?) -> Void) {
        queue.async {
            let value = (try? self.engine.call("anchor")) as? NSNumber
            completionHandler(value.map { Enumerator.anchor(for: $0.int64Value, rootID: self.rootID) })
        }
    }

    // Anchors include the drive's `rootID` so switching accounts always expires old anchors.

    static func anchor(for value: Int64, rootID: String) -> NSFileProviderSyncAnchor {
        NSFileProviderSyncAnchor(Data("bd2:\(rootID):\(value)".utf8))
    }

    static func number(from anchor: NSFileProviderSyncAnchor, expectedRoot: String) -> Int64? {
        guard let text = String(data: anchor.rawValue, encoding: .utf8) else { return nil }
        let prefix = "bd2:\(expectedRoot):"
        guard text.hasPrefix(prefix) else { return nil }
        return Int64(text.dropFirst(prefix.count))
    }

    static func page(for value: Int64) -> NSFileProviderPage {
        NSFileProviderPage(Data("bd:\(value)".utf8))
    }

    /// `nil` for the system's initial pages, which are not ours.
    static func cursor(from page: NSFileProviderPage) -> Int64? {
        decode(page.rawValue)
    }

    private static func decode(_ data: Data) -> Int64? {
        guard let text = String(data: data, encoding: .utf8), text.hasPrefix("bd:") else { return nil }
        return Int64(text.dropFirst(3))
    }

    static func providerError(_ error: Error) -> Error {
        guard let e = error as? EngineError else { return error }
        switch e.code {
        case "cancelled": return CocoaError(.userCancelled)
        case "not_found": return NSFileProviderError(.noSuchItem)
        case "not_signed_in": return NSFileProviderError(.notAuthenticated)
        case "network", "not_enumerated", "paused", "sync_pending", "local_file_changed":
            return NSFileProviderError(.serverUnreachable)
        case "ignored": return NSFileProviderError(.excludedFromSync)
        case "name_taken":
            // `NSFileProviderReplicatedExtension` rejects `.filenameCollision` without
            // `NSFileProviderErrorItemKey`; valid collisions are mapped via
            // `FileProviderExtension.collisionAwareError`. Fall back to `.cannotSynchronize`
            // so `fileproviderd` never enters an internal-error retry loop.
            return NSError(domain: NSFileProviderErrorDomain, code: NSFileProviderError.Code.cannotSynchronize.rawValue,
                           userInfo: [NSLocalizedDescriptionKey: e.message])
        case "not_empty":
            return NSError(domain: NSFileProviderErrorDomain, code: NSFileProviderError.Code.directoryNotEmpty.rawValue,
                           userInfo: [NSLocalizedDescriptionKey: e.message])
        case "access_denied", "locked":
            return NSError(domain: NSCocoaErrorDomain, code: NSFileWriteNoPermissionError,
                           userInfo: [NSLocalizedDescriptionKey: e.message])
        case "quota_exceeded":
            return NSFileProviderError(.insufficientQuota)
        case "read_only", "out_of_scope", "bad_name", "changed", "rejected", "bad_request":
            // Final refusal: retrying would not help.
            return NSError(domain: NSFileProviderErrorDomain, code: NSFileProviderError.Code.cannotSynchronize.rawValue,
                           userInfo: [NSLocalizedDescriptionKey: e.message])
        default: return NSError(domain: NSCocoaErrorDomain, code: NSFileReadUnknownError,
                                userInfo: [NSLocalizedDescriptionKey: e.message])
        }
    }
}

/// Container that is always empty and never changes (the trash, in this prototype).
final class EmptyEnumerator: NSObject, NSFileProviderEnumerator, @unchecked Sendable {
    private static let anchor = NSFileProviderSyncAnchor(Data([0]))

    func invalidate() {}

    func enumerateItems(for observer: NSFileProviderEnumerationObserver, startingAt page: NSFileProviderPage) {
        observer.finishEnumerating(upTo: nil)
    }

    func enumerateChanges(for observer: NSFileProviderChangeObserver, from anchor: NSFileProviderSyncAnchor) {
        observer.finishEnumeratingChanges(upTo: EmptyEnumerator.anchor, moreComing: false)
    }

    func currentSyncAnchor(completionHandler: @escaping (NSFileProviderSyncAnchor?) -> Void) {
        completionHandler(EmptyEnumerator.anchor)
    }
}
