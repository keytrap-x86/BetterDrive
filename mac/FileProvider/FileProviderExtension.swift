@preconcurrency import FileProvider
import os.log

/// L'extension que macOS charge pour montrer BetterDrive dans le Finder.
///
/// Prototype en lecture seule : on liste le OneDrive et on télécharge un
/// fichier quand il est ouvert. Créer, modifier et supprimer sont refusés,
/// donc rien de ce que fait le Finder ne peut modifier le OneDrive.
final class FileProviderExtension: NSObject, NSFileProviderReplicatedExtension, @unchecked Sendable {
    // @unchecked Sendable : tout l'état mutable n'est touché que sur `queue`.
    private let domain: NSFileProviderDomain
    private let log = Logger(subsystem: "betterdrive", category: "fileprovider")
    /// Le moteur n'est pas réentrant côté base : un seul appel à la fois.
    private let queue = DispatchQueue(label: "betterdrive.engine")
    private var engine: Engine?
    private var rootID: String?

    required init(domain: NSFileProviderDomain) {
        self.domain = domain
        super.init()
    }

    func invalidate() {}

    /// Ouvre le moteur à la première demande. À appeler sur `queue`.
    private func ready() throws -> (Engine, String) {
        if let engine, let rootID { return (engine, rootID) }
        let opened = try Engine(dataDirectory: try Engine.dataDirectory())
        guard let root = try opened.call("root") as? [String: Any], let id = root["id"] as? String else {
            throw EngineError(code: "not_enumerated", message: "Le OneDrive n'a pas encore été lu.")
        }
        engine = opened
        rootID = id
        return (opened, id)
    }

    private func engineID(_ identifier: NSFileProviderItemIdentifier, rootID: String) -> String {
        identifier == .rootContainer ? rootID : identifier.rawValue
    }

    func item(for identifier: NSFileProviderItemIdentifier, request: NSFileProviderRequest,
              completionHandler: @escaping (NSFileProviderItem?, Error?) -> Void) -> Progress {
        queue.async {
            do {
                let (engine, rootID) = try self.ready()
                let id = self.engineID(identifier, rootID: rootID)
                let json = try engine.call(id == rootID ? "root" : "item", id == rootID ? [:] : ["id": id])
                guard let item = Item(json: json, rootID: rootID) else {
                    completionHandler(nil, NSFileProviderError(.noSuchItem))
                    return
                }
                completionHandler(item, nil)
            } catch {
                self.log.error("item: \(error.localizedDescription, privacy: .public)")
                completionHandler(nil, Enumerator.providerError(error))
            }
        }
        return Progress()
    }

    func fetchContents(for itemIdentifier: NSFileProviderItemIdentifier, version requestedVersion: NSFileProviderItemVersion?,
                       request: NSFileProviderRequest,
                       completionHandler: @escaping (URL?, NSFileProviderItem?, Error?) -> Void) -> Progress {
        let progress = Progress(totalUnitCount: 1)
        queue.async {
            do {
                let (engine, rootID) = try self.ready()
                guard let manager = NSFileProviderManager(for: self.domain) else {
                    throw EngineError(code: "internal", message: "domaine introuvable")
                }
                // Le fichier doit être écrit dans le dossier temporaire du domaine :
                // le système le déplace ensuite à sa place sans le recopier.
                let dest = try manager.temporaryDirectoryURL().appendingPathComponent(UUID().uuidString)
                try engine.call("fetch", ["id": itemIdentifier.rawValue, "dest": dest.path])
                guard let item = Item(json: try engine.call("item", ["id": itemIdentifier.rawValue]), rootID: rootID) else {
                    throw EngineError(code: "not_found", message: "élément disparu")
                }
                progress.completedUnitCount = 1
                completionHandler(dest, item, nil)
            } catch {
                self.log.error("fetch: \(error.localizedDescription, privacy: .public)")
                completionHandler(nil, nil, Enumerator.providerError(error))
            }
        }
        return progress
    }

    func enumerator(for containerItemIdentifier: NSFileProviderItemIdentifier,
                    request: NSFileProviderRequest) throws -> NSFileProviderEnumerator {
        if containerItemIdentifier == .trashContainer {
            // Pas de corbeille dans ce prototype : macOS la demande quand même à l'activation.
            return EmptyEnumerator()
        }
        let (engine, rootID) = try queue.sync { try self.ready() }
        let container: String? =
            containerItemIdentifier == .workingSet ? nil : engineID(containerItemIdentifier, rootID: rootID)
        return Enumerator(engine: engine, rootID: rootID, containerID: container, queue: queue)
    }

    // ----- Écritures : refusées dans ce prototype -----

    private var readOnly: Error {
        NSError(domain: NSCocoaErrorDomain, code: NSFeatureUnsupportedError,
                userInfo: [NSLocalizedDescriptionKey: "BetterDrive est en lecture seule dans ce prototype."])
    }

    func createItem(basedOn itemTemplate: NSFileProviderItem, fields: NSFileProviderItemFields, contents url: URL?,
                    options: NSFileProviderCreateItemOptions = [], request: NSFileProviderRequest,
                    completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void) -> Progress {
        completionHandler(nil, [], false, readOnly)
        return Progress()
    }

    func modifyItem(_ item: NSFileProviderItem, baseVersion version: NSFileProviderItemVersion,
                    changedFields: NSFileProviderItemFields, contents newContents: URL?,
                    options: NSFileProviderModifyItemOptions = [], request: NSFileProviderRequest,
                    completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void) -> Progress {
        completionHandler(nil, [], false, readOnly)
        return Progress()
    }

    func deleteItem(identifier: NSFileProviderItemIdentifier, baseVersion version: NSFileProviderItemVersion,
                    options: NSFileProviderDeleteItemOptions = [], request: NSFileProviderRequest,
                    completionHandler: @escaping (Error?) -> Void) -> Progress {
        completionHandler(readOnly)
        return Progress()
    }
}
