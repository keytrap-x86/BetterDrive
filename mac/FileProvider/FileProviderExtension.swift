@preconcurrency import FileProvider
import os.log
import UniformTypeIdentifiers

/// L'extension que macOS charge pour montrer BetterDrive dans le Finder.
///
/// On liste le OneDrive et on télécharge un fichier quand il est ouvert.
/// Créer, modifier et supprimer ne sont possibles que dans le dossier
/// d'écriture choisi dans l'app ; sans lui, tout reste en lecture seule.
final class FileProviderExtension: NSObject, NSFileProviderReplicatedExtension, @unchecked Sendable {
    // @unchecked Sendable : tout l'état mutable n'est touché que sur `queue`.
    private let domain: NSFileProviderDomain
    private let log = Logger(subsystem: "betterdrive", category: "fileprovider")
    /// Le moteur n'est pas réentrant côté base : un seul appel à la fois.
    private let queue = DispatchQueue(label: "betterdrive.engine")
    /// Envois et téléchargements : plusieurs à la fois, le moteur ne tient sa
    /// base que le temps de vérifier puis d'enregistrer.
    private let transfers = DispatchQueue(label: "betterdrive.transfers", attributes: .concurrent)
    private let slots = DispatchSemaphore(value: 4)
    private var engine: Engine?
    private var rootID: String?
    private var watcher: DispatchSourceTimer?

    required init(domain: NSFileProviderDomain) {
        self.domain = domain
        super.init()
        // Les droits ont pu changer pendant que l'extension était arrêtée
        // (dossier d'écriture choisi dans l'app) : on demande au système de
        // relire les changements dès le démarrage.
        NSFileProviderManager(for: domain)?.signalEnumerator(for: .workingSet) { _ in }
        startWatching()
    }

    func invalidate() {
        watcher?.cancel()
        watcher = nil
    }

