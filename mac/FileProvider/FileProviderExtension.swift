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
    // @unchecked Sendable: `engine`, `rootID`, `watcher`, and `reimportChecked` are
    // synchronized by `stateLock`; lazy engine opening is serialized by `openLock`.
    private let domain: NSFileProviderDomain
    private let log = Logger(subsystem: "betterdrive", category: "fileprovider")
    /// Protects mutable cached state (`engine`, `rootID`, `watcher`, `reimportChecked`).
    private let stateLock = NSLock()
    /// Serializes lazy `Engine` creation and `root` refresh without blocking concurrent reads.
    private let openLock = NSLock()
    /// Concurrent queue for read-only metadata lookups and folder enumerations backed by
    /// the Rust SQLite WAL reader pool.
    private let metadataQueue = DispatchQueue(
        label: "betterdrive.metadata",
        qos: .userInitiated,
        attributes: .concurrent
    )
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
    private var lastSignaledAnchor: Int64?
    private var watching = false
    private let pushQueue = DispatchQueue(label: "betterdrive.push", qos: .utility)
    private var reimportChecked = false
    private static let reimportVersion = 2

    required init(domain: NSFileProviderDomain) {
        self.domain = domain
        super.init()
        if let sharedDir = try? Engine.dataDirectory() {
            BDLog.initialize(sharedDataDir: sharedDir.path, processRole: "fileprovider")
        }
        BDLog.info(
            target: "mac.fp",
            domainId: domain.identifier.rawValue,
            "FileProviderExtension initialized"
        )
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
        BDLog.info(
            target: "mac.fp",
            domainId: domain.identifier.rawValue,
            "FileProviderExtension invalidated"
        )
        stateLock.lock()
        watching = false
        let currentEngine = engine
        stateLock.unlock()
        if let currentEngine {
            try? currentEngine.stopPush()
        }
        transfers.cancelAllOperations()
    }

    /// Clears the cached `rootID` when the engine reports sign-out or an unenumerated drive.
    private func invalidateRootCache(ifNeeded error: Error) {
        guard let e = error as? EngineError,
              e.code == "not_signed_in" || e.code == "not_enumerated"
        else { return }
        stateLock.lock()
        rootID = nil
        stateLock.unlock()
    }

    /// Updates `progress` from byte counts emitted by `bd_call_transfer` without holding locks.
    private static func updateProgress(_ progress: Progress, completed: UInt64, total: UInt64) {
        if total > 0 {
            let clampedTotal = total > UInt64(Int64.max) ? Int64.max : Int64(total)
            if progress.totalUnitCount != clampedTotal {
                progress.totalUnitCount = clampedTotal
            }
        }
        let clampedCompleted = completed > UInt64(Int64.max) ? Int64.max : Int64(completed)
        let currentTotal = progress.totalUnitCount
        progress.completedUnitCount = currentTotal > 0 ? min(clampedCompleted, currentTotal) : clampedCompleted
    }

    /// Enqueues a cancellable transfer operation bound to `progress`.
    /// Cancelling `progress` immediately signals the Rust `CancelHandle` and cancels the queued
    /// operation; if cancelled before starting, `onCancel` is still called so Finder never hangs.
    private func enqueueTransfer(
        progress: Progress,
        onCancel: @escaping () -> Void,
        _ work: @escaping (CancelHandle) -> Void
    ) {
        let cancelHandle = CancelHandle()
        let stateGuard = NSLock()
        var started = false
        var cancelNotified = false

        let op = BlockOperation {
            stateGuard.lock()
            let alreadyCancelled = progress.isCancelled || cancelHandle.isCancelled
            if alreadyCancelled {
                let shouldNotify = !cancelNotified
                cancelNotified = true
                stateGuard.unlock()
                if shouldNotify { onCancel() }
                return
            }
            started = true
            stateGuard.unlock()
            work(cancelHandle)
        }
        op.completionBlock = {
            stateGuard.lock()
            let shouldNotify = !started && !cancelNotified
            if shouldNotify { cancelNotified = true }
            stateGuard.unlock()
            if shouldNotify { onCancel() }
        }
        progress.cancellationHandler = {
            cancelHandle.cancel()
            op.cancel()
        }
        transfers.addOperation(op)
    }

    /// Watches OneDrive via Microsoft Graph Socket.IO push notifications (with a
    /// 60-second safety poll while connected, reverting to 10-second polling when
    /// disconnected). Tracks `lastSignaledAnchor` so Finder is signaled even when
    /// the desktop app wins `refresh.lock` and this process receives `skipped: true`.
    private func startWatching() {
        stateLock.lock()
        watching = true
        stateLock.unlock()
        pushQueue.asyncAfter(deadline: .now() + 5) { [weak self] in
            self?.runWatchLoop()
        }
    }

    private func isWatching() -> Bool {
        stateLock.lock()
        let active = watching
        stateLock.unlock()
        return active
    }

    private func runWatchLoop() {
        while isWatching() {
            let engine: Engine
            do {
                (engine, _) = try self.ready(forceRefreshRoot: true)
            } catch {
                self.invalidateRootCache(ifNeeded: error)
                Thread.sleep(forTimeInterval: 10)
                continue
            }
            let waitReply = try? engine.waitPush(connectedMs: 60_000, fallbackMs: 10_000)
            guard isWatching() else { break }
            let reason = waitReply?.reason ?? "poll"
            if reason == "stopped" {
                break
            }
            let minInterval: UInt64 = (reason == "push") ? 1 : 8
            let reply: EngineRefreshResponse
            do {
                reply = try engine.refresh(minInterval: minInterval)
            } catch {
                self.invalidateRootCache(ifNeeded: error)
                continue
            }
            let upserted = reply.upserted ?? 0
            let deleted = reply.deleted ?? 0
            let permsUpdated = reply.permsUpdated ?? 0
            let anchor = reply.anchor
            stateLock.lock()
            var anchorAdvanced = false
            if let anchor {
                anchorAdvanced = self.lastSignaledAnchor.map { anchor > $0 } ?? false
                if let current = self.lastSignaledAnchor {
                    if anchor > current {
                        self.lastSignaledAnchor = anchor
                    }
                } else {
                    self.lastSignaledAnchor = anchor
                }
            }
            stateLock.unlock()
            if upserted + deleted + permsUpdated > 0 || anchorAdvanced {
                NSFileProviderManager(for: self.domain)?.signalEnumerator(for: .workingSet) { _ in }
            }
        }
    }

    /// Opens the engine once (avoiding Tokio runtime churn) and caches the active
    /// drive `rootID`. Pass `forceRefreshRoot: true` to re-verify against the engine
    /// (used by `startWatching` to detect account switches).
    private func ready(forceRefreshRoot: Bool = false) throws -> (Engine, String) {
        if !forceRefreshRoot {
            stateLock.lock()
            let cachedEngine = engine
            let cachedRoot = rootID
            stateLock.unlock()
            if let cachedEngine, let cachedRoot {
                reimportIfNeeded()
                return (cachedEngine, cachedRoot)
            }
        }

        openLock.lock()
        defer { openLock.unlock() }

        if !forceRefreshRoot {
            stateLock.lock()
            let cachedEngine = engine
            let cachedRoot = rootID
            stateLock.unlock()
            if let cachedEngine, let cachedRoot {
                reimportIfNeeded()
                return (cachedEngine, cachedRoot)
            }
        }

        stateLock.lock()
        var opened = engine
        stateLock.unlock()

        if opened == nil {
            let created = try Engine(dataDirectory: try Engine.dataDirectory(for: domain))
            stateLock.lock()
            engine = created
            stateLock.unlock()
            opened = created
        }
        guard let opened else {
            throw EngineError(code: "internal", message: "could not open engine")
        }

        let root: EngineItem
        do {
            root = try opened.root()
        } catch let error as EngineError where error.code == "not_signed_in" || error.code == "not_enumerated" {
            stateLock.lock()
            rootID = nil
            stateLock.unlock()
            throw error
        }
        let id = root.id

        stateLock.lock()
        let previous = rootID
        rootID = id
        if let previous, previous != id {
            // Switched account: force Finder to re-enumerate under the new root.
            lastSignaledAnchor = nil
        }
        let needAnchor = lastSignaledAnchor == nil
        stateLock.unlock()

        if let previous, previous != id {
            NSFileProviderManager(for: domain)?.signalEnumerator(for: .workingSet) { _ in }
        }
        if needAnchor, let anchor = try? opened.anchor() {
            stateLock.lock()
            if lastSignaledAnchor == nil {
                lastSignaledAnchor = anchor
            }
            stateLock.unlock()
        }
        reimportIfNeeded()
        return (opened, id)
    }

    /// Triggers a one-time local `reimportItems(below: .rootContainer)` after upgrading
    /// so macOS `fileproviderd` refreshes stale read-only `uchg` folder capabilities and
    /// `userInfo` action metadata left over from earlier versions (zero network traffic).
    private func reimportIfNeeded() {
        stateLock.lock()
        if reimportChecked {
            stateLock.unlock()
            return
        }
        reimportChecked = true
        stateLock.unlock()

        let key = "bd_fp_reimport_v_\(domain.identifier.rawValue)"
        let defaults = UserDefaults.standard
        guard defaults.integer(forKey: key) < Self.reimportVersion else { return }
        guard let manager = NSFileProviderManager(for: domain) else { return }
        manager.reimportItems(below: .rootContainer) { [weak self] error in
            if let error {
                self?.log.error("reimportItems failed: \(error.localizedDescription, privacy: .public)")
                guard let self else { return }
                self.stateLock.lock()
                self.reimportChecked = false
                self.stateLock.unlock()
            } else {
                defaults.set(Self.reimportVersion, forKey: key)
            }
        }
    }

    /// Maps `name_taken` into `NSFileProviderError.filenameCollision` with the colliding
    /// item populated (required by `NSFileProviderReplicatedExtension`).
    /// If the colliding item is missing from local SQLite (e.g. created on another device
    /// since the last delta), runs one delta refresh and retries the lookup so macOS never
    /// receives a bare `.filenameCollision` without `NSFileProviderErrorItemKey`.
    private func collisionAwareError(_ error: Error, engine: Engine, parentID: String, name: String, rootID: String) -> Error {
        if let e = error as? EngineError, e.code == "name_taken" {
            let normalizedName = name.precomposedStringWithCanonicalMapping
            if let existing = try? engine.child(parent: parentID, name: normalizedName) {
                let colliding = Item(engineItem: existing, rootID: rootID)
                return NSError.fileProviderErrorForCollision(with: colliding)
            }
            if (try? engine.refresh()) != nil {
                NSFileProviderManager(for: domain)?.signalEnumerator(for: .workingSet) { _ in }
                if let existing = try? engine.child(parent: parentID, name: normalizedName) {
                    let colliding = Item(engineItem: existing, rootID: rootID)
                    return NSError.fileProviderErrorForCollision(with: colliding)
                }
            }
        }
        return Enumerator.providerError(error)
    }

    /// Refreshes remote state and signals Finder's working set after a `"changed"` conflict
    /// so the newer server version appears immediately. Best-effort: refresh failures are
    /// logged and never mask the original conflict error.
    private func refreshAfterConflict(_ engine: Engine) {
        do {
            _ = try engine.refresh()
        } catch {
            log.error("conflict refresh failed: \(error.localizedDescription, privacy: .public)")
        }
        NSFileProviderManager(for: domain)?.signalEnumerator(for: .workingSet) { _ in }
    }

    private func engineID(_ identifier: NSFileProviderItemIdentifier, rootID: String) -> String {
        identifier == .rootContainer ? rootID : identifier.rawValue
    }

    func item(for identifier: NSFileProviderItemIdentifier, request: NSFileProviderRequest,
              completionHandler: @escaping (NSFileProviderItem?, Error?) -> Void) -> Progress {
        let opId = BDLog.nextOpId("fp-item")
        let started = CFAbsoluteTimeGetCurrent()
        let domId = self.domain.identifier.rawValue
        metadataQueue.async {
            do {
                let (engine, rootID) = try self.ready()
                let id = self.engineID(identifier, rootID: rootID)
                let engineItem: EngineItem? = id == rootID ? try engine.root(opId: opId) : try engine.item(id: id, opId: opId)
                let ms = Int((CFAbsoluteTimeGetCurrent() - started) * 1000)
                guard let engineItem else {
                    BDLog.debug(target: "mac.fp", domainId: domId, opId: opId, "item not found", fields: ["duration_ms": ms])
                    completionHandler(nil, NSFileProviderError(.noSuchItem))
                    return
                }
                if ms >= 250 {
                    BDLog.warn(target: "mac.fp", domainId: domId, opId: opId, "slow item lookup", fields: ["duration_ms": ms, "folder": engineItem.folder])
                }
                completionHandler(Item(engineItem: engineItem, rootID: rootID), nil)
            } catch {
                let ms = Int((CFAbsoluteTimeGetCurrent() - started) * 1000)
                self.invalidateRootCache(ifNeeded: error)
                self.log.error("item: \(error.localizedDescription, privacy: .public)")
                BDLog.warn(target: "mac.fp", domainId: domId, opId: opId, "item lookup failed", fields: ["duration_ms": ms, "err": error.localizedDescription])
                completionHandler(nil, Enumerator.providerError(error))
            }
        }
        return Progress()
    }

    func fetchContents(for itemIdentifier: NSFileProviderItemIdentifier, version requestedVersion: NSFileProviderItemVersion?,
                       request: NSFileProviderRequest,
                       completionHandler: @escaping (URL?, NSFileProviderItem?, Error?) -> Void) -> Progress {
        let progress = Progress(totalUnitCount: 1)
        let opId = BDLog.nextOpId("fp-fetch")
        let domId = self.domain.identifier.rawValue
        let started = CFAbsoluteTimeGetCurrent()
        enqueueTransfer(
            progress: progress,
            onCancel: {
                BDLog.info(target: "mac.fp", domainId: domId, opId: opId, "fetchContents cancelled before start")
                completionHandler(nil, nil, CocoaError(.userCancelled))
            }
        ) { cancel in
            var dest: URL?
            do {
                let (engine, rootID) = try self.ready()
                guard let manager = NSFileProviderManager(for: self.domain) else {
                    throw EngineError(code: "internal", message: "domain not found")
                }
                if let meta = try? engine.item(id: itemIdentifier.rawValue, opId: opId),
                   let size = meta.size, size > 0 {
                    progress.totalUnitCount = size
                }
                // The file must be written in the domain's temporary folder: the
                // system then moves it into place without copying it.
                let target = try manager.temporaryDirectoryURL().appendingPathComponent(UUID().uuidString)
                dest = target
                try engine.fetch(id: itemIdentifier.rawValue, dest: target.path, opId: opId, cancel: cancel) { completed, total in
                    Self.updateProgress(progress, completed: completed, total: total)
                }
                if progress.isCancelled || cancel.isCancelled {
                    try? FileManager.default.removeItem(at: target)
                    BDLog.info(target: "mac.fp", domainId: domId, opId: opId, "fetchContents cancelled", fields: ["duration_ms": Int((CFAbsoluteTimeGetCurrent() - started) * 1000)])
                    completionHandler(nil, nil, CocoaError(.userCancelled))
                    return
                }
                guard let fetched = try engine.item(id: itemIdentifier.rawValue, opId: opId) else {
                    throw EngineError(code: "not_found", message: "item gone")
                }
                let item = Item(engineItem: fetched, rootID: rootID)
                progress.completedUnitCount = progress.totalUnitCount
                let ms = Int((CFAbsoluteTimeGetCurrent() - started) * 1000)
                BDLog.info(target: "mac.fp", domainId: domId, opId: opId, "fetchContents complete", fields: ["bytes": fetched.size ?? 0, "duration_ms": ms])
                completionHandler(target, item, nil)
            } catch {
                if let dest { try? FileManager.default.removeItem(at: dest) }
                self.invalidateRootCache(ifNeeded: error)
                let ms = Int((CFAbsoluteTimeGetCurrent() - started) * 1000)
                if progress.isCancelled || cancel.isCancelled {
                    BDLog.info(target: "mac.fp", domainId: domId, opId: opId, "fetchContents cancelled", fields: ["duration_ms": ms])
                    completionHandler(nil, nil, CocoaError(.userCancelled))
                    return
                }
                self.log.error("fetch: \(error.localizedDescription, privacy: .public)")
                BDLog.warn(target: "mac.fp", domainId: domId, opId: opId, "fetchContents failed", fields: ["duration_ms": ms, "err": error.localizedDescription])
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
        let (engine, rootID): (Engine, String)
        do {
            (engine, rootID) = try self.ready()
        } catch let error as EngineError where error.code == "not_enumerated" {
            // Initial sync still in progress: avoid flashing "Server Unreachable" if signed in.
            stateLock.lock()
            let existingEngine = self.engine
            stateLock.unlock()
            if let eng = existingEngine,
               let status = try? eng.status(),
               status.signedIn {
                throw EngineError(code: "sync_pending", message: error.message)
            }
            throw error
        }
        let container: String? =
            containerItemIdentifier == .workingSet ? nil : engineID(containerItemIdentifier, rootID: rootID)
        return Enumerator(
            engine: engine,
            rootID: rootID,
            containerID: container,
            queue: metadataQueue,
            domainID: domain.identifier.rawValue,
            onError: { [weak self] error in self?.invalidateRootCache(ifNeeded: error) }
        )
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
        let opId = BDLog.nextOpId("fp-create")
        let domId = self.domain.identifier.rawValue
        let started = CFAbsoluteTimeGetCurrent()
        // Normalize macOS NFD filenames to NFC so lookups match OneDrive's precomposed names.
        let name = itemTemplate.filename.precomposedStringWithCanonicalMapping
        let parent = itemTemplate.parentItemIdentifier
        let type = itemTemplate.contentType ?? .data
        enqueueTransfer(
            progress: progress,
            onCancel: {
                BDLog.info(target: "mac.fp", domainId: domId, opId: opId, "createItem cancelled before start")
                completionHandler(nil, [], false, CocoaError(.userCancelled))
            }
        ) { cancel in
            var tempEmpty: URL?
            defer {
                if let tempEmpty { try? FileManager.default.removeItem(at: tempEmpty) }
            }
            do {
                let (engine, rootID) = try self.ready()
                let parentID = self.engineID(parent, rootID: rootID)
                let isFolder = type == .folder || (type.conforms(to: .directory) && !type.conforms(to: .package))
                if !isFolder && (type == .symbolicLink || type == .aliasFile || type.conforms(to: .package)) {
                    // Links and packages (apps, libraries…): not synced.
                    completionHandler(nil, [], false, NSFileProviderError(.excludedFromSync))
                    return
                }
                // When macOS retries with `.mayAlreadyExist`, adopt an existing remote child
                // only when its kind, size, and QuickXorHash match the local item; otherwise
                // report a filename collision instead of silently discarding local content.
                if options.contains(.mayAlreadyExist) {
                    if let match = try engine.matchChild(parent: parentID, name: name, folder: isFolder, src: url?.path, opId: opId) {
                        let item = Item(engineItem: match.item, rootID: rootID)
                        if match.matches {
                            progress.completedUnitCount = progress.totalUnitCount
                            BDLog.info(target: "mac.fp", domainId: domId, opId: opId, "createItem adopted existing remote item", fields: ["folder": isFolder, "duration_ms": Int((CFAbsoluteTimeGetCurrent() - started) * 1000)])
                            completionHandler(item, [], false, nil)
                        } else {
                            BDLog.info(target: "mac.fp", domainId: domId, opId: opId, "createItem collision with existing remote item")
                            completionHandler(nil, [], false, NSError.fileProviderErrorForCollision(with: item))
                        }
                        return
                    }
                }
                let created: EngineItem
                do {
                    if isFolder {
                        created = try engine.createFolder(parent: parentID, name: name, opId: opId)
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
                        created = try engine.createFile(
                            parent: parentID,
                            name: name,
                            src: source.path,
                            opId: opId,
                            cancel: cancel
                        ) { completed, total in
                            Self.updateProgress(progress, completed: completed, total: total)
                        }
                    }
                } catch {
                    self.invalidateRootCache(ifNeeded: error)
                    let ms = Int((CFAbsoluteTimeGetCurrent() - started) * 1000)
                    if progress.isCancelled || cancel.isCancelled {
                        BDLog.info(target: "mac.fp", domainId: domId, opId: opId, "createItem cancelled", fields: ["duration_ms": ms])
                        completionHandler(nil, [], false, CocoaError(.userCancelled))
                        return
                    }
                    self.log.error("create \(name, privacy: .public): \(error.localizedDescription, privacy: .public)")
                    BDLog.warn(target: "mac.fp", domainId: domId, opId: opId, "createItem failed", fields: ["folder": isFolder, "duration_ms": ms, "err": error.localizedDescription])
                    completionHandler(nil, [], false, self.collisionAwareError(error, engine: engine, parentID: parentID, name: name, rootID: rootID))
                    return
                }
                let item = Item(engineItem: created, rootID: rootID)
                progress.completedUnitCount = progress.totalUnitCount
                BDLog.info(target: "mac.fp", domainId: domId, opId: opId, "createItem complete", fields: ["folder": isFolder, "bytes": created.size ?? 0, "duration_ms": Int((CFAbsoluteTimeGetCurrent() - started) * 1000)])
                completionHandler(item, [], false, nil)
            } catch {
                self.invalidateRootCache(ifNeeded: error)
                let ms = Int((CFAbsoluteTimeGetCurrent() - started) * 1000)
                if progress.isCancelled || cancel.isCancelled {
                    completionHandler(nil, [], false, CocoaError(.userCancelled))
                    return
                }
                self.log.error("create \(name, privacy: .public): \(error.localizedDescription, privacy: .public)")
                BDLog.warn(target: "mac.fp", domainId: domId, opId: opId, "createItem failed", fields: ["duration_ms": ms, "err": error.localizedDescription])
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
        let opId = BDLog.nextOpId("fp-mod")
        let domId = self.domain.identifier.rawValue
        let started = CFAbsoluteTimeGetCurrent()
        let identifier = item.itemIdentifier
        // Normalize macOS NFD filenames to NFC so renames and collision lookups match OneDrive.
        let name = item.filename.precomposedStringWithCanonicalMapping
        let parent = item.parentItemIdentifier
        enqueueTransfer(
            progress: progress,
            onCancel: {
                BDLog.info(target: "mac.fp", domainId: domId, opId: opId, "modifyItem cancelled before start")
                completionHandler(nil, [], false, CocoaError(.userCancelled))
            }
        ) { cancel in
            var tempEmpty: URL?
            defer {
                if let tempEmpty { try? FileManager.default.removeItem(at: tempEmpty) }
            }
            do {
                let (engine, rootID) = try self.ready()
                let id = self.engineID(identifier, rootID: rootID)
                let targetParentID = self.engineID(parent, rootID: rootID)
                var updated: EngineItem?
                var currentBase = Item.engineVersion(of: version).flatMap { $0.isEmpty ? nil : $0 }
                if changedFields.contains(.parentItemIdentifier) || changedFields.contains(.filename) {
                    if parent == .trashContainer {
                        completionHandler(nil, [], false, self.refused("BetterDrive has no local trash."))
                        return
                    }
                    do {
                        updated = try engine.move(id: id, parent: targetParentID, name: name, base: currentBase, opId: opId)
                    } catch {
                        self.invalidateRootCache(ifNeeded: error)
                        let ms = Int((CFAbsoluteTimeGetCurrent() - started) * 1000)
                        self.log.error("modify \(name, privacy: .public): \(error.localizedDescription, privacy: .public)")
                        BDLog.warn(target: "mac.fp", domainId: domId, opId: opId, "modifyItem move failed", fields: ["duration_ms": ms, "err": error.localizedDescription])
                        completionHandler(nil, [], false, self.collisionAwareError(error, engine: engine, parentID: targetParentID, name: name, rootID: rootID))
                        return
                    }
                    if let movedVersion = updated?.version, !movedVersion.isEmpty {
                        currentBase = movedVersion
                    }
                }
                var shouldFetchContent = false
                if changedFields.contains(.contents) {
                    let source: URL
                    if let newContents {
                        if let size = (try? newContents.resourceValues(forKeys: [.fileSizeKey]).fileSize), size > 0 {
                            progress.totalUnitCount = Int64(size)
                        }
                        source = newContents
                    } else {
                        // Zero-byte truncation: macOS provides no contents URL.
                        guard let manager = NSFileProviderManager(for: self.domain) else {
                            throw EngineError(code: "internal", message: "domain not found")
                        }
                        let empty = try manager.temporaryDirectoryURL().appendingPathComponent(UUID().uuidString)
                        try Data().write(to: empty)
                        tempEmpty = empty
                        source = empty
                    }
                    do {
                        let replaced = try engine.replace(
                            id: id,
                            src: source.path,
                            base: currentBase,
                            opId: opId,
                            cancel: cancel
                        ) { completed, total in
                            Self.updateProgress(progress, completed: completed, total: total)
                        }
                        updated = replaced.item
                        if replaced.conflict != nil {
                            shouldFetchContent = true
                            NSFileProviderManager(for: self.domain)?.signalEnumerator(for: .workingSet) { _ in }
                        }
                    } catch let error as EngineError where error.code == "changed" {
                        self.log.error("modify \(name, privacy: .public): \(error.localizedDescription, privacy: .public)")
                        BDLog.warn(target: "mac.fp", domainId: domId, opId: opId, "modifyItem replace conflict (changed)", fields: ["duration_ms": Int((CFAbsoluteTimeGetCurrent() - started) * 1000)])
                        self.refreshAfterConflict(engine)
                        completionHandler(nil, [], false, Enumerator.providerError(error))
                        return
                    }
                }
                // Other fields (tags, last opened date…) do not go to OneDrive.
                let current = try updated ?? engine.item(id: id, opId: opId)
                guard let current else {
                    completionHandler(nil, [], false, NSFileProviderError(.noSuchItem))
                    return
                }
                let result = Item(engineItem: current, rootID: rootID)
                progress.completedUnitCount = progress.totalUnitCount
                BDLog.info(target: "mac.fp", domainId: domId, opId: opId, "modifyItem complete", fields: ["conflict": shouldFetchContent, "duration_ms": Int((CFAbsoluteTimeGetCurrent() - started) * 1000)])
                completionHandler(result, [], shouldFetchContent, nil)
            } catch {
                self.invalidateRootCache(ifNeeded: error)
                let ms = Int((CFAbsoluteTimeGetCurrent() - started) * 1000)
                if progress.isCancelled || cancel.isCancelled {
                    BDLog.info(target: "mac.fp", domainId: domId, opId: opId, "modifyItem cancelled", fields: ["duration_ms": ms])
                    completionHandler(nil, [], false, CocoaError(.userCancelled))
                    return
                }
                self.log.error("modify \(name, privacy: .public): \(error.localizedDescription, privacy: .public)")
                BDLog.warn(target: "mac.fp", domainId: domId, opId: opId, "modifyItem failed", fields: ["duration_ms": ms, "err": error.localizedDescription])
                completionHandler(nil, [], false, Enumerator.providerError(error))
            }
        }
        return progress
    }

    func deleteItem(identifier: NSFileProviderItemIdentifier, baseVersion version: NSFileProviderItemVersion,
                    options: NSFileProviderDeleteItemOptions = [], request: NSFileProviderRequest,
                    completionHandler: @escaping (Error?) -> Void) -> Progress {
        let progress = Progress(totalUnitCount: 1)
        let opId = BDLog.nextOpId("fp-del")
        let domId = self.domain.identifier.rawValue
        let started = CFAbsoluteTimeGetCurrent()
        enqueueTransfer(
            progress: progress,
            onCancel: { completionHandler(CocoaError(.userCancelled)) }
        ) { _ in
            do {
                let (engine, rootID) = try self.ready()
                let base = Item.engineVersion(of: version).flatMap { $0.isEmpty ? nil : $0 }
                do {
                    try engine.delete(
                        id: self.engineID(identifier, rootID: rootID),
                        base: base,
                        recursive: options.contains(.recursive),
                        opId: opId
                    )
                } catch let error as EngineError where error.code == "changed" {
                    self.log.error("delete: \(error.localizedDescription, privacy: .public)")
                    BDLog.warn(target: "mac.fp", domainId: domId, opId: opId, "deleteItem failed (changed)", fields: ["duration_ms": Int((CFAbsoluteTimeGetCurrent() - started) * 1000)])
                    self.refreshAfterConflict(engine)
                    completionHandler(Enumerator.providerError(error))
                    return
                }
                progress.completedUnitCount = 1
                BDLog.info(target: "mac.fp", domainId: domId, opId: opId, "deleteItem complete", fields: ["recursive": options.contains(.recursive), "duration_ms": Int((CFAbsoluteTimeGetCurrent() - started) * 1000)])
                completionHandler(nil)
            } catch let error as EngineError where error.code == "not_found" {
                // Already deleted elsewhere: the wanted result is reached.
                completionHandler(nil)
            } catch {
                self.invalidateRootCache(ifNeeded: error)
                let ms = Int((CFAbsoluteTimeGetCurrent() - started) * 1000)
                self.log.error("delete: \(error.localizedDescription, privacy: .public)")
                BDLog.warn(target: "mac.fp", domainId: domId, opId: opId, "deleteItem failed", fields: ["duration_ms": ms, "err": error.localizedDescription])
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

    func performAction(identifier actionIdentifier: NSFileProviderExtensionActionIdentifier,
                       onItemsWithIdentifiers itemIdentifiers: [NSFileProviderItemIdentifier],
                       completionHandler: @escaping (Error?) -> Void) -> Progress {
        let progress = Progress(totalUnitCount: 1)
        guard let first = itemIdentifiers.first else {
            progress.completedUnitCount = 1
            completionHandler(nil)
            return progress
        }
        enqueueTransfer(
            progress: progress,
            onCancel: { completionHandler(CocoaError(.userCancelled)) }
        ) { _ in
            do {
                let (engine, rootID) = try self.ready()
                let id = self.engineID(first, rootID: rootID)
                let rawAction = actionIdentifier.rawValue
                if rawAction == Self.actionOpenWithAutoSave {
                    self.performOpenWithAutoSave(
                        engine: engine,
                        itemIdentifier: first,
                        itemID: id,
                        progress: progress,
                        completionHandler: completionHandler
                    )
                    return
                }
                if rawAction == Self.actionCopyLink {
                    let reply = try engine.shareLink(id: id)
                    let urlString = reply.url
                    guard urlString.hasPrefix("https://") else {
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
                let actions = try engine.itemActions(id: id)
                let chosenURL: String?
                switch rawAction {
                case Self.actionShare: chosenURL = actions.share
                case Self.actionManageAccess: chosenURL = actions.manageAccess
                case Self.actionVersionHistory: chosenURL = actions.versionHistory
                default: chosenURL = actions.viewOnline
                }
                guard let urlString = chosenURL,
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
                self.invalidateRootCache(ifNeeded: error)
                self.log.error("action \(actionIdentifier.rawValue, privacy: .public): \(error.localizedDescription, privacy: .public)")
                completionHandler(Enumerator.providerError(error))
            }
        }
        return progress
    }

    /// Resolves the cloud `https://` URL (offline via `bd_office_props_for_path`, then online via
    /// `web_url`), constructs an `ms-word:` / `ms-excel:` / `ms-powerpoint:` URI, and launches
    /// desktop Microsoft Office with AutoSave. Falls back gracefully if offline or Office is absent.
    private func performOpenWithAutoSave(
        engine: Engine,
        itemIdentifier: NSFileProviderItemIdentifier,
        itemID: String,
        progress: Progress,
        completionHandler: @escaping (Error?) -> Void
    ) {
        do {
            let meta = try engine.item(id: itemID)
            let filename = meta?.name ?? ""
            guard OfficeURI.scheme(forFilename: filename) != nil else {
                throw EngineError(code: "bad_request", message: "This file type does not support Office AutoSave.")
            }

            // 1. Try zero-network offline resolution via `bd_office_props_for_path`.
            var remoteURL: String?
            if let props = engine.officeProps(itemID: itemID),
               let wopiSrc = props.wopiSrc,
               wopiSrc.hasPrefix("https://") {
                remoteURL = wopiSrc
            }

            // 2. Fall back to Microsoft Graph `web_url` if offline metadata is unavailable.
            if remoteURL == nil {
                if let reply = try? engine.webUrl(id: itemID),
                   reply.url.hasPrefix("https://") {
                    remoteURL = reply.url
                }
            }

            // 3. If still unavailable (offline or unsynced item), fall back to the local file or report clearly.
            guard let httpsURL = remoteURL,
                  let officeURI = OfficeURI.buildOpenURI(remoteURL: httpsURL, filename: filename),
                  let officeURL = OfficeURI.url(from: officeURI) else {
                if let manager = NSFileProviderManager(for: self.domain) {
                    let sem = DispatchSemaphore(value: 0)
                    var localURL: URL?
                    manager.getUserVisibleURL(for: itemIdentifier) { url, _ in
                        localURL = url
                        sem.signal()
                    }
                    _ = sem.wait(timeout: .now() + 5)
                    if let localURL, FileManager.default.fileExists(atPath: localURL.path) {
                        DispatchQueue.main.async {
                            NSWorkspace.shared.open(localURL)
                        }
                        progress.completedUnitCount = 1
                        completionHandler(nil)
                        return
                    }
                }
                throw EngineError(
                    code: "network",
                    message: "Unable to open with AutoSave: no cloud URL is available yet. Check your connection and make sure the file has finished syncing."
                )
            }

            let webURL = URL(string: httpsURL)
            DispatchQueue.main.async {
                if NSWorkspace.shared.urlForApplication(toOpen: officeURL) != nil {
                    NSWorkspace.shared.open(officeURL, configuration: NSWorkspace.OpenConfiguration()) { _, error in
                        if let error {
                            self.log.error("Office URI open failed: \(error.localizedDescription, privacy: .public)")
                            if let webURL {
                                DispatchQueue.main.async {
                                    NSWorkspace.shared.open(webURL)
                                }
                                progress.completedUnitCount = 1
                                completionHandler(nil)
                            } else {
                                completionHandler(error)
                            }
                        } else {
                            progress.completedUnitCount = 1
                            completionHandler(nil)
                        }
                    }
                } else if let webURL {
                    // Desktop Microsoft Office is not installed: open in Office on the web instead of failing.
                    NSWorkspace.shared.open(webURL)
                    progress.completedUnitCount = 1
                    completionHandler(nil)
                } else {
                    completionHandler(
                        NSError(
                            domain: NSCocoaErrorDomain,
                            code: NSFileReadUnknownError,
                            userInfo: [
                                NSLocalizedDescriptionKey: "Microsoft Office is not installed on this Mac."
                            ]
                        )
                    )
                }
            }
        } catch {
            self.log.error("action openWithAutoSave: \(error.localizedDescription, privacy: .public)")
            completionHandler(Enumerator.providerError(error))
        }
    }
}
