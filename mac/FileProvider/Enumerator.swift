@preconcurrency import FileProvider

/// Répond au Finder : « que contient ce dossier ? » et « quoi de neuf ? ».
final class Enumerator: NSObject, NSFileProviderEnumerator, @unchecked Sendable {
    private let engine: Engine
    private let rootID: String
    /// Identifiant OneDrive du dossier énuméré ; `nil` pour l'ensemble de travail.
    private let containerID: String?
    private let queue: DispatchQueue

    init(engine: Engine, rootID: String, containerID: String?, queue: DispatchQueue) {
        self.engine = engine
        self.rootID = rootID
        self.containerID = containerID
        self.queue = queue
    }

    func invalidate() {}

    func enumerateItems(for observer: NSFileProviderEnumerationObserver, startingAt page: NSFileProviderPage) {
        queue.async {
            guard let container = self.containerID else {
                // Ensemble de travail : rien à lister d'emblée, seulement des changements.
                observer.finishEnumerating(upTo: nil)
                return
            }
            do {
                var params: [String: Any] = ["parent": container, "limit": 500]
                if let cursor = Enumerator.cursor(from: page) { params["cursor"] = cursor }
                guard let reply = try self.engine.call("children", params) as? [String: Any] else {
                    throw EngineError(code: "internal", message: "réponse inattendue")
                }
                let items = (reply["items"] as? [Any] ?? []).compactMap { Item(json: $0, rootID: self.rootID) }
                observer.didEnumerate(items)
                if let next = reply["next"] as? NSNumber {
                    observer.finishEnumerating(upTo: Enumerator.page(for: next.int64Value))
                } else {
                    observer.finishEnumerating(upTo: nil)
                }
            } catch {
                observer.finishEnumeratingWithError(Enumerator.providerError(error))
            }
        }
    }

    func enumerateChanges(for observer: NSFileProviderChangeObserver, from anchor: NSFileProviderSyncAnchor) {
        queue.async {
            do {
                guard let from = Enumerator.number(from: anchor) else {
                    // Ancre illisible : le Finder repart d'une énumération complète.
                    observer.finishEnumeratingWithError(NSFileProviderError(.syncAnchorExpired))
                    return
                }
                guard let reply = try self.engine.call("changes", ["anchor": from, "limit": 500]) as? [String: Any] else {
                    throw EngineError(code: "internal", message: "réponse inattendue")
                }
                var updated = (reply["updated"] as? [Any] ?? []).compactMap { Item(json: $0, rootID: self.rootID) }
                if let container = self.containerID {
                    let wanted: NSFileProviderItemIdentifier =
                        container == self.rootID ? .rootContainer : NSFileProviderItemIdentifier(container)
                    updated = updated.filter { $0.parentItemIdentifier == wanted }
                }
                let deleted = (reply["deleted"] as? [String] ?? []).map { NSFileProviderItemIdentifier($0) }
                if !updated.isEmpty { observer.didUpdate(updated) }
                if !deleted.isEmpty { observer.didDeleteItems(withIdentifiers: deleted) }
                let newAnchor = (reply["anchor"] as? NSNumber)?.int64Value ?? from
                let more = reply["more"] as? Bool ?? false
                observer.finishEnumeratingChanges(upTo: Enumerator.anchor(for: newAnchor), moreComing: more)
            } catch {
                observer.finishEnumeratingWithError(Enumerator.providerError(error))
            }
        }
    }

    func currentSyncAnchor(completionHandler: @escaping (NSFileProviderSyncAnchor?) -> Void) {
        queue.async {
            let value = (try? self.engine.call("anchor")) as? NSNumber
            completionHandler(value.map { Enumerator.anchor(for: $0.int64Value) })
        }
    }

    // Les ancres et les curseurs de page sont des nombres, écrits en texte.

    static func anchor(for value: Int64) -> NSFileProviderSyncAnchor {
        NSFileProviderSyncAnchor(Data("bd:\(value)".utf8))
    }

    static func number(from anchor: NSFileProviderSyncAnchor) -> Int64? {
        decode(anchor.rawValue)
    }

    static func page(for value: Int64) -> NSFileProviderPage {
        NSFileProviderPage(Data("bd:\(value)".utf8))
    }

    /// `nil` pour les pages initiales du système, qui ne sont pas les nôtres.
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
        case "not_found": return NSFileProviderError(.noSuchItem)
        case "not_signed_in": return NSFileProviderError(.notAuthenticated)
        case "network": return NSFileProviderError(.serverUnreachable)
        case "ignored": return NSFileProviderError(.excludedFromSync)
        case "read_only", "out_of_scope", "bad_name", "name_taken", "changed", "rejected", "bad_request":
            // Refus définitif : réessayer ne servirait à rien.
            return NSError(domain: NSFileProviderErrorDomain, code: NSFileProviderError.Code.cannotSynchronize.rawValue,
                           userInfo: [NSLocalizedDescriptionKey: e.message])
        default: return NSError(domain: NSCocoaErrorDomain, code: NSFileReadUnknownError,
                                userInfo: [NSLocalizedDescriptionKey: e.message])
        }
    }
}

/// Conteneur toujours vide et sans changement (la corbeille, dans ce prototype).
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
