import AppKit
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
    private var reimportChecked = false
    private static let reimportVersion = 2

    required init(domain: NSFileProviderDomain) {
        self.domain = domain
        super.init()
        cleanupStaleTemps()
        // Rights may have changed while the extension was stopped (write
        // folder chosen in the app): ask the system to read the changes
        // again as soon as we start.
        NSFileProviderManager(for: domain)?.signalEnumerator(for: .workingSet) { _ in }
        startWatching()
    }

    /// Removes orphaned temporary download/upload files left behind by a previous crash.
    private func cleanupStaleTemps() {
        guard let manager = NSFileProviderManager(for: domain),
              let dir = try? manager.temporaryDirectoryURL(),
              let items = try? FileManager.default.contentsOfDirectory(
                  at: dir,
                  includingPropertiesForKeys: [.contentModificationDateKey],
                  options: .skipsHiddenFiles
              )
        else { return }
        let cutoff = Date().addingTimeInterval(-3600)
        for url in items {
            let modified = (try? url.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate) ?? .distantPast
            if modified < cutoff {
                try? FileManager.default.removeItem(at: url)
            }
        }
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
            let permsUpdated = (reply["permsUpdated"] as? NSNumber)?.intValue ?? 0
            if upserted + deleted + permsUpdated > 0 {
                NSFileProviderManager(for: self.domain)?.signalEnumerator(for: .workingSet) { _ in }
            }
        }
        timer.resume()
        watcher = timer
    }

    /// Opens the engine once (avoiding Tokio runtime churn) and verifies the active
    /// drive root so sign-out / re-sign-in in the app is picked up cleanly. Call on `queue`.
    private func ready() throws -> (Engine, String) {
        let opened: Engine
        if let existing = engine {
            opened = existing
        } else {
            let created = try Engine(dataDirectory: try Engine.dataDirectory(for: domain))
            engine = created
            opened = created
        }
        let reply: Any
        do {
            reply = try opened.call("root")
        } catch let error as EngineError where error.code == "not_signed_in" || error.code == "not_enumerated" {
            rootID = nil
            throw error
        }
        guard let root = reply as? [String: Any], let id = root["id"] as? String else {
            rootID = nil
            throw EngineError(code: "not_enumerated", message: "The OneDrive has not been read yet.")
        }
        if let previous = rootID, previous != id {
            // Switched account: force Finder to re-enumerate under the new root.
            NSFileProviderManager(for: domain)?.signalEnumerator(for: .workingSet) { _ in }
        }
        rootID = id
        reimportIfNeeded()
        return (opened, id)
    }

    /// Triggers a one-time local `reimportItems(below: .rootContainer)` after upgrading
    /// so macOS `fileproviderd` refreshes stale read-only `uchg` folder capabilities and
    /// `userInfo` action metadata left over from earlier versions (zero network traffic).
    private func reimportIfNeeded() {
        guard !reimportChecked else { return }
        reimportChecked = true
        let key = "bd_fp_reimport_v_\(domain.identifier.rawValue)"
        let defaults = UserDefaults.standard
        guard defaults.integer(forKey: key) < Self.reimportVersion else { return }
        guard let manager = NSFileProviderManager(for: domain) else { return }
        manager.reimportItems(below: .rootContainer) { [weak self] error in
            if let error {
                self?.log.error("reimportItems failed: \(error.localizedDescription, privacy: .public)")
                self?.queue.async { self?.reimportChecked = false }
            } else {
                defaults.set(Self.reimportVersion, forKey: key)
            }
        }
    }

    /// Maps `name_taken` into `NSFileProviderError.filenameCollision` with the colliding
    /// item populated (required by `NSFileProviderReplicatedExtension`).
    private func collisionAwareError(_ error: Error, engine: Engine, parentID: String, name: String, rootID: String) -> Error {
        if let e = error as? EngineError, e.code == "name_taken" {
            if let existing = try? engine.call("child", ["parent": parentID, "name": name]),
               let colliding = Item(json: existing, rootID: rootID) {
                return NSError.fileProviderErrorForCollision(with: colliding)
            }
        }
        return Enumerator.providerError(error)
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
                if let meta = try? engine.call("item", ["id": itemIdentifier.rawValue]) as? [String: Any],
                   let size = (meta["size"] as? NSNumber)?.int64Value, size > 0 {
                    progress.totalUnitCount = size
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
                progress.completedUnitCount = progress.totalUnitCount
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
        let (engine, rootID) = try queue.sync {
            do {
                return try self.ready()
            } catch let error as EngineError where error.code == "not_enumerated" {
                // Initial sync still in progress: avoid flashing "Server Unreachable" if signed in.
                if let eng = self.engine,
                   let status = try? eng.call("status") as? [String: Any],
                   status["signedIn"] as? Bool == true {
                    throw EngineError(code: "sync_pending", message: error.message)
                }
                throw error
            }
        }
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
                // When macOS retries with `.mayAlreadyExist`, return the existing item
                // instead of uploading a 0-byte ghost or failing with a collision.
                if options.contains(.mayAlreadyExist) {
                    if let existing = try? engine.call("child", ["parent": parentID, "name": name]),
                       let item = Item(json: existing, rootID: rootID) {
                        progress.completedUnitCount = progress.totalUnitCount
                        completionHandler(item, [], false, nil)
                        return
                    }
                    if url == nil && type != .folder && !type.conforms(to: .directory) {
                        completionHandler(nil, [], false, NSFileProviderError(.serverUnreachable))
                        return
                    }
                }
                let reply: Any
                do {
                    if type == .folder || type.conforms(to: .directory) && !type.conforms(to: .package) {
                        reply = try engine.call("create_folder", ["parent": parentID, "name": name])
                    } else if type == .symbolicLink || type == .aliasFile || type.conforms(to: .package) {
                        // Links and packages (apps, libraries…): not synced.
                        completionHandler(nil, [], false, NSFileProviderError(.excludedFromSync))
                        return
                    } else {
                        let source: URL
                        if let url {
                            if let size = (try? url.resourceValues(forKeys: [.fileSizeKey]).fileSize), size > 0 {
                                progress.totalUnitCount = Int64(size)
                            }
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
                } catch {
                    self.log.error("create \(name, privacy: .public): \(error.localizedDescription, privacy: .public)")
                    completionHandler(nil, [], false, self.collisionAwareError(error, engine: engine, parentID: parentID, name: name, rootID: rootID))
                    return
                }
                guard let item = Item(json: reply, rootID: rootID) else {
                    throw EngineError(code: "internal", message: "item created but unreadable")
                }
                progress.completedUnitCount = progress.totalUnitCount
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
                let targetParentID = self.engineID(parent, rootID: rootID)
                var reply: Any?
                var moved = false
                if changedFields.contains(.parentItemIdentifier) || changedFields.contains(.filename) {
                    if parent == .trashContainer {
                        completionHandler(nil, [], false, self.refused("BetterDrive has no local trash."))
                        return
                    }
                    do {
                        reply = try engine.call("move", ["id": id, "parent": targetParentID, "name": name])
                    } catch {
                        self.log.error("modify \(name, privacy: .public): \(error.localizedDescription, privacy: .public)")
                        completionHandler(nil, [], false, self.collisionAwareError(error, engine: engine, parentID: targetParentID, name: name, rootID: rootID))
                        return
                    }
                    moved = true
                }
                if changedFields.contains(.contents), let newContents {
                    if let size = (try? newContents.resourceValues(forKeys: [.fileSizeKey]).fileSize), size > 0 {
                        progress.totalUnitCount = Int64(size)
                    }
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
                progress.completedUnitCount = progress.totalUnitCount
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

extension FileProviderExtension: NSFileProviderCustomAction {
    private static let actionOpenWithAutoSave = "io.github.keytrap-x86.betterdrive.action.openWithAutoSave"
    private static let actionShare = "io.github.keytrap-x86.betterdrive.action.share"
    private static let actionCopyLink = "io.github.keytrap-x86.betterdrive.action.copyLink"
    private static let actionManageAccess = "io.github.keytrap-x86.betterdrive.action.manageAccess"
    private static let actionViewOnline = "io.github.keytrap-x86.betterdrive.action.viewOnline"
    private static let actionVersionHistory = "io.github.keytrap-x86.betterdrive.action.versionHistory"

    /// APFS `SF_DATALESS` flag (`0x40000000`) indicating a cloud-only placeholder.
    private static let sfDatalessFlag: UInt32 = 0x4000_0000

    /// Reasons returned by `bd_office_open_uri` that require opening locally to prevent
    /// losing unsynced edits or opening invalid 0-byte placeholders in SharePoint Cobalt.
    private static let localSafetyReasons: Set<String> = [
        "unsynced_local_edits",
        "zero_bytes_local",
        "zero_bytes_remote",
        "missing_remote_hash",
        "not_office_ext",
    ]

    /// Resolves the Finder user-visible URL for an item on a background thread (never call on main thread).
    private func userVisibleURL(for identifier: NSFileProviderItemIdentifier) -> URL? {
        guard let manager = NSFileProviderManager(for: domain) else { return nil }
        let semaphore = DispatchSemaphore(value: 0)
        var resolved: URL?
        manager.getUserVisibleURL(for: identifier) { url, _ in
            resolved = url
            semaphore.signal()
        }
        _ = semaphore.wait(timeout: .now() + 2)
        return resolved
    }

    /// Checks whether `url` is a dataless (cloud-only) APFS placeholder without triggering hydration.
    private static func isDatalessFile(at url: URL) -> Bool {
        var st = stat()
        guard lstat(url.path, &st) == 0 else { return false }
        return (st.st_flags & sfDatalessFlag) != 0
    }

    /// Opens an Office document via `ms-word:` / `ms-excel:` / `ms-powerpoint:` with AutoSave ON,
    /// resolving locally from `state.db` first (zero network calls when `UrlNamespace` is cached),
    /// protecting locally dirty or 0-byte files, and falling back to Office on the web if desktop
    /// Microsoft Office is not installed. Always runs on a background queue.
    private func performOpenWithAutoSave(
        engine: Engine,
        itemIdentifier: NSFileProviderItemIdentifier,
        id: String
    ) throws {
        let localURL = userVisibleURL(for: itemIdentifier)
        let mountPoint = userVisibleURL(for: .rootContainer)?.path
        let isDehydrated = localURL.map(Self.isDatalessFile(at:)) ?? true

        let decision = try engine.officeOpenDecision(
            itemID: id,
            mountPoint: mountPoint,
            localPath: localURL?.path,
            isDehydrated: isDehydrated
        )

        let officeURIString: String
        var fallbackWebURL: URL?

        switch decision {
        case .openCloudUri(let uri):
            officeURIString = uri
        case .openLocal(let reason):
            if Self.localSafetyReasons.contains(reason) {
                self.log.info("openWithAutoSave local fallback (\(reason, privacy: .public)) for \(id, privacy: .public)")
                if let localURL {
                    DispatchQueue.main.async {
                        NSWorkspace.shared.open(localURL)
                    }
                    return
                }
                throw EngineError(
                    code: "cannot_sync",
                    message: "This file has unsynced local changes or is empty and cannot be opened with AutoSave yet."
                )
            }
            // UrlNamespace is not cached yet (e.g. upgraded profile): fall back to Graph `web_url`.
            self.log.info("openWithAutoSave offline miss (\(reason, privacy: .public)); falling back to web_url")
            let webReply = try engine.call("web_url", ["id": id]) as? [String: Any]
            guard let webURLString = webReply?["url"] as? String,
                  webURLString.hasPrefix("https://"),
                  let webURL = URL(string: webURLString)
            else {
                throw EngineError(code: "network", message: "OneDrive returned no link for this file")
            }
            fallbackWebURL = webURL
            let meta = try? engine.call("item", ["id": id]) as? [String: Any]
            let filename = (meta?["name"] as? String) ?? localURL?.lastPathComponent ?? ""
            let canWrite = meta?["canWrite"] as? Bool ?? true
            if let built = Engine.officeURI(remoteURL: webURLString, filename: filename, readOnly: !canWrite) {
                officeURIString = built
            } else {
                DispatchQueue.main.async {
                    NSWorkspace.shared.open(webURL)
                }
                return
            }
        }

        if let officeURL = URL(string: officeURIString),
           NSWorkspace.shared.urlForApplication(toOpen: officeURL) != nil {
            DispatchQueue.main.async {
                NSWorkspace.shared.open(officeURL)
            }
            return
        }

        // Desktop Microsoft Office is not installed (no registered handler for the Office URI scheme):
        // fall back cleanly to Office on the web.
        self.log.info("No desktop Office handler registered for URI; falling back to Office on the web")
        if let webURL = fallbackWebURL {
            DispatchQueue.main.async {
                NSWorkspace.shared.open(webURL)
            }
            return
        }
        let actionsReply = try? engine.call("item_actions", ["id": id]) as? [String: Any]
        if let viewOnline = actionsReply?["viewOnline"] as? String,
           viewOnline.hasPrefix("https://"),
           let webURL = URL(string: viewOnline) {
            DispatchQueue.main.async {
                NSWorkspace.shared.open(webURL)
            }
            return
        }
        if let webReply = try? engine.call("web_url", ["id": id]) as? [String: Any],
           let webURLString = webReply["url"] as? String,
           webURLString.hasPrefix("https://"),
           let webURL = URL(string: webURLString) {
            DispatchQueue.main.async {
                NSWorkspace.shared.open(webURL)
            }
            return
        }
        if let localURL {
            DispatchQueue.main.async {
                NSWorkspace.shared.open(localURL)
            }
            return
        }
        throw EngineError(code: "not_found", message: "Microsoft Office is not installed and the web link is unavailable.")
    }

    func performAction(identifier actionIdentifier: NSFileProviderExtensionActionIdentifier,
                       onItemsWithIdentifiers itemIdentifiers: [NSFileProviderItemIdentifier],
                       completionHandler: @escaping (Error?) -> Void) -> Progress {
        let progress = Progress(totalUnitCount: 1)
        guard let first = itemIdentifiers.first else {
            progress.completedUnitCount = 1
            completionHandler(nil)
            return progress
        }
        enqueueTransfer(progress: progress) {
            if progress.isCancelled {
                completionHandler(CocoaError(.userCancelled))
                return
            }
            do {
                let (engine, rootID) = try self.queue.sync { try self.ready() }
                let id = self.engineID(first, rootID: rootID)
                let rawAction = actionIdentifier.rawValue
                if rawAction == Self.actionOpenWithAutoSave {
                    try self.performOpenWithAutoSave(engine: engine, itemIdentifier: first, id: id)
                    progress.completedUnitCount = 1
                    completionHandler(nil)
                    return
                }
                if rawAction == Self.actionCopyLink {
                    let reply = try engine.call("share_link", ["id": id]) as? [String: Any]
                    guard let urlString = reply?["url"] as? String, urlString.hasPrefix("https://") else {
                        throw EngineError(code: "network", message: "OneDrive returned no sharing link")
                    }
                    DispatchQueue.main.sync {
                        let pb = NSPasteboard.general
                        pb.clearContents()
                        pb.setString(urlString, forType: .string)
                    }
                    progress.completedUnitCount = 1
                    completionHandler(nil)
                    return
                }
                let field: String
                switch rawAction {
                case Self.actionShare: field = "share"
                case Self.actionManageAccess: field = "manageAccess"
                case Self.actionVersionHistory: field = "versionHistory"
                default: field = "viewOnline"
                }
                let reply = try engine.call("item_actions", ["id": id]) as? [String: Any]
                guard let urlString = reply?[field] as? String,
                      urlString.hasPrefix("https://"),
                      let url = URL(string: urlString) else {
                    throw EngineError(code: "network", message: "OneDrive returned no link for action")
                }
                DispatchQueue.main.async {
                    NSWorkspace.shared.open(url)
                }
                progress.completedUnitCount = 1
                completionHandler(nil)
            } catch {
                self.log.error("action \(actionIdentifier.rawValue, privacy: .public): \(error.localizedDescription, privacy: .public)")
                completionHandler(Enumerator.providerError(error))
            }
        }
        return progress
    }
}
