@preconcurrency import FileProvider
import os.log
import UniformTypeIdentifiers

/// The extension macOS loads to show BetterDrive in Finder.
///
/// It lists the OneDrive and downloads a file when it is opened.
/// Creating, modifying and deleting are only possible in the write folder
/// chosen in the app; without it, everything stays read-only.
final class FileProviderExtension: NSObject, NSFileProviderReplicatedExtension, @unchecked Sendable {
    // @unchecked Sendable: all mutable state is only touched on `queue`.
    private let domain: NSFileProviderDomain
    private let log = Logger(subsystem: "betterdrive", category: "fileprovider")
    /// The engine is not reentrant on the database side: one call at a time.
    private let queue = DispatchQueue(label: "betterdrive.engine")
    /// Bounded transfer queue: caps concurrent uploads/downloads without blocking GCD threads on a semaphore.
    private let transfers: OperationQueue = {
        let q = OperationQueue()
        q.name = "betterdrive.transfers"
        q.maxConcurrentOperationCount = 4
        q.qualityOfService = .userInitiated
        return q
    }()
    private var engine: Engine?
    private var rootID: String?
    private var watcher: DispatchSourceTimer?

    required init(domain: NSFileProviderDomain) {
        self.domain = domain
        super.init()
        // Rights may have changed while the extension was stopped (write
        // folder chosen in the app): ask the system to read the changes
        // again as soon as we start.
        NSFileProviderManager(for: domain)?.signalEnumerator(for: .workingSet) { _ in }
        startWatching()
    }

    func invalidate() {
        watcher?.cancel()
        watcher = nil
        transfers.cancelAllOperations()
    }

    /// Enqueues a cancellable transfer operation bound to `progress`.
    private func enqueueTransfer(progress: Progress, _ work: @escaping () -> Void) {
        let op = BlockOperation(block: work)
        progress.cancellationHandler = { op.cancel() }
        transfers.addOperation(op)
    }

    /// While the extension runs, it reads OneDrive again every 10 seconds and
    /// tells the system when something is new. A read with no change is a
    /// single small request. The app does the same: the engine avoids duplicates.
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