    /// Tant que l'extension tourne, elle relit OneDrive toutes les 10 secondes
    /// et prévient le système s'il y a du nouveau. Une relecture sans changement
    /// est une seule petite requête. L'app fait de même : le moteur évite les doublons.
    private func startWatching() {
        let timer = DispatchSource.makeTimerSource(queue: DispatchQueue.global(qos: .utility))
        timer.schedule(deadline: .now() + 5, repeating: 10, leeway: .seconds(2))
        timer.setEventHandler { [weak self] in
            guard let self, let (engine, _) = try? self.queue.sync(execute: { try self.ready() }) else { return }
            guard let reply = try? engine.call("refresh", ["min_interval": 8]) as? [String: Any] else { return }
            let upserted = (reply["upserted"] as? NSNumber)?.intValue ?? 0
            let deleted = (reply["deleted"] as? NSNumber)?.intValue ?? 0
            if upserted + deleted > 0 {
                NSFileProviderManager(for: self.domain)?.signalEnumerator(for: .workingSet) { _ in }
            }
        }
        timer.resume()
        watcher = timer
    }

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
        transfers.async {
            self.slots.wait()
            defer { self.slots.signal() }
            do {
                let (engine, rootID) = try self.queue.sync { try self.ready() }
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

    // ----- Écritures -----
    //
    // Le moteur refuse tout ce qui sort du dossier d'écriture choisi dans l'app,
    // et tout tant qu'aucun n'est choisi : l'extension ne décide de rien ici.

    private func refused(_ message: String) -> Error {
        NSError(domain: NSFileProviderErrorDomain, code: NSFileProviderError.Code.cannotSynchronize.rawValue,
                userInfo: [NSLocalizedDescriptionKey: message])
    }

    func createItem(basedOn itemTemplate: NSFileProviderItem, fields: NSFileProviderItemFields, contents url: URL?,
                    options: NSFileProviderCreateItemOptions = [], request: NSFileProviderRequest,
                    completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void) -> Progress {
        let progress = Progress(totalUnitCount: 1)
        let name = itemTemplate.filename
        let parent = itemTemplate.parentItemIdentifier
        let type = itemTemplate.contentType ?? .data
        transfers.async {
            self.slots.wait()
            defer { self.slots.signal() }
            do {
                let (engine, rootID) = try self.queue.sync { try self.ready() }
                let parentID = self.engineID(parent, rootID: rootID)
                let reply: Any
                if type == .folder || type.conforms(to: .directory) && !type.conforms(to: .package) {
                    reply = try engine.call("create_folder", ["parent": parentID, "name": name])
                } else if type == .symbolicLink || type == .aliasFile || type.conforms(to: .package) {
                    // Liens et paquets (apps, bibliothèques…) : pas dans ce prototype.
                    completionHandler(nil, [], false, NSFileProviderError(.excludedFromSync))
                    return
                } else {
                    var source = url
                    if source == nil {
                        // Fichier vide : le système ne fournit pas de contenu.
                        guard let manager = NSFileProviderManager(for: self.domain) else {
                            throw EngineError(code: "internal", message: "domaine introuvable")
                        }
                        let empty = try manager.temporaryDirectoryURL().appendingPathComponent(UUID().uuidString)
                        try Data().write(to: empty)
                        source = empty
                    }
                    reply = try engine.call("create_file", ["parent": parentID, "name": name, "src": source!.path])
                }
                guard let item = Item(json: reply, rootID: rootID) else {
                    throw EngineError(code: "internal", message: "élément créé mais illisible")
                }
                progress.completedUnitCount = 1
                completionHandler(item, [], false, nil)
            } catch {
                self.log.error("create \(name, privacy: .public): \(error.localizedDescription, privacy: .public)")
                completionHandler(nil, [], false, Enumerator.providerError(error))
            }
        }
        return progress
    }

    func modifyItem(_ item: NSFileProviderItem, baseVersion version: NSFileProviderItemVersion,
                    changedFields: NSFileProviderItemFields, contents newContents: URL?,
                    options: NSFileProviderModifyItemOptions = [], request: NSFileProviderRequest,
                    completionHandler: @escaping (NSFileProviderItem?, NSFileProviderItemFields, Bool, Error?) -> Void) -> Progress {
        let progress = Progress(totalUnitCount: 1)
        let identifier = item.itemIdentifier
        let name = item.filename
        let parent = item.parentItemIdentifier
        transfers.async {
            self.slots.wait()
            defer { self.slots.signal() }
            do {
                let (engine, rootID) = try self.queue.sync { try self.ready() }
                let id = self.engineID(identifier, rootID: rootID)
                var reply: Any?
                var moved = false
                if changedFields.contains(.parentItemIdentifier) || changedFields.contains(.filename) {
                    if parent == .trashContainer {
                        completionHandler(nil, [], false, self.refused("BetterDrive n'a pas de corbeille locale."))
                        return
                    }
                    reply = try engine.call("move", ["id": id, "parent": self.engineID(parent, rootID: rootID), "name": name])
                    moved = true
                }
                if changedFields.contains(.contents), let newContents {
                    var params: [String: Any] = ["id": id, "src": newContents.path]
                    // Après un déplacement, la version a changé par notre fait : on ne la compare plus.
                    if !moved, let base = Item.engineVersion(of: version) { params["base"] = base }
                    reply = try engine.call("replace", params)
                }
                // Les autres champs (étiquettes, date d'ouverture…) ne vont pas sur OneDrive.
                let current = try reply ?? engine.call("item", ["id": id])
                guard let result = Item(json: current, rootID: rootID) else {
                    completionHandler(nil, [], false, NSFileProviderError(.noSuchItem))
                    return
                }
                progress.completedUnitCount = 1
                completionHandler(result, [], false, nil)
            } catch {
                self.log.error("modify \(name, privacy: .public): \(error.localizedDescription, privacy: .public)")
                completionHandler(nil, [], false, Enumerator.providerError(error))
            }
        }
        return progress
    }

    func deleteItem(identifier: NSFileProviderItemIdentifier, baseVersion version: NSFileProviderItemVersion,
                    options: NSFileProviderDeleteItemOptions = [], request: NSFileProviderRequest,
                    completionHandler: @escaping (Error?) -> Void) -> Progress {
        let progress = Progress(totalUnitCount: 1)
        transfers.async {
            self.slots.wait()
            defer { self.slots.signal() }
            do {
                let (engine, rootID) = try self.queue.sync { try self.ready() }
                try engine.call("delete", ["id": self.engineID(identifier, rootID: rootID)])
                progress.completedUnitCount = 1
                completionHandler(nil)
            } catch let error as EngineError where error.code == "not_found" {
                // Déjà supprimé ailleurs : le résultat voulu est atteint.
                completionHandler(nil)
            } catch {
                self.log.error("delete: \(error.localizedDescription, privacy: .public)")
                completionHandler(Enumerator.providerError(error))
            }
        }
        return progress
    }
}