    /// Opens the engine on first use. Call on `queue`.
    private func ready() throws -> (Engine, String) {
        if let engine, let rootID { return (engine, rootID) }
        let opened = try Engine(dataDirectory: try Engine.dataDirectory())
        guard let root = try opened.call("root") as? [String: Any], let id = root["id"] as? String else {
            throw EngineError(code: "not_enumerated", message: "The OneDrive has not been read yet.")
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
        enqueueTransfer(progress: progress) {
            if progress.isCancelled {
                completionHandler(nil, nil, CocoaError(.userCancelled))
                return
            }
            var dest: URL?
            do {
                let (engine, rootID) = try self.queue.sync { try self.ready() }
                guard let manager = NSFileProviderManager(for: self.domain) else {
                    throw EngineError(code: "internal", message: "domain not found")
                }
                // The file must be written in the domain's temporary folder: the
                // system then moves it into place without copying it.
                let target = try manager.temporaryDirectoryURL().appendingPathComponent(UUID().uuidString)
                dest = target
                try engine.call("fetch", ["id": itemIdentifier.rawValue, "dest": target.path])
                if progress.isCancelled {
                    try? FileManager.default.removeItem(at: target)
                    completionHandler(nil, nil, CocoaError(.userCancelled))
                    return
                }
                guard let item = Item(json: try engine.call("item", ["id": itemIdentifier.rawValue]), rootID: rootID) else {
                    throw EngineError(code: "not_found", message: "item gone")
                }
                progress.completedUnitCount = 1
                completionHandler(target, item, nil)
            } catch {
                if let dest { try? FileManager.default.removeItem(at: dest) }
                self.log.error("fetch: \(error.localizedDescription, privacy: .public)")
                completionHandler(nil, nil, Enumerator.providerError(error))
            }
        }
        return progress
    }

    func enumerator(for containerItemIdentifier: NSFileProviderItemIdentifier,
                    request: NSFileProviderRequest) throws -> NSFileProviderEnumerator {
        if containerItemIdentifier == .trashContainer {
            // No trash in this prototype: macOS still asks for it on activation.
            return EmptyEnumerator()
        }
        let (engine, rootID) = try queue.sync { try self.ready() }
        let container: String? =
            containerItemIdentifier == .workingSet ? nil : engineID(containerItemIdentifier, rootID: rootID)
        return Enumerator(engine: engine, rootID: rootID, containerID: container, queue: queue)
    }

    // ----- Writes -----
    //
    // The engine refuses everything outside the write folder chosen in the app,
    // and everything while none is chosen: the extension decides nothing here.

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
        enqueueTransfer(progress: progress) {
            if progress.isCancelled {
                completionHandler(nil, [], false, CocoaError(.userCancelled))
                return
            }
            var tempEmpty: URL?
            defer {
                if let tempEmpty { try? FileManager.default.removeItem(at: tempEmpty) }
            }
            do {
                let (engine, rootID) = try self.queue.sync { try self.ready() }
                let parentID = self.engineID(parent, rootID: rootID)
                let reply: Any
                if type == .folder || type.conforms(to: .directory) && !type.conforms(to: .package) {
                    reply = try engine.call("create_folder", ["parent": parentID, "name": name])
                } else if type == .symbolicLink || type == .aliasFile || type.conforms(to: .package) {
                    // Links and packages (apps, libraries…): not synced.
                    completionHandler(nil, [], false, NSFileProviderError(.excludedFromSync))
                    return
                } else {
                    let source: URL
                    if let url {
                        source = url
                    } else {
                        // Empty file: the system provides no content.
                        guard let manager = NSFileProviderManager(for: self.domain) else {
                            throw EngineError(code: "internal", message: "domain not found")
                        }
                        let empty = try manager.temporaryDirectoryURL().appendingPathComponent(UUID().uuidString)
                        try Data().write(to: empty)
                        tempEmpty = empty
                        source = empty
                    }
                    reply = try engine.call("create_file", ["parent": parentID, "name": name, "src": source.path])
                }
                guard let item = Item(json: reply, rootID: rootID) else {
                    throw EngineError(code: "internal", message: "item created but unreadable")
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
        enqueueTransfer(progress: progress) {
            if progress.isCancelled {
                completionHandler(nil, [], false, CocoaError(.userCancelled))
                return
            }
            do {
                let (engine, rootID) = try self.queue.sync { try self.ready() }
                let id = self.engineID(identifier, rootID: rootID)
                var reply: Any?
                var moved = false
                if changedFields.contains(.parentItemIdentifier) || changedFields.contains(.filename) {
                    if parent == .trashContainer {
                        completionHandler(nil, [], false, self.refused("BetterDrive has no local trash."))
                        return
                    }
                    reply = try engine.call("move", ["id": id, "parent": self.engineID(parent, rootID: rootID), "name": name])
                    moved = true
                }
                if changedFields.contains(.contents), let newContents {
                    var params: [String: Any] = ["id": id, "src": newContents.path]
                    // After a move, the version changed because of us: stop comparing it.
                    if !moved, let base = Item.engineVersion(of: version) { params["base"] = base }
                    reply = try engine.call("replace", params)
                }
                // Other fields (tags, last opened date…) do not go to OneDrive.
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
        enqueueTransfer(progress: progress) {
            if progress.isCancelled {
                completionHandler(CocoaError(.userCancelled))
                return
            }
            do {
                let (engine, rootID) = try self.queue.sync { try self.ready() }
                var params: [String: Any] = [
                    "id": self.engineID(identifier, rootID: rootID),
                    "recursive": options.contains(.recursive),
                ]
                if let base = Item.engineVersion(of: version), !base.isEmpty {
                    params["base"] = base
                }
                try engine.call("delete", params)
                progress.completedUnitCount = 1
                completionHandler(nil)
            } catch let error as EngineError where error.code == "not_found" {
                // Already deleted elsewhere: the wanted result is reached.
                completionHandler(nil)
            } catch {
                self.log.error("delete: \(error.localizedDescription, privacy: .public)")
                completionHandler(Enumerator.providerError(error))
            }
        }
        return progress
    }
}
