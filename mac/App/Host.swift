import AppKit
@preconcurrency import FileProvider
import ServiceManagement
import Sparkle
import UniformTypeIdentifiers
import UserNotifications

/// Converts a C enum constant imported from `bd_app.h` to its `Int32` ABI value.
private func cEnum<T: RawRepresentable>(_ value: T) -> Int32 where T.RawValue: BinaryInteger {
    Int32(value.rawValue)
}

/// Collects a single page of items from `NSFileProviderManager.enumeratorForMaterializedItems()`.
private final class MaterializedCollector: NSObject, NSFileProviderEnumerationObserver {
    var items: [NSFileProviderItem] = []
    var nextPage: NSFileProviderPage?
    var error: Error?
    private let sem = DispatchSemaphore(value: 0)

    func didEnumerate(_ updatedItems: [NSFileProviderItemProtocol]) {
        items.append(contentsOf: updatedItems)
    }

    func finishEnumerating(upTo nextPage: NSFileProviderPage?) {
        self.nextPage = nextPage
        sem.signal()
    }

    func finishEnumeratingWithError(_ error: Error) {
        self.error = error
        sem.signal()
    }

    func wait(timeoutSeconds: Double = 30) -> Bool {
        sem.wait(timeout: .now() + timeoutSeconds) == .success
    }
}

enum HostBytesResult {
    case success(UInt64)
    case failure(String)
}

/// macOS services for the BetterDrive window (written in Rust, crates/bd-app):
/// Finder folders (one File Provider domain per account), menu bar icon, updates, launch at login.
/// Registered with Rust once at process startup via `HostServices.registerHost()` (`BdHostVTable`).
final class HostServices: NSObject, UNUserNotificationCenterDelegate {
    static let shared = HostServices()

    private struct DomainEntry {
        var domain: NSFileProviderDomain?
        /// Folder state reported to Rust (`BdFolderState`).
        var state: Int32 = cEnum(BdFolderState_Unknown)
        var cachedPath: String?
        /// Incremented whenever `setFolder` runs so stale XPC callbacks cannot overwrite it.
        var generation: UInt64 = 0
    }

    private var statusItem: NSStatusItem?
    private var summaryItem: NSMenuItem?
    private var pauseItem: NSMenuItem?
    private var actionItems: [NSMenuItem] = []
    private var updater: SPUStandardUpdaterController?

    // On-demand UI child process (`--ui-window`) coordination:
    // Parent owns the menu bar icon + Sparkle + background sync (zero GPUI/Metal);
    // UI child runs GPUI while open and exits on window close to release 100% of GPU/UI RAM.
    private static let ipcPrefix = "\u{001E}BDIPC:"
    private(set) var isUIChild = false
    private let uiProcessLock = NSLock()
    private var uiProcess: Process?
    private var uiStdinPipe: Pipe?
    private var uiStdoutPipe: Pipe?
    private var uiStdoutBuffer = Data()
    private let ipcWriteLock = NSLock()

    private let lock = NSLock()
    private var domains: [String: DomainEntry] = [
        Engine.primaryDomainID: DomainEntry()
    ]
    private var knownDomainsLoaded = false
    private var checkingDomains = false
    private var reimportRequested: Set<String> = []
    private static let domainReimportVersion = 2
    private var urlHandlerInstalled = false
    /// Preserves any menu summary/alert/paused state set before `ready()` builds the status item.
    private var currentSummary = "BetterDrive"
    private var currentAlert = false
    private var currentPaused = false

    override init() {
        super.init()
        if let dir = try? Engine.dataDirectory() {
            let role = CommandLine.arguments.contains("--ui-window") ? "mac-ui" : "mac-host"
            BDLog.initialize(sharedDataDir: dir.path, processRole: role)
        }
        refreshDomainState()
    }

    private var info: [String: Any] { Bundle.main.infoDictionary ?? [:] }

    /// No updates without a public key and a feed, nor for the development build
    /// (.dev), which must not replace itself with a published version.
    var updatesAvailable: Bool {
        let key = info["SUPublicEDKey"] as? String ?? ""
        let feed = info["SUFeedURL"] as? String ?? ""
        let isDev = (Bundle.main.bundleIdentifier ?? "").hasSuffix(".dev")
        return !key.isEmpty && !feed.isEmpty && !isDev
    }

    var version: String {
        "\(info["CFBundleShortVersionString"] as? String ?? "?") (\(info["CFBundleVersion"] as? String ?? "?"))"
    }

    /// Reads a non-empty managed or user preference string from `UserDefaults.standard`
    /// (MDM configuration profiles installed in `/Library/Managed Preferences/` take
    /// automatic precedence over user defaults without modifying the signed app bundle).
    private func managedString(_ key: String) -> String {
        guard let value = UserDefaults.standard.string(forKey: key)?
            .trimmingCharacters(in: .whitespacesAndNewlines),
            !value.isEmpty
        else {
            return ""
        }
        return value
    }

    var managedClientID: String { managedString("BDClientID") }

    var clientID: String {
        let managed = managedClientID
        if !managed.isEmpty {
            return managed
        }
        return info["BDClientID"] as? String ?? ""
    }

    var tenantID: String { managedString("BDTenantID") }
    var cloud: String { managedString("BDCloud") }
    var authorityURL: String { managedString("BDAuthorityURL") }
    var graphBaseURL: String { managedString("BDGraphBaseURL") }

    // MARK: Finder folders (per-account File Provider domains)

    private static func defaultDisplayName(for domainID: String) -> String {
        Engine.defaultDisplayName(forDomainID: domainID)
    }

    private func resolvedDomain(for domainID: String, displayName: String? = nil) -> NSFileProviderDomain {
        if displayName == nil {
            lock.lock()
            let existing = domains[domainID]?.domain
            lock.unlock()
            if let existing {
                return existing
            }
        }
        return NSFileProviderDomain(
            identifier: NSFileProviderDomainIdentifier(domainID),
            displayName: displayName ?? Self.defaultDisplayName(for: domainID)
        )
    }

    private func refreshDomainState() {
        lock.lock()
        if checkingDomains {
            lock.unlock()
            return
        }
        checkingDomains = true
        var capturedGens: [String: UInt64] = [:]
        for (id, entry) in domains {
            capturedGens[id] = entry.generation
        }
        lock.unlock()

        NSFileProviderManager.getDomainsWithCompletionHandler { [weak self] activeDomains, error in
            guard let self else { return }
            var toRefreshPath: [(String, NSFileProviderDomain)] = []
            self.lock.lock()
            self.checkingDomains = false
            if error == nil {
                self.knownDomainsLoaded = true
                var presentByID: [String: NSFileProviderDomain] = [:]
                for dom in activeDomains {
                    presentByID[dom.identifier.rawValue] = dom
                }
                for (id, dom) in presentByID {
                    let prevGen = capturedGens[id] ?? 0
                    let curGen = self.domains[id]?.generation ?? 0
                    if curGen == prevGen {
                        var entry = self.domains[id] ?? DomainEntry()
                        entry.domain = dom
                        entry.state = cEnum(BdFolderState_Enabled)
                        self.domains[id] = entry
                        toRefreshPath.append((id, dom))
                    }
                }
                for id in Array(self.domains.keys) where presentByID[id] == nil {
                    let prevGen = capturedGens[id] ?? 0
                    if self.domains[id]?.generation == prevGen {
                        self.domains[id]?.state = cEnum(BdFolderState_Disabled)
                        self.domains[id]?.domain = nil
                        self.domains[id]?.cachedPath = nil
                    }
                }
            }
            self.lock.unlock()
            for (id, dom) in toRefreshPath {
                self.refreshFolderPath(domainID: id, domain: dom)
                self.reimportDomainIfNeeded(domainID: id, domain: dom)
            }
        }
    }

    /// Nudges `fileproviderd` once per upgrade to re-read cached folder capabilities and
    /// `userInfo` from local `state.db`, clearing stale read-only (`uchg`) locks from older versions.
    private func reimportDomainIfNeeded(domainID: String, domain: NSFileProviderDomain) {
        let key = "bd_host_reimport_v_\(domainID)"
        let defaults = UserDefaults.standard
        guard defaults.integer(forKey: key) < Self.domainReimportVersion else { return }
        lock.lock()
        let alreadyRequested = !reimportRequested.insert(domainID).inserted
        lock.unlock()
        guard !alreadyRequested else { return }
        NSFileProviderManager(for: domain)?.reimportItems(below: .rootContainer) { [weak self] error in
            if error == nil {
                defaults.set(Self.domainReimportVersion, forKey: key)
            } else {
                self?.lock.lock()
                self?.reimportRequested.remove(domainID)
                self?.lock.unlock()
            }
        }
    }

    private func refreshFolderPath(domainID: String, domain: NSFileProviderDomain) {
        NSFileProviderManager(for: domain)?.getUserVisibleURL(for: .rootContainer) { [weak self] url, _ in
            guard let self, let url else { return }
            self.lock.lock()
            var entry = self.domains[domainID] ?? DomainEntry()
            entry.cachedPath = url.path
            self.domains[domainID] = entry
            self.lock.unlock()
        }
    }

    func currentFolderPath(domainID: String) -> String? {
        lock.lock()
        let entry = domains[domainID]
        let path = entry?.cachedPath
        let enabled = entry?.state == cEnum(BdFolderState_Enabled)
        let dom = entry?.domain
        lock.unlock()
        if path == nil && enabled {
            refreshFolderPath(domainID: domainID, domain: dom ?? resolvedDomain(for: domainID))
        }
        return path
    }

    /// Last known state for `domainID`; refreshes from macOS asynchronously without flooding XPC.
    func currentFolderState(domainID: String) -> Int32 {
        lock.lock()
        let state: Int32
        if let entry = domains[domainID] {
            state = entry.state
        } else {
            let initial: Int32 = knownDomainsLoaded ? cEnum(BdFolderState_Disabled) : cEnum(BdFolderState_Unknown)
            domains[domainID] = DomainEntry(state: initial)
            state = initial
        }
        lock.unlock()
        refreshDomainState()
        return state
    }

    /// Adds or removes a domain's Finder folder and waits for macOS to answer. Never call from the main thread.
    func setFolder(domainID: String, displayName: String, enabled: Bool) -> String? {
        precondition(!Thread.isMainThread, "setFolder must not block the main thread")
        let started = CFAbsoluteTimeGetCurrent()
        let opId = BDLog.nextOpId("domain")
        BDLog.info(target: "mac.host", domainId: domainID, opId: opId, "setFolder requested", fields: ["enabled": enabled])
        lock.lock()
        var entry = domains[domainID] ?? DomainEntry()
        entry.generation &+= 1
        domains[domainID] = entry
        lock.unlock()

        func runAdd(_ dom: NSFileProviderDomain) -> (NSError?, Bool) {
            let done = DispatchSemaphore(value: 0)
            var failure: NSError?
            NSFileProviderManager.add(dom) { error in
                failure = error as NSError?
                done.signal()
            }
            if done.wait(timeout: .now() + 30) == .timedOut {
                return (nil, true)
            }
            return (failure, false)
        }

        var activeDomain: NSFileProviderDomain?
        var failureMessage: String?

        if enabled {
            let chosenName = displayName.isEmpty ? Self.defaultDisplayName(for: domainID) : displayName
            var target = NSFileProviderDomain(
                identifier: NSFileProviderDomainIdentifier(domainID),
                displayName: chosenName
            )
            var (err, timedOut) = runAdd(target)
            if timedOut {
                return "Finder did not answer in time"
            }
            // If another domain or preserved folder already took this displayName, disambiguate once.
            if let nsErr = err,
               domainID != Engine.primaryDomainID,
               nsErr.domain == NSCocoaErrorDomain,
               nsErr.code == NSFileWriteFileExistsError {
                target = NSFileProviderDomain(
                    identifier: NSFileProviderDomainIdentifier(domainID),
                    displayName: "\(chosenName) (\(domainID))"
                )
                (err, timedOut) = runAdd(target)
                if timedOut {
                    return "Finder did not answer in time"
                }
            }
            if let err {
                failureMessage = err.localizedDescription
            } else {
                activeDomain = target
            }
        } else {
            let target = resolvedDomain(for: domainID)
            let done = DispatchSemaphore(value: 0)
            var failure: String?
            // Preserve unsent local files instead of failing with "dirty user data".
            NSFileProviderManager.remove(target, mode: .preserveDirtyUserData) { _, error in
                failure = error?.localizedDescription
                done.signal()
            }
            if done.wait(timeout: .now() + 30) == .timedOut {
                return "Finder did not answer in time"
            }
            failureMessage = failure
        }

        if failureMessage == nil {
            lock.lock()
            var updated = domains[domainID] ?? DomainEntry()
            updated.generation &+= 1
            updated.state = enabled ? cEnum(BdFolderState_Enabled) : cEnum(BdFolderState_Disabled)
            updated.domain = activeDomain
            if !enabled { updated.cachedPath = nil }
            domains[domainID] = updated
            lock.unlock()
            if let dom = activeDomain {
                refreshFolderPath(domainID: domainID, domain: dom)
            }
            BDLog.info(target: "mac.host", domainId: domainID, opId: opId, "setFolder complete", fields: ["enabled": enabled, "duration_ms": Int((CFAbsoluteTimeGetCurrent() - started) * 1000)])
        } else {
            BDLog.warn(target: "mac.host", domainId: domainID, opId: opId, "setFolder failed", fields: ["enabled": enabled, "duration_ms": Int((CFAbsoluteTimeGetCurrent() - started) * 1000), "err": failureMessage ?? ""])
        }
        return failureMessage
    }

    /// Tells Finder that something changed (no effect while the folder is not enabled).
    func signal(domainID: String) {
        BDLog.debug(target: "mac.host", domainId: domainID, "signaling FileProvider workingSet")
        let dom = resolvedDomain(for: domainID)
        NSFileProviderManager(for: dom)?.signalEnumerator(for: .workingSet) { _ in }
    }

    // MARK: On-demand UI child process (--ui-window)

    /// Configures this process as the ephemeral GPUI window child spawned by the
    /// resident menu-bar parent. Starts reading newline-delimited commands on stdin.
    func configureAsUIChild() {
        isUIChild = true
        DispatchQueue.global(qos: .utility).async {
            while let line = Swift.readLine(strippingNewline: true) {
                switch line {
                case "show":
                    bd_app_command(cEnum(BdAppCommand_ShowWindow))
                    onMain { NSApp.activate(ignoringOtherApps: true) }
                case "refresh":
                    bd_app_command(cEnum(BdAppCommand_Refresh))
                case "open_folder":
                    bd_app_command(cEnum(BdAppCommand_OpenFolder))
                case "toggle_pause":
                    bd_app_command(cEnum(BdAppCommand_TogglePause))
                case "quit":
                    bd_app_command(cEnum(BdAppCommand_Quit))
                    return
                default:
                    break
                }
            }
            // Parent exited (stdin EOF): exit cleanly so an orphaned UI child never lingers.
            bd_app_command(cEnum(BdAppCommand_Quit))
        }
    }

    private func emitIPC(_ payload: [String: Any]) {
        guard isUIChild,
              let data = try? JSONSerialization.data(withJSONObject: payload),
              let json = String(data: data, encoding: .utf8)
        else { return }
        let line = Self.ipcPrefix + json + "\n"
        guard let bytes = line.data(using: .utf8) else { return }
        ipcWriteLock.lock()
        defer { ipcWriteLock.unlock() }
        try? FileHandle.standardOutput.write(contentsOf: bytes)
    }

    func requestQuitAll() {
        if isUIChild {
            emitIPC(["op": "quit_all"])
        } else {
            onMain { self.quit() }
        }
    }

    /// Spawns `--ui-window` on demand, or activates the existing UI child if already open.
    func openUIWindow() {
        guard !isUIChild else {
            bd_app_command(cEnum(BdAppCommand_ShowWindow))
            onMain { NSApp.activate(ignoringOtherApps: true) }
            return
        }
        uiProcessLock.lock()
        if let proc = uiProcess, proc.isRunning {
            let pid = proc.processIdentifier
            let pipe = uiStdinPipe
            uiProcessLock.unlock()
            sendCommandLine("show", via: pipe)
            onMain {
                NSRunningApplication(processIdentifier: pid)?
                    .activate(options: [.activateIgnoringOtherApps, .activateAllWindows])
            }
            return
        }
        guard let executableURL = Bundle.main.executableURL else {
            uiProcessLock.unlock()
            return
        }
        let proc = Process()
        proc.executableURL = executableURL
        proc.arguments = ["--ui-window"]
        var env = ProcessInfo.processInfo.environment
        env["BD_UI_CHILD"] = "1"
        proc.environment = env

        let inPipe = Pipe()
        let outPipe = Pipe()
        proc.standardInput = inPipe
        proc.standardOutput = outPipe

        uiStdoutBuffer.removeAll(keepingCapacity: false)
        outPipe.fileHandleForReading.readabilityHandler = { [weak self] handle in
            let chunk = handle.availableData
            guard let self else { return }
            if chunk.isEmpty {
                handle.readabilityHandler = nil
                return
            }
            self.handleChildStdout(chunk)
        }

        proc.terminationHandler = { [weak self] finished in
            guard let self else { return }
            outPipe.fileHandleForReading.readabilityHandler = nil
            self.uiProcessLock.lock()
            let wasCurrent = (self.uiProcess === finished)
            if wasCurrent {
                self.uiProcess = nil
                self.uiStdinPipe = nil
                self.uiStdoutPipe = nil
                self.uiStdoutBuffer.removeAll(keepingCapacity: false)
            }
            self.uiProcessLock.unlock()
            if wasCurrent {
                bd_app_daemon_set_ui_open(false)
            }
        }

        do {
            bd_app_daemon_set_ui_open(true)
            try proc.run()
            uiProcess = proc
            uiStdinPipe = inPipe
            uiStdoutPipe = outPipe
            uiProcessLock.unlock()
        } catch {
            uiProcessLock.unlock()
            bd_app_daemon_set_ui_open(false)
        }
    }

    private func sendCommandLine(_ command: String, via pipe: Pipe?) {
        guard let pipe, let data = "\(command)\n".data(using: .utf8) else { return }
        try? pipe.fileHandleForWriting.write(contentsOf: data)
    }

    private func handleChildStdout(_ chunk: Data) {
        uiProcessLock.lock()
        uiStdoutBuffer.append(chunk)
        var lines: [String] = []
        while let nl = uiStdoutBuffer.firstIndex(of: 0x0A) {
            let lineData = uiStdoutBuffer.subdata(in: uiStdoutBuffer.startIndex..<nl)
            uiStdoutBuffer.removeSubrange(uiStdoutBuffer.startIndex...nl)
            if let line = String(data: lineData, encoding: .utf8) {
                lines.append(line)
            }
        }
        uiProcessLock.unlock()

        for line in lines where line.hasPrefix(Self.ipcPrefix) {
            let jsonText = String(line.dropFirst(Self.ipcPrefix.count))
            guard let data = jsonText.data(using: .utf8),
                  let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                  let op = obj["op"] as? String
            else { continue }
            switch op {
            case "menu":
                if let summary = obj["summary"] as? String {
                    let alert = obj["alert"] as? Bool ?? false
                    let paused = obj["paused"] as? Bool ?? false
                    onMain { self.setMenu(summary: summary, alert: alert, paused: paused) }
                }
            case "labels":
                if let titles = obj["titles"] as? [String], titles.count >= 7 {
                    onMain { self.setMenuLabels(titles) }
                }
            case "check_updates":
                onMain { self.checkUpdates() }
            case "quit_all":
                onMain { self.quit() }
            default:
                break
            }
        }
    }

    func terminateUIChild() {
        uiProcessLock.lock()
        let proc = uiProcess
        let pipe = uiStdinPipe
        uiProcess = nil
        uiStdinPipe = nil
        uiStdoutPipe = nil
        uiProcessLock.unlock()
        guard let proc, proc.isRunning else { return }
        sendCommandLine("quit", via: pipe)
        try? pipe?.fileHandleForWriting.close()
        // Wait briefly for clean GPUI teardown, then terminate if still alive.
        let deadline = Date().addingTimeInterval(1.0)
        while proc.isRunning && Date() < deadline {
            Thread.sleep(forTimeInterval: 0.02)
        }
        if proc.isRunning {
            proc.terminate()
        }
    }

    // MARK: Menu bar and updates

    /// Call once the app has launched, on the main thread.
    func ready() {
        if isUIChild {
            // The resident parent already owns NSStatusItem, Sparkle, and notification delegation.
            return
        }
        installURLHandler()
        if statusItem != nil {
            return
        }
        UNUserNotificationCenter.current().delegate = self
        if updatesAvailable {
            updater = SPUStandardUpdaterController(startingUpdater: true, updaterDelegate: nil, userDriverDelegate: nil)
        }
        let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
        let menu = NSMenu()
        let summary = NSMenuItem(title: "BetterDrive", action: nil, keyEquivalent: "")
        summary.isEnabled = false
        menu.addItem(summary)
        menu.addItem(.separator())
        // Titles come from the window or daemon, in the active language: see setMenuLabels.
        let open = entry(labels[0], #selector(openWindow))
        let folder = entry(labels[1], #selector(openFolderFromMenu))
        let pause = entry(currentPaused ? labels[3] : labels[2], #selector(togglePause))
        let refresh = entry(labels[4], #selector(refreshNow))
        let updates = entry(labels[5], #selector(checkUpdates))
        updates.isEnabled = updatesAvailable
        let quit = entry(labels[6], #selector(quit))
        menu.addItem(open)
        menu.addItem(folder)
        menu.addItem(pause)
        menu.addItem(refresh)
        menu.addItem(updates)
        menu.addItem(.separator())
        menu.addItem(quit)
        pauseItem = pause
        actionItems = [open, folder, pause, refresh, updates, quit]
        menu.autoenablesItems = false
        item.menu = menu
        statusItem = item
        summaryItem = summary
        setMenu(summary: currentSummary, alert: currentAlert, paused: currentPaused)
        refreshDomainState()
    }

    private func entry(_ title: String, _ action: Selector) -> NSMenuItem {
        let item = NSMenuItem(title: title, action: action, keyEquivalent: "")
        item.target = self
        return item
    }

    /// Titles of the menu entries: open, open folder, pause, resume, refresh, check for updates, quit.
    private var labels = [
        "Open BetterDrive",
        "Open folder",
        "Pause syncing",
        "Resume syncing",
        "Refresh now",
        "Check for updates…",
        "Quit BetterDrive",
    ]

    func setMenuLabels(_ titles: [String]) {
        guard titles.count >= 7 else { return }
        if isUIChild {
            emitIPC(["op": "labels", "titles": titles])
            return
        }
        labels = titles
        if actionItems.count == 6 {
            actionItems[0].title = titles[0]
            actionItems[1].title = titles[1]
            actionItems[2].title = currentPaused ? titles[3] : titles[2]
            actionItems[3].title = titles[4]
            actionItems[4].title = titles[5]
            actionItems[5].title = titles[6]
        }
    }

    /// BetterDrive's own icon (filled cloud with a double chevron), as a template
    /// image: macOS tints it for a light or dark menu bar.
    func setMenu(summary: String, alert: Bool, paused: Bool) {
        if isUIChild {
            if summary == currentSummary && alert == currentAlert && paused == currentPaused {
                return
            }
            currentSummary = summary
            currentAlert = alert
            currentPaused = paused
            emitIPC(["op": "menu", "summary": summary, "alert": alert, "paused": paused])
            return
        }
        if summary == currentSummary && alert == currentAlert && paused == currentPaused && statusItem?.button?.toolTip != nil {
            return
        }
        currentSummary = summary
        currentAlert = alert
        currentPaused = paused
        summaryItem?.title = summary
        pauseItem?.title = paused ? labels[3] : labels[2]
        let image = NSImage(named: alert ? "MenuIconAlert" : "MenuIcon")
        image?.isTemplate = true
        statusItem?.button?.image = image
        let label = "BetterDrive — \(summary)"
        statusItem?.button?.toolTip = label
        statusItem?.button?.setAccessibilityLabel(label)
    }

    @objc private func openWindow() {
        openUIWindow()
    }

    @objc private func openFolderFromMenu() {
        if isUIChild {
            bd_app_command(cEnum(BdAppCommand_OpenFolder))
            return
        }
        uiProcessLock.lock()
        let running = uiProcess?.isRunning == true
        let pipe = uiStdinPipe
        uiProcessLock.unlock()
        if running {
            sendCommandLine("open_folder", via: pipe)
        } else {
            openFolder(domainID: Engine.primaryDomainID)
        }
    }

    @objc private func togglePause() {
        if isUIChild {
            bd_app_command(cEnum(BdAppCommand_TogglePause))
            return
        }
        uiProcessLock.lock()
        let running = uiProcess?.isRunning == true
        let pipe = uiStdinPipe
        uiProcessLock.unlock()
        if running {
            sendCommandLine("toggle_pause", via: pipe)
        } else {
            bd_app_daemon_toggle_pause()
        }
    }

    @objc private func refreshNow() {
        if isUIChild {
            bd_app_command(cEnum(BdAppCommand_Refresh))
            return
        }
        uiProcessLock.lock()
        let running = uiProcess?.isRunning == true
        let pipe = uiStdinPipe
        uiProcessLock.unlock()
        if running {
            sendCommandLine("refresh", via: pipe)
        } else {
            bd_app_daemon_refresh()
        }
    }

    @objc func checkUpdates() {
        BDLog.info(target: "mac.host", "checkUpdates triggered", fields: ["is_ui_child": isUIChild])
        if isUIChild {
            emitIPC(["op": "check_updates"])
            return
        }
        updater?.checkForUpdates(nil)
    }

    @objc private func quit() {
        if !isUIChild {
            terminateUIChild()
            bd_app_daemon_stop()
        }
        NSApp.terminate(nil)
    }

    func setWindowVisible(_ visible: Bool) {
        onMain {
            let policy: NSApplication.ActivationPolicy = visible ? .regular : .accessory
            if NSApp.activationPolicy() != policy {
                NSApp.setActivationPolicy(policy)
            }
            if visible {
                if NSApp.isHidden {
                    NSApp.unhide(nil)
                }
                for window in NSApp.windows where window.isMiniaturized {
                    window.deminiaturize(nil)
                }
                NSApp.activate(ignoringOtherApps: true)
                for window in NSApp.windows where window.canBecomeMain {
                    window.makeKeyAndOrderFront(nil)
                }
            }
        }
    }

    /// True when macOS launched the app automatically via `SMAppService.mainApp` at login.
    func launchedAsLoginItem() -> Bool {
        guard let event = NSAppleEventManager.shared().currentAppleEvent,
              event.eventID == kAEOpenApplication,
              let prop = event.paramDescriptor(forKeyword: keyAEPropData)
        else { return false }
        return prop.typeCodeValue == keyAELaunchedAsLogInItem
    }

    // MARK: SharePoint odopen:// Sync links

    /// Registers an Apple Event handler (`kInternetEventClass`, `kAEGetURL`) so both
    /// cold-start and warm-start `odopen://` link launches are captured reliably.
    func installURLHandler() {
        onMain {
            guard !self.urlHandlerInstalled else { return }
            self.urlHandlerInstalled = true
            NSAppleEventManager.shared().setEventHandler(
                self,
                andSelector: #selector(self.handleGetURLEvent(_:withReplyEvent:)),
                forEventClass: AEEventClass(kInternetEventClass),
                andEventID: AEEventID(kAEGetURL)
            )
        }
    }

    @objc private func handleGetURLEvent(
        _ event: NSAppleEventDescriptor,
        withReplyEvent replyEvent: NSAppleEventDescriptor
    ) {
        guard let urlString = event.paramDescriptor(forKeyword: AEKeyword(keyDirectObject))?.stringValue else {
            return
        }
        handleIncomingURL(urlString)
    }

    /// Forwards an incoming URL to Rust (`bd_app_open_link`) for validation and persistence,
    /// then brings up the UI window when accepted.
    func handleIncomingURL(_ urlString: String) {
        let accepted = urlString.withCString { bd_app_open_link($0) }
        if accepted != 0 && !isUIChild {
            openUIWindow()
        }
    }

    // MARK: UNUserNotificationCenterDelegate

    func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        didReceive response: UNNotificationResponse,
        withCompletionHandler completionHandler: @escaping () -> Void
    ) {
        openWindow()
        completionHandler()
    }

    func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        willPresent notification: UNNotification,
        withCompletionHandler completionHandler: @escaping (UNNotificationPresentationOptions) -> Void
    ) {
        completionHandler([.banner])
    }

    // MARK: Official OneDrive app

    /// The stand-alone app and the one from the Mac App Store.
    private let oneDriveIdentifiers = ["com.microsoft.OneDrive", "com.microsoft.OneDrive-mac"]

    /// Bit 0: installed. Bit 1: running.
    func oneDriveState() -> Int32 {
        var state: Int32 = 0
        for identifier in oneDriveIdentifiers {
            if NSWorkspace.shared.urlForApplication(withBundleIdentifier: identifier) != nil { state |= 1 }
            if !NSRunningApplication.runningApplications(withBundleIdentifier: identifier).isEmpty { state |= 3 }
        }
        return state
    }

    /// Asks OneDrive to quit and waits up to ten seconds. Never call from the main thread.
    /// Fails fast if App Sandbox rejects `app.terminate()` so setup never stalls for 10 seconds.
    func quitOneDrive() -> Bool {
        if oneDriveState() & 2 == 0 { return true }
        let done = DispatchSemaphore(value: 0)
        var anyAccepted = false
        DispatchQueue.main.async {
            for identifier in self.oneDriveIdentifiers {
                for app in NSRunningApplication.runningApplications(withBundleIdentifier: identifier) {
                    if app.terminate() { anyAccepted = true }
                }
            }
            done.signal()
        }
        _ = done.wait(timeout: .now() + 2)
        if !anyAccepted {
            return oneDriveState() & 2 == 0
        }
        for _ in 0..<40 {
            if oneDriveState() & 2 == 0 { return true }
            Thread.sleep(forTimeInterval: 0.25)
        }
        return false
    }

    func launchOneDrive() -> Bool {
        for identifier in oneDriveIdentifiers {
            if let url = NSWorkspace.shared.urlForApplication(withBundleIdentifier: identifier) {
                onMain {
                    NSWorkspace.shared.openApplication(
                        at: url, configuration: NSWorkspace.OpenConfiguration(), completionHandler: nil)
                }
                return true
            }
        }
        return false
    }

    /// macOS does not let an app change another app's login item: show the list to the person.
    func openLoginItems() {
        if let url = URL(string: "x-apple.systempreferences:com.apple.LoginItems-Settings.extension") {
            NSWorkspace.shared.open(url)
        }
    }

    // MARK: SharePoint odopen:// link routing

    /// Claims `odopen://` as the default handler for BetterDrive. Non-blocking; safe on any thread.
    func takeSyncLinks() -> Bool {
        let appURL = Bundle.main.bundleURL
        NSWorkspace.shared.setDefaultApplication(at: appURL, toOpenURLsWithScheme: "odopen") { _ in }
        return true
    }

    /// Restores official OneDrive as the `odopen://` handler when OneDrive is installed.
    func restoreSyncLinksToOneDrive() -> Bool {
        for identifier in oneDriveIdentifiers {
            if let url = NSWorkspace.shared.urlForApplication(withBundleIdentifier: identifier) {
                NSWorkspace.shared.setDefaultApplication(at: url, toOpenURLsWithScheme: "odopen") { _ in }
                return true
            }
        }
        return false
    }

    // MARK: User-consented CloudStorage audit & unsynced file copy

    private static let cloudStorageBookmarkFile = "cloudstorage-bookmark.dat"
    private static let sfDataless: UInt32 = 0x4000_0000

    /// Resolves the real user's `~/Library/CloudStorage` via `getpwuid(getuid())`
    /// rather than the App Sandbox container `HOME`.
    private func realUserCloudStorageURL() -> URL? {
        guard let pw = getpwuid(getuid()), let homePtr = pw.pointee.pw_dir else {
            return nil
        }
        let realHome = String(cString: homePtr)
        guard !realHome.isEmpty else { return nil }
        return URL(fileURLWithPath: realHome, isDirectory: true)
            .appendingPathComponent("Library", isDirectory: true)
            .appendingPathComponent("CloudStorage", isDirectory: true)
    }

    private func cloudStorageBookmarkURL() -> URL? {
        guard let dir = try? Engine.dataDirectory() else { return nil }
        return dir.appendingPathComponent(Self.cloudStorageBookmarkFile)
    }

    private func saveCloudStorageBookmark(for url: URL) -> Bool {
        guard let bookmarkFile = cloudStorageBookmarkURL() else { return false }
        guard let data = try? url.bookmarkData(
            options: [.withSecurityScope, .securityScopeAllowOnlyReadAccess],
            includingResourceValuesForKeys: nil,
            relativeTo: nil
        ) else {
            return false
        }
        do {
            try data.write(to: bookmarkFile, options: .atomic)
            return true
        } catch {
            return false
        }
    }

    /// Resolves the stored app-scoped security-scoped bookmark, starts accessing it,
    /// executes `body`, and immediately releases access via `stopAccessingSecurityScopedResource()`.
    private func withCloudStorageAccess<T>(_ body: (URL) throws -> T) -> T? {
        guard let bookmarkFile = cloudStorageBookmarkURL(),
              let data = try? Data(contentsOf: bookmarkFile)
        else {
            return nil
        }
        var isStale = false
        guard let url = try? URL(
            resolvingBookmarkData: data,
            options: [.withSecurityScope],
            relativeTo: nil,
            bookmarkDataIsStale: &isStale
        ) else {
            return nil
        }
        let accessing = url.startAccessingSecurityScopedResource()
        guard accessing else { return nil }
        defer { url.stopAccessingSecurityScopedResource() }
        if isStale {
            _ = saveCloudStorageBookmark(for: url)
        }
        return try? body(url)
    }

    /// Prompts the user with `NSOpenPanel` pre-navigated to the real `~/Library/CloudStorage`
    /// directory and stores a read-only app-scoped security-scoped bookmark on confirmation.
    func requestCloudStorageAccess(prompt: String?, message: String?) -> Bool {
        let work: () -> Bool = {
            let panel = NSOpenPanel()
            panel.canChooseFiles = false
            panel.canChooseDirectories = true
            panel.allowsMultipleSelection = false
            panel.canCreateDirectories = false
            panel.showsHiddenFiles = false
            if let prompt, !prompt.isEmpty {
                panel.prompt = prompt
            }
            if let message, !message.isEmpty {
                panel.message = message
            }
            if let cloudStorage = self.realUserCloudStorageURL() {
                panel.directoryURL = cloudStorage
            }
            NSApp.activate(ignoringOtherApps: true)
            let response = panel.runModal()
            guard response == .OK, let selected = panel.url else {
                return false
            }
            return self.saveCloudStorageBookmark(for: selected)
        }
        if Thread.isMainThread {
            return work()
        } else {
            return DispatchQueue.main.sync(execute: work)
        }
    }

    private struct ScannedOneDriveFolder: Encodable {
        let name: String
        let path: String
        let hydrated_files: UInt64
        let hydrated_bytes: UInt64
        let dehydrated_files: UInt64
        let modified_local_count: UInt64
        let personal_vault: Bool
        let office_locks: Int
        let materialized_files: [String]
        let shared_library: Bool
    }

    private struct CloudStorageInventoryPayload: Encodable {
        let granted: Bool
        let drives: [ScannedOneDriveFolder]
    }

    /// Metadata-only check returning whether a regular file URL is 100% locally materialized.
    /// Uses `URLResourceValues` and `lstat(SF_DATALESS)` without ever opening or hydrating the file.
    private static func inspectFileMaterialization(at url: URL, values: URLResourceValues) -> (materialized: Bool, size: UInt64, metadataModified: Bool) {
        let status = values.ubiquitousItemDownloadingStatus
        let logicalSize = UInt64(max(0, values.fileSize ?? 0))
        let allocatedSize = UInt64(max(0, values.fileAllocatedSize ?? 0))

        var st = stat()
        let isDataless: Bool
        if url.withUnsafeFileSystemRepresentation({ $0.map { lstat($0, &st) } }) == 0 {
            isDataless = (st.st_flags & sfDataless) != 0
        } else {
            isDataless = true
        }

        if status == .notDownloaded || isDataless || (logicalSize > 0 && allocatedSize == 0) {
            return (false, logicalSize, false)
        }

        let isUploaded = values.ubiquitousItemIsUploaded ?? true
        let hasConflicts = values.ubiquitousItemHasUnresolvedConflicts ?? false
        let metadataModified = (!isUploaded) || hasConflicts
        return (true, logicalSize, metadataModified)
    }

    /// Enumerates granted `OneDrive-*` directories using metadata-only `URLResourceValues`
    /// so cloud-only placeholders never hydrate. Immediately releases security-scoped access.
    func scanCloudStorageInventory() -> String {
        let empty = "{\"granted\":false,\"drives\":[]}"
        let payload: CloudStorageInventoryPayload? = withCloudStorageAccess { rootURL in
            let fm = FileManager.default
            let candidateFolders: [URL]
            if rootURL.lastPathComponent.hasPrefix("OneDrive-") {
                candidateFolders = [rootURL]
            } else {
                let children = (try? fm.contentsOfDirectory(
                    at: rootURL,
                    includingPropertiesForKeys: [.isDirectoryKey, .isSymbolicLinkKey],
                    options: [.skipsHiddenFiles]
                )) ?? []
                candidateFolders = children.filter { child in
                    guard child.lastPathComponent.hasPrefix("OneDrive-") else { return false }
                    let rv = try? child.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey])
                    return rv?.isDirectory == true && rv?.isSymbolicLink != true
                }
            }

            var scanTargets: [(url: URL, sharedLibrary: Bool)] = []
            for candidate in candidateFolders {
                if candidate.lastPathComponent.lowercased().hasPrefix("onedrive-sharedlibraries-") {
                    let subdirs = ((try? fm.contentsOfDirectory(
                        at: candidate,
                        includingPropertiesForKeys: [.isDirectoryKey, .isSymbolicLinkKey],
                        options: [.skipsHiddenFiles]
                    )) ?? []).filter { child in
                        let rv = try? child.resourceValues(forKeys: [.isDirectoryKey, .isSymbolicLinkKey])
                        return rv?.isDirectory == true && rv?.isSymbolicLink != true
                    }
                    if subdirs.isEmpty {
                        scanTargets.append((candidate, true))
                    } else {
                        for subdir in subdirs {
                            scanTargets.append((subdir, true))
                        }
                    }
                } else {
                    scanTargets.append((candidate, false))
                }
            }

            let keys: Set<URLResourceKey> = [
                .isRegularFileKey,
                .isDirectoryKey,
                .isSymbolicLinkKey,
                .ubiquitousItemDownloadingStatusKey,
                .ubiquitousItemIsUploadedKey,
                .ubiquitousItemHasUnresolvedConflictsKey,
                .fileSizeKey,
                .fileAllocatedSizeKey,
            ]

            var drives: [ScannedOneDriveFolder] = []
            for target in scanTargets {
                let folder = target.url
                var hydratedFiles: UInt64 = 0
                var hydratedBytes: UInt64 = 0
                var dehydratedFiles: UInt64 = 0
                var modifiedLocalCount: UInt64 = 0
                var personalVault = false
                var officeLocks = 0
                var materializedRelPaths: [String] = []

                let basePath = folder.standardizedFileURL.path
                let basePrefix = basePath.hasSuffix("/") ? basePath : basePath + "/"

                if let enumerator = fm.enumerator(
                    at: folder,
                    includingPropertiesForKeys: Array(keys),
                    options: [.skipsPackageDescendants]
                ) {
                    while let next = enumerator.nextObject() as? URL {
                        let name = next.lastPathComponent
                        if name == ".DS_Store" || name.hasPrefix("._") {
                            continue
                        }
                        if name.caseInsensitiveCompare("Personal Vault") == .orderedSame
                            || name.caseInsensitiveCompare("Coffre-fort personnel") == .orderedSame
                        {
                            personalVault = true
                            enumerator.skipDescendants()
                            continue
                        }
                        guard let values = try? next.resourceValues(forKeys: keys) else {
                            continue
                        }
                        if values.isSymbolicLink == true {
                            enumerator.skipDescendants()
                            continue
                        }
                        if values.isDirectory == true {
                            continue
                        }
                        guard values.isRegularFile == true else { continue }
                        if name.hasPrefix("~$") {
                            officeLocks += 1
                            continue
                        }

                        let info = Self.inspectFileMaterialization(at: next, values: values)
                        if info.materialized {
                            hydratedFiles += 1
                            hydratedBytes &+= info.size
                            if info.metadataModified {
                                modifiedLocalCount += 1
                            }
                            let fullPath = next.standardizedFileURL.path
                            if fullPath.hasPrefix(basePrefix) {
                                let rel = String(fullPath.dropFirst(basePrefix.count))
                                if !rel.isEmpty {
                                    materializedRelPaths.append(rel)
                                }
                            }
                        } else {
                            dehydratedFiles += 1
                        }
                    }
                }

                drives.append(ScannedOneDriveFolder(
                    name: folder.lastPathComponent,
                    path: folder.path,
                    hydrated_files: hydratedFiles,
                    hydrated_bytes: hydratedBytes,
                    dehydrated_files: dehydratedFiles,
                    modified_local_count: modifiedLocalCount,
                    personal_vault: personalVault,
                    office_locks: officeLocks,
                    materialized_files: materializedRelPaths,
                    shared_library: target.sharedLibrary
                ))
            }

            drives.sort { $0.name < $1.name }
            return CloudStorageInventoryPayload(granted: true, drives: drives)
        }

        guard let payload,
              let jsonData = try? JSONEncoder().encode(payload),
              let jsonStr = String(data: jsonData, encoding: .utf8)
        else {
            return empty
        }
        return jsonStr
    }

    /// Runs `callback` while holding the user-consented read-only CloudStorage security-scoped
    /// bookmark, and immediately calls `stopAccessingSecurityScopedResource()` when it returns.
    func withCloudStorageAccessForRust(
        callback: BdBookmarkCallback,
        ctx: UnsafeMutableRawPointer?
    ) -> Int32 {
        return withCloudStorageAccess { url in
            url.path.withCString { cPath in
                callback(ctx, cPath)
            }
        } ?? -1
    }

    private struct UnsyncedCopyFailurePayload: Encodable {
        let path: String
        let reason: String
    }

    private struct UnsyncedCopyReportPayload: Encodable {
        let copied: UInt64
        let conflict_copies: UInt64
        let failed_files: [UnsyncedCopyFailurePayload]
        let fatal_error: String?
    }

    private static func encodeCopyReport(_ report: UnsyncedCopyReportPayload) -> String {
        if let data = try? JSONEncoder().encode(report),
           let str = String(data: data, encoding: .utf8)
        {
            return str
        }
        return "{\"copied\":0,\"conflict_copies\":0,\"failed_files\":[],\"fatal_error\":\"Failed to encode copy report\"}"
    }

    private static func conflictCopyCandidateName(fileName: String, attempt: Int) -> String {
        let suffix = attempt <= 1 ? " (unsynced copy)" : " (unsynced copy \(attempt))"
        if let dotIdx = fileName.lastIndex(of: "."), dotIdx > fileName.startIndex {
            let stem = fileName[..<dotIdx]
            let ext = fileName[dotIdx...]
            return "\(stem)\(suffix)\(ext)"
        }
        return "\(fileName)\(suffix)"
    }

    private static func posixErrorMessage(_ code: Int32) -> String {
        if let cStr = Darwin.strerror(code) {
            return String(cString: cStr)
        }
        return "POSIX error \(code)"
    }

    /// Streams a single verified materialized file from `srcURL` into `dstURL` using a bounded
    /// 64 KiB buffer. Never overwrites an existing destination: on `EEXIST`, atomically allocates
    /// a unique conflict-copy filename (`name (unsynced copy).ext`, `name (unsynced copy 2).ext`, …).
    /// Returns `true` when written as a conflict copy, or throws on any read/write/open/close error.
    private static func streamCopySingleFile(from srcURL: URL, to dstURL: URL) throws -> Bool {
        let srcFD = srcURL.withUnsafeFileSystemRepresentation { ptr -> Int32 in
            guard let ptr else {
                Darwin.errno = EINVAL
                return -1
            }
            return Darwin.open(ptr, O_RDONLY | O_NOFOLLOW)
        }
        if srcFD < 0 {
            throw NSError(
                domain: NSPOSIXErrorDomain,
                code: Int(Darwin.errno),
                userInfo: [NSLocalizedDescriptionKey: posixErrorMessage(Darwin.errno)]
            )
        }
        defer { _ = Darwin.close(srcFD) }

        var st = stat()
        if Darwin.fstat(srcFD, &st) != 0 {
            let err = Darwin.errno
            throw NSError(
                domain: NSPOSIXErrorDomain,
                code: Int(err),
                userInfo: [NSLocalizedDescriptionKey: posixErrorMessage(err)]
            )
        }
        if (st.st_flags & sfDataless) != 0 {
            throw NSError(
                domain: NSCocoaErrorDomain,
                code: NSFileReadUnknownError,
                userInfo: [NSLocalizedDescriptionKey: "File is cloud-only and not locally materialized"]
            )
        }

        let parent = dstURL.deletingLastPathComponent()
        let fileName = dstURL.lastPathComponent
        var targetURL = dstURL
        var isConflictCopy = false

        func openExclusive(_ url: URL) -> (fd: Int32, err: Int32) {
            let fd = url.withUnsafeFileSystemRepresentation { ptr -> Int32 in
                guard let ptr else {
                    Darwin.errno = EINVAL
                    return -1
                }
                return Darwin.open(ptr, O_WRONLY | O_CREAT | O_EXCL, mode_t(0o644))
            }
            return (fd, fd < 0 ? Darwin.errno : 0)
        }

        var (dstFD, openErr) = openExclusive(targetURL)
        if dstFD < 0 && openErr == EEXIST {
            for attempt in 1...10_000 {
                let candidate = parent.appendingPathComponent(
                    conflictCopyCandidateName(fileName: fileName, attempt: attempt),
                    isDirectory: false
                )
                let res = openExclusive(candidate)
                if res.fd >= 0 {
                    dstFD = res.fd
                    targetURL = candidate
                    isConflictCopy = true
                    break
                } else if res.err == EEXIST {
                    continue
                } else {
                    openErr = res.err
                    break
                }
            }
        }

        if dstFD < 0 {
            let msg = openErr == EEXIST
                ? "Could not allocate unique conflict copy filename"
                : posixErrorMessage(openErr)
            throw NSError(
                domain: NSPOSIXErrorDomain,
                code: Int(openErr),
                userInfo: [NSLocalizedDescriptionKey: msg]
            )
        }

        var dstClosed = false
        var succeeded = false
        defer {
            if !dstClosed {
                _ = Darwin.close(dstFD)
            }
            if !succeeded {
                _ = targetURL.withUnsafeFileSystemRepresentation { ptr in
                    ptr.map { Darwin.unlink($0) }
                }
            }
        }

        let bufferSize = 64 * 1024
        var buffer = [UInt8](repeating: 0, count: bufferSize)
        while true {
            let bytesRead = buffer.withUnsafeMutableBytes { rawBuf -> Int in
                guard let base = rawBuf.baseAddress else { return -1 }
                return Darwin.read(srcFD, base, bufferSize)
            }
            if bytesRead == 0 {
                break
            }
            if bytesRead < 0 {
                let err = Darwin.errno
                if err == EINTR { continue }
                throw NSError(
                    domain: NSPOSIXErrorDomain,
                    code: Int(err),
                    userInfo: [NSLocalizedDescriptionKey: posixErrorMessage(err)]
                )
            }

            var offset = 0
            while offset < bytesRead {
                let written = buffer.withUnsafeBytes { rawBuf -> Int in
                    guard let base = rawBuf.baseAddress else { return -1 }
                    return Darwin.write(dstFD, base.advanced(by: offset), bytesRead - offset)
                }
                if written < 0 {
                    let err = Darwin.errno
                    if err == EINTR { continue }
                    throw NSError(
                        domain: NSPOSIXErrorDomain,
                        code: Int(err),
                        userInfo: [NSLocalizedDescriptionKey: posixErrorMessage(err)]
                    )
                }
                offset += written
            }
        }

        let closeResult = Darwin.close(dstFD)
        dstClosed = true
        if closeResult != 0 {
            let err = Darwin.errno
            throw NSError(
                domain: NSPOSIXErrorDomain,
                code: Int(err),
                userInfo: [NSLocalizedDescriptionKey: posixErrorMessage(err)]
            )
        }
        succeeded = true
        return isConflictCopy
    }

    /// Copies confirmed unsynced materialized files from `sourceRoot` (inside the granted
    /// CloudStorage bookmark) into the BetterDrive File Provider domain `domainID`, streaming
    /// bytes without overwriting existing destination files and without modifying or deleting
    /// source files. Returns a JSON-encoded `UnsyncedCopyReportPayload`.
    func copyUnsyncedFiles(sourceRoot: String, domainID: String, relativePaths: [String]) -> String {
        precondition(!Thread.isMainThread, "copyUnsyncedFiles must not block the main thread")
        guard !relativePaths.isEmpty else {
            return Self.encodeCopyReport(UnsyncedCopyReportPayload(
                copied: 0,
                conflict_copies: 0,
                failed_files: [],
                fatal_error: nil
            ))
        }
        guard let (_, dstRoot) = rootURLSync(domainID: domainID) else {
            return Self.encodeCopyReport(UnsyncedCopyReportPayload(
                copied: 0,
                conflict_copies: 0,
                failed_files: [],
                fatal_error: "BetterDrive folder is unavailable"
            ))
        }

        let report: UnsyncedCopyReportPayload? = withCloudStorageAccess { _ in
            let dstAccessing = dstRoot.startAccessingSecurityScopedResource()
            defer { if dstAccessing { dstRoot.stopAccessingSecurityScopedResource() } }

            let fm = FileManager.default
            let srcBase = URL(fileURLWithPath: sourceRoot, isDirectory: true)
            let keys: Set<URLResourceKey> = [
                .isRegularFileKey,
                .isSymbolicLinkKey,
                .ubiquitousItemDownloadingStatusKey,
                .ubiquitousItemIsUploadedKey,
                .ubiquitousItemHasUnresolvedConflictsKey,
                .fileSizeKey,
                .fileAllocatedSizeKey,
            ]
            var copied: UInt64 = 0
            var conflictCopies: UInt64 = 0
            var failures: [UnsyncedCopyFailurePayload] = []

            for rel in relativePaths {
                if rel.hasPrefix("/") {
                    failures.append(UnsyncedCopyFailurePayload(path: rel, reason: "Invalid relative path"))
                    continue
                }
                let rawParts = rel.split(separator: "/", omittingEmptySubsequences: false).map(String.init)
                if rawParts.isEmpty || rawParts.contains(where: { $0.isEmpty || $0 == "." || $0 == ".." }) {
                    failures.append(UnsyncedCopyFailurePayload(path: rel, reason: "Invalid relative path"))
                    continue
                }

                var srcURL = srcBase
                var dstURL = dstRoot
                for part in rawParts {
                    srcURL.appendPathComponent(part)
                    dstURL.appendPathComponent(part)
                }

                let values: URLResourceValues
                do {
                    values = try srcURL.resourceValues(forKeys: keys)
                } catch {
                    failures.append(UnsyncedCopyFailurePayload(path: rel, reason: error.localizedDescription))
                    continue
                }
                guard values.isRegularFile == true, values.isSymbolicLink != true else {
                    failures.append(UnsyncedCopyFailurePayload(path: rel, reason: "Source is not a regular file"))
                    continue
                }
                // Re-verify 100% locally materialized before opening so a placeholder can never hydrate.
                let info = Self.inspectFileMaterialization(at: srcURL, values: values)
                guard info.materialized else {
                    failures.append(UnsyncedCopyFailurePayload(
                        path: rel,
                        reason: "File is cloud-only and not locally materialized"
                    ))
                    continue
                }

                let parent = dstURL.deletingLastPathComponent()
                do {
                    try fm.createDirectory(at: parent, withIntermediateDirectories: true)
                    let wasConflict = try Self.streamCopySingleFile(from: srcURL, to: dstURL)
                    copied += 1
                    if wasConflict {
                        conflictCopies += 1
                    }
                } catch {
                    failures.append(UnsyncedCopyFailurePayload(path: rel, reason: error.localizedDescription))
                }
            }

            return UnsyncedCopyReportPayload(
                copied: copied,
                conflict_copies: conflictCopies,
                failed_files: failures,
                fatal_error: nil
            )
        }

        let finalReport = report ?? UnsyncedCopyReportPayload(
            copied: 0,
            conflict_copies: 0,
            failed_files: [],
            fatal_error: "CloudStorage security-scoped access unavailable"
        )
        return Self.encodeCopyReport(finalReport)
    }

    // MARK: Notifications, folders, and on-demand file actions

    func notify(title: String, body: String) {
        let center = UNUserNotificationCenter.current()
        center.requestAuthorization(options: [.alert]) { granted, _ in
            guard granted else { return }
            let content = UNMutableNotificationContent()
            content.title = title
            content.body = body
            center.add(UNNotificationRequest(identifier: UUID().uuidString, content: content, trigger: nil))
        }
    }

    private func rootURLSync(domainID: String) -> (NSFileProviderManager, URL)? {
        let dom = resolvedDomain(for: domainID)
        guard let manager = NSFileProviderManager(for: dom) else { return nil }
        let done = DispatchSemaphore(value: 0)
        var resolved: URL?
        manager.getUserVisibleURL(for: .rootContainer) { url, _ in
            resolved = url
            done.signal()
        }
        if done.wait(timeout: .now() + 10) == .timedOut {
            return nil
        }
        guard let root = resolved else { return nil }
        lock.lock()
        var entry = domains[domainID] ?? DomainEntry()
        entry.cachedPath = root.path
        domains[domainID] = entry
        lock.unlock()
        return (manager, root)
    }

    /// Shows the BetterDrive folder for `domainID` in Finder.
    /// Keeps security-scoped access alive across both `open(_:configuration:)` and its
    /// `activateFileViewerSelecting` fallback so App Sandbox does not reject `~/Library/CloudStorage`.
    func openFolder(domainID: String) {
        let dom = resolvedDomain(for: domainID)
        NSFileProviderManager(for: dom)?.getUserVisibleURL(for: .rootContainer) { [weak self] url, _ in
            guard let url else { return }
            self?.lock.lock()
            var entry = self?.domains[domainID] ?? DomainEntry()
            entry.cachedPath = url.path
            self?.domains[domainID] = entry
            self?.lock.unlock()
            DispatchQueue.main.async {
                let accessing = url.startAccessingSecurityScopedResource()
                NSWorkspace.shared.open(url, configuration: NSWorkspace.OpenConfiguration()) { _, error in
                    DispatchQueue.main.async {
                        if error != nil {
                            NSWorkspace.shared.activateFileViewerSelecting([url])
                        }
                        if accessing {
                            url.stopAccessingSecurityScopedResource()
                        }
                    }
                }
            }
        }
    }

    /// Resolves a relative OneDrive path inside the domain's security-scoped root URL
    /// and opens or reveals it in Finder. When `!reveal` and `officeURI` is provided,
    /// launches desktop Microsoft Office with AutoSave via the Office URI scheme,
    /// falling back to `webURL` (when Office is not installed) or the local file.
    func openOrRevealItem(
        domainID: String,
        relativePath: String,
        reveal: Bool,
        officeURI: String? = nil,
        webURL: String? = nil
    ) -> Bool {
        if !reveal, let officeURI, let officeURL = OfficeURI.url(from: officeURI) {
            let fallbackWebURL: URL? = webURL.flatMap { raw in
                raw.hasPrefix("https://") ? URL(string: raw) : nil
            }
            onMain {
                if NSWorkspace.shared.urlForApplication(toOpen: officeURL) != nil {
                    NSWorkspace.shared.open(officeURL, configuration: NSWorkspace.OpenConfiguration()) { _, error in
                        guard error != nil else { return }
                        if let fallbackWebURL {
                            DispatchQueue.main.async {
                                NSWorkspace.shared.open(fallbackWebURL)
                            }
                        } else {
                            _ = self.openOrRevealItem(domainID: domainID, relativePath: relativePath, reveal: false)
                        }
                    }
                } else if let fallbackWebURL {
                    NSWorkspace.shared.open(fallbackWebURL)
                } else {
                    _ = self.openOrRevealItem(domainID: domainID, relativePath: relativePath, reveal: false)
                }
            }
            return true
        }
        let dom = resolvedDomain(for: domainID)
        guard let manager = NSFileProviderManager(for: dom) else { return false }
        let parts = relativePath.split(separator: "/").map(String.init).filter { !$0.isEmpty && $0 != "." && $0 != ".." }
        guard !parts.isEmpty else {
            openFolder(domainID: domainID)
            return true
        }
        manager.getUserVisibleURL(for: .rootContainer) { rootURL, _ in
            guard let rootURL else { return }
            DispatchQueue.main.async {
                let accessing = rootURL.startAccessingSecurityScopedResource()
                var target = rootURL
                for part in parts {
                    target.appendPathComponent(part)
                }
                if reveal {
                    NSWorkspace.shared.activateFileViewerSelecting([target])
                    if accessing { rootURL.stopAccessingSecurityScopedResource() }
                } else {
                    NSWorkspace.shared.open(target, configuration: NSWorkspace.OpenConfiguration()) { _, error in
                        DispatchQueue.main.async {
                            if error != nil {
                                NSWorkspace.shared.activateFileViewerSelecting([target])
                            }
                            if accessing { rootURL.stopAccessingSecurityScopedResource() }
                        }
                    }
                }
            }
        }
        return true
    }

    /// Finder-accurate available space on the APFS volume holding BetterDrive's data/CloudStorage.
    func availableDiskSpace() -> UInt64 {
        guard let dir = try? Engine.dataDirectory() else { return 0 }
        let values = try? dir.resourceValues(forKeys: [
            .volumeAvailableCapacityForImportantUsageKey,
            .volumeAvailableCapacityKey,
        ])
        if let important = values?.volumeAvailableCapacityForImportantUsage, important > 0 {
            return UInt64(important)
        }
        if let regular = values?.volumeAvailableCapacity, regular > 0 {
            return UInt64(regular)
        }
        return 0
    }

    /// Measures local disk space used by materialized files in `domainID` via Apple's
    /// `enumeratorForMaterializedItems()` index (instant; never walks or enumerates
    /// cloud-only directories). Never call on the main thread.
    func diskUsage(domainID: String) -> (UInt64, UInt64)? {
        precondition(!Thread.isMainThread, "diskUsage must not block the main thread")
        let dom = resolvedDomain(for: domainID)
        guard let manager = NSFileProviderManager(for: dom) else { return nil }
        let enumerator = manager.enumeratorForMaterializedItems()
        defer { enumerator.invalidate() }

        var page: NSFileProviderPage? = NSFileProviderPage(Data())
        var files: UInt64 = 0
        var bytes: UInt64 = 0
        var pageCount = 0
        while let current = page, pageCount < 2000 {
            pageCount += 1
            let collector = MaterializedCollector()
            enumerator.enumerateItems(for: collector, startingAt: current)
            guard collector.wait(timeoutSeconds: 15) else {
                return nil
            }
            if collector.error != nil {
                return nil
            }
            for item in collector.items {
                if item.itemIdentifier == .rootContainer || item.itemIdentifier == .trashContainer {
                    continue
                }
                if let ct = item.contentType, ct.conforms(to: .folder) {
                    continue
                }
                let size = UInt64(max(0, (item.documentSize ?? nil)?.int64Value ?? 0))
                if size > 0 {
                    files += 1
                    bytes &+= size
                }
            }
            if let next = collector.nextPage, next != current {
                page = next
            } else {
                page = nil
            }
        }
        return (files, bytes)
    }

    private static func isBenignEvictionError(_ error: Error) -> Bool {
        let ns = error as NSError
        if ns.domain == NSFileProviderErrorDomain {
            switch ns.code {
            case NSFileProviderError.unsyncedEdits.rawValue,
                 NSFileProviderError.nonEvictable.rawValue,
                 NSFileProviderError.nonEvictableChildren.rawValue,
                 NSFileProviderError.noSuchItem.rawValue:
                return true
            default:
                return false
            }
        }
        if ns.domain == NSPOSIXErrorDomain {
            return ns.code == Int(EBUSY) || ns.code == Int(EMLINK) || ns.code == Int(ENOENT)
        }
        return false
    }

    /// Evicts every materialized file in `domainID` back to cloud-only, reporting progress.
    /// Never call from the main thread.
    func freeSpace(
        domainID: String,
        onProgress: (UInt64, UInt64, UInt64, UInt64, String) -> Void
    ) -> HostBytesResult {
        precondition(!Thread.isMainThread, "freeSpace must not block the main thread")
        let dom = resolvedDomain(for: domainID)
        guard let manager = NSFileProviderManager(for: dom) else {
            return .failure("Finder folder is not available")
        }
        let enumerator = manager.enumeratorForMaterializedItems()
        defer { enumerator.invalidate() }

        var page: NSFileProviderPage? = NSFileProviderPage(Data())
        var materializedFiles: [NSFileProviderItem] = []
        while let current = page {
            let collector = MaterializedCollector()
            enumerator.enumerateItems(for: collector, startingAt: current)
            guard collector.wait(timeoutSeconds: 30) else {
                return .failure("Finder did not answer in time")
            }
            if let err = collector.error {
                return .failure(err.localizedDescription)
            }
            for item in collector.items {
                if item.itemIdentifier == .rootContainer || item.itemIdentifier == .trashContainer {
                    continue
                }
                if let ct = item.contentType, ct.conforms(to: .folder) {
                    continue
                }
                materializedFiles.append(item)
            }
            page = collector.nextPage
        }

        let totalFiles = UInt64(materializedFiles.count)
        let totalBytes = materializedFiles.reduce(UInt64(0)) { acc, item in
            acc &+ UInt64(max(0, (item.documentSize ?? nil)?.int64Value ?? 0))
        }
        if totalFiles > 0 {
            onProgress(0, 0, totalFiles, totalBytes, "")
        }

        var freedFiles: UInt64 = 0
        var freedBytes: UInt64 = 0
        for item in materializedFiles {
            let name = item.filename
            onProgress(freedFiles, freedBytes, totalFiles, totalBytes, name)
            let sem = DispatchSemaphore(value: 0)
            var evictError: Error?
            manager.evictItem(identifier: item.itemIdentifier) { error in
                evictError = error
                sem.signal()
            }
            if sem.wait(timeout: .now() + 30) == .success && evictError == nil {
                freedFiles += 1
                freedBytes &+= UInt64(max(0, (item.documentSize ?? nil)?.int64Value ?? 0))
                onProgress(freedFiles, freedBytes, totalFiles, totalBytes, name)
            }
        }
        return .success(freedBytes)
    }

    /// Evicts one materialized file inside `domainID` back to cloud-only.
    /// Returns bytes freed (0 if already cloud-only, in use, or has unsynced edits).
    /// Never call from the main thread.
    func freeFile(domainID: String, relativePath: String) -> HostBytesResult {
        precondition(!Thread.isMainThread, "freeFile must not block the main thread")
        guard let (manager, root) = rootURLSync(domainID: domainID) else {
            return .failure("Finder folder is not available")
        }
        let accessing = root.startAccessingSecurityScopedResource()
        defer { if accessing { root.stopAccessingSecurityScopedResource() } }

        let parts = relativePath.split(separator: "/").map(String.init).filter { !$0.isEmpty && $0 != "." && $0 != ".." }
        guard !parts.isEmpty else { return .success(0) }
        var target = root
        for part in parts {
            target.appendPathComponent(part)
        }

        let sfDataless: UInt32 = 0x4000_0000
        var st = stat()
        if target.withUnsafeFileSystemRepresentation({ $0.map { lstat($0, &st) } }) != 0 {
            return .success(0)
        }
        if (st.st_mode & S_IFMT) != S_IFREG || (st.st_flags & sfDataless) != 0 {
            return .success(0)
        }
        let allocated = UInt64(max(0, st.st_blocks)) * 512
        let size = allocated > 0 ? allocated : UInt64(max(0, st.st_size))

        let idSem = DispatchSemaphore(value: 0)
        var resolvedID: NSFileProviderItemIdentifier?
        NSFileProviderManager.getIdentifierForUserVisibleFile(at: target) { itemID, _, _ in
            resolvedID = itemID
            idSem.signal()
        }
        guard idSem.wait(timeout: .now() + 10) == .success, let itemID = resolvedID else {
            return .success(0)
        }

        let evictSem = DispatchSemaphore(value: 0)
        var evictError: Error?
        manager.evictItem(identifier: itemID) { error in
            evictError = error
            evictSem.signal()
        }
        if evictSem.wait(timeout: .now() + 30) == .timedOut {
            return .failure("Finder did not answer in time")
        }
        if let err = evictError {
            if Self.isBenignEvictionError(err) {
                return .success(0)
            }
            return .failure(err.localizedDescription)
        }
        return .success(size)
    }

    /// Hydrates every cloud-only file in `domainID` onto disk, reporting live progress
    /// and cancelling promptly via `NSFileCoordinator.cancel()` when `shouldCancel()` returns true.
    /// Never call from the main thread.
    func downloadAll(
        domainID: String,
        shouldCancel: @escaping () -> Bool,
        onProgress: (UInt64, UInt64, String) -> Void
    ) -> HostBytesResult {
        precondition(!Thread.isMainThread, "downloadAll must not block the main thread")
        guard let (_, root) = rootURLSync(domainID: domainID) else {
            return .failure("Finder folder is not available")
        }
        let accessing = root.startAccessingSecurityScopedResource()
        defer { if accessing { root.stopAccessingSecurityScopedResource() } }

        let sfDataless: UInt32 = 0x4000_0000
        let fm = FileManager.default
        var dirs: [URL] = [root]
        var filesDone: UInt64 = 0
        var bytesDone: UInt64 = 0

        while let dir = dirs.popLast() {
            if shouldCancel() { break }
            // Unlike `diskUsage`, we intentionally enumerate dataless directories so Finder
            // populates child placeholders and we discover every cloud-only file.
            guard let children = try? fm.contentsOfDirectory(
                at: dir,
                includingPropertiesForKeys: nil,
                options: []
            ) else { continue }

            for child in children {
                if shouldCancel() { return .success(bytesDone) }
                let name = child.lastPathComponent
                if name == ".DS_Store" || name.hasPrefix("._") { continue }

                var st = stat()
                if child.withUnsafeFileSystemRepresentation({ $0.map { lstat($0, &st) } }) != 0 {
                    continue
                }
                let kind = st.st_mode & S_IFMT
                if kind == S_IFLNK { continue }
                if kind == S_IFDIR {
                    dirs.append(child)
                    continue
                }
                guard kind == S_IFREG else { continue }

                let logicalSize = UInt64(max(0, st.st_size))
                if (st.st_flags & sfDataless) == 0 {
                    filesDone += 1
                    bytesDone &+= logicalSize
                    onProgress(filesDone, bytesDone, name)
                    continue
                }

                onProgress(filesDone, bytesDone, name)

                let coordinator = NSFileCoordinator(filePresenter: nil)
                let stateLock = NSLock()
                var finished = false
                let cancelTimer = DispatchSource.makeTimerSource(queue: DispatchQueue.global(qos: .userInitiated))
                cancelTimer.schedule(deadline: .now() + 0.15, repeating: 0.15)
                cancelTimer.setEventHandler {
                    if shouldCancel() {
                        stateLock.lock()
                        let stillRunning = !finished
                        stateLock.unlock()
                        if stillRunning {
                            coordinator.cancel()
                        }
                    }
                }
                cancelTimer.resume()

                var coordError: NSError?
                var hydrated = false
                coordinator.coordinate(readingItemAt: child, options: [], error: &coordError) { url in
                    if shouldCancel() { return }
                    if let fh = try? FileHandle(forReadingFrom: url) {
                        _ = try? fh.read(upToCount: 1)
                        try? fh.close()
                        hydrated = true
                    }
                }

                stateLock.lock()
                finished = true
                stateLock.unlock()
                cancelTimer.cancel()

                if shouldCancel() {
                    return .success(bytesDone)
                }
                if hydrated && coordError == nil {
                    filesDone += 1
                    bytesDone &+= logicalSize
                    onProgress(filesDone, bytesDone, name)
                }
            }
        }
        return .success(bytesDone)
    }

    // MARK: Launch at login

    /// Queries or updates `SMAppService.mainApp` according to `BdLoginItemAction`.
    func loginItem(_ action: Int32) -> Int32 {
        switch action {
        case cEnum(BdLoginItemAction_Enable):
            do {
                try SMAppService.mainApp.register()
            } catch {
                return cEnum(BdLoginItemStatus_Refused)
            }
        case cEnum(BdLoginItemAction_Disable):
            do {
                try SMAppService.mainApp.unregister()
            } catch {
                return cEnum(BdLoginItemStatus_Refused)
            }
        default:
            break
        }
        return SMAppService.mainApp.status == .enabled
            ? cEnum(BdLoginItemStatus_Enabled)
            : cEnum(BdLoginItemStatus_Disabled)
    }

    // MARK: Host callback vtable registration (crates/bd-app/include/bd_app.h)

    /// Builds the `BdHostVTable` defined in `bd_app.h` and registers it with Rust once at startup.
    /// Returned strings are allocated with `strdup` and freed by Rust with `free`.
    static func registerHost() {
        var vtable = BdHostVTable(
            data_dir: {
                guard let url = try? Engine.dataDirectory() else { return nil }
                return strdup(url.path)
            },
            info: { key in
                guard let key else { return nil }
                let host = HostServices.shared
                switch String(cString: key) {
                case "client_id": return strdup(host.clientID)
                case "client_id_managed": return strdup(host.managedClientID)
                case "tenant_id": return strdup(host.tenantID)
                case "cloud": return strdup(host.cloud)
                case "authority_url": return strdup(host.authorityURL)
                case "graph_base_url": return strdup(host.graphBaseURL)
                case "version": return strdup(host.version)
                case "updates": return strdup(host.updatesAvailable ? "1" : "0")
                default: return nil
                }
            },
            folder_state: { domainID in
                HostServices.shared.currentFolderState(domainID: domainIDString(domainID))
            },
            folder_path: { domainID in
                HostServices.shared.currentFolderPath(domainID: domainIDString(domainID)).flatMap { strdup($0) }
            },
            set_folder: { domainID, displayName, enabled in
                let name = displayName.map { String(cString: $0) } ?? ""
                return HostServices.shared
                    .setFolder(domainID: domainIDString(domainID), displayName: name, enabled: enabled)
                    .flatMap { strdup($0) }
            },
            signal: { domainID in
                HostServices.shared.signal(domainID: domainIDString(domainID))
            },
            check_updates: {
                onMain { HostServices.shared.checkUpdates() }
            },
            login_item: { action in
                HostServices.shared.loginItem(action)
            },
            launched_at_login: {
                HostServices.shared.launchedAsLoginItem()
            },
            request_quit_all: {
                HostServices.shared.requestQuitAll()
            },
            window_visible: { visible in
                HostServices.shared.setWindowVisible(visible)
            },
            menu: { summary, alert, paused in
                guard let summary else { return }
                let text = String(cString: summary)
                onMain { HostServices.shared.setMenu(summary: text, alert: alert, paused: paused) }
            },
            menu_labels: { show, folder, pause, resume, refresh, updates, quit in
                guard let show, let folder, let pause, let resume, let refresh, let updates, let quit else { return }
                let titles = [show, folder, pause, resume, refresh, updates, quit].map { String(cString: $0) }
                onMain { HostServices.shared.setMenuLabels(titles) }
            },
            ready: {
                onMain { HostServices.shared.ready() }
            },
            onedrive: { action in
                switch action {
                case cEnum(BdOneDriveAction_Quit):
                    return HostServices.shared.quitOneDrive() ? 1 : 0
                case cEnum(BdOneDriveAction_Launch):
                    return HostServices.shared.launchOneDrive() ? 1 : 0
                case cEnum(BdOneDriveAction_OpenLoginItems):
                    onMain { HostServices.shared.openLoginItems() }
                    return 1
                default:
                    return HostServices.shared.oneDriveState()
                }
            },
            take_sync_links: {
                HostServices.shared.takeSyncLinks()
            },
            restore_sync_links: {
                HostServices.shared.restoreSyncLinksToOneDrive()
            },
            request_cloud_storage_access: { prompt, message in
                let promptStr = prompt.map { String(cString: $0) }
                let messageStr = message.map { String(cString: $0) }
                return HostServices.shared.requestCloudStorageAccess(prompt: promptStr, message: messageStr)
            },
            onedrive_inventory: {
                strdup(HostServices.shared.scanCloudStorageInventory())
            },
            with_cloud_storage_access: { callback, ctx in
                guard let callback else { return -1 }
                return HostServices.shared.withCloudStorageAccessForRust(callback: callback, ctx: ctx)
            },
            copy_unsynced_files: { sourceRoot, domainID, relPathsJson in
                guard let sourceRoot, let relPathsJson else {
                    return strdup("{\"copied\":0,\"conflict_copies\":0,\"failed_files\":[],\"fatal_error\":\"Invalid copy arguments\"}")
                }
                let root = String(cString: sourceRoot)
                let json = String(cString: relPathsJson)
                guard let data = json.data(using: .utf8),
                      let relPaths = try? JSONDecoder().decode([String].self, from: data)
                else {
                    return strdup("{\"copied\":0,\"conflict_copies\":0,\"failed_files\":[],\"fatal_error\":\"Invalid relative path list\"}")
                }
                let reportJson = HostServices.shared.copyUnsyncedFiles(
                    sourceRoot: root,
                    domainID: domainIDString(domainID),
                    relativePaths: relPaths
                )
                return strdup(reportJson)
            },
            notify: { title, body in
                guard let title, let body else { return }
                HostServices.shared.notify(title: String(cString: title), body: String(cString: body))
            },
            open_folder: { domainID in
                HostServices.shared.openFolder(domainID: domainIDString(domainID))
            },
            open_item: { domainID, relPath in
                guard let relPath else { return false }
                return HostServices.shared.openOrRevealItem(
                    domainID: domainIDString(domainID),
                    relativePath: String(cString: relPath),
                    reveal: false
                )
            },
            open_office_item: { domainID, relPath, officeURI, webURL in
                guard let relPath, let officeURI else { return false }
                return HostServices.shared.openOrRevealItem(
                    domainID: domainIDString(domainID),
                    relativePath: String(cString: relPath),
                    reveal: false,
                    officeURI: String(cString: officeURI),
                    webURL: webURL.map { String(cString: $0) }
                )
            },
            reveal_item: { domainID, relPath in
                guard let relPath else { return false }
                return HostServices.shared.openOrRevealItem(
                    domainID: domainIDString(domainID),
                    relativePath: String(cString: relPath),
                    reveal: true
                )
            },
            disk_usage: { domainID, files, bytes in
                guard let (f, b) = HostServices.shared.diskUsage(domainID: domainIDString(domainID)) else { return false }
                files?.pointee = f
                bytes?.pointee = b
                return true
            },
            available_disk_space: {
                HostServices.shared.availableDiskSpace()
            },
            free_space: { domainID, progressFn, progressCtx, bytesOut in
                let result = HostServices.shared.freeSpace(domainID: domainIDString(domainID)) { files, bytes, totalFiles, totalBytes, name in
                    guard let progressFn else { return }
                    name.withCString { cName in
                        progressFn(progressCtx, files, bytes, totalFiles, totalBytes, cName)
                    }
                }
                switch result {
                case .success(let freed):
                    bytesOut?.pointee = freed
                    return nil
                case .failure(let message):
                    return strdup(message)
                }
            },
            free_file: { domainID, relPath, bytesOut in
                guard let relPath else {
                    bytesOut?.pointee = 0
                    return nil
                }
                switch HostServices.shared.freeFile(domainID: domainIDString(domainID), relativePath: String(cString: relPath)) {
                case .success(let freed):
                    bytesOut?.pointee = freed
                    return nil
                case .failure(let message):
                    return strdup(message)
                }
            },
            download_all: { domainID, cancelFn, cancelCtx, progressFn, progressCtx, bytesOut in
                let shouldCancel: () -> Bool = {
                    guard let cancelFn else { return false }
                    return cancelFn(cancelCtx) != 0
                }
                let result = HostServices.shared.downloadAll(
                    domainID: domainIDString(domainID),
                    shouldCancel: shouldCancel
                ) { files, bytes, name in
                    guard let progressFn else { return }
                    name.withCString { cName in
                        progressFn(progressCtx, files, bytes, 0, 0, cName)
                    }
                }
                switch result {
                case .success(let downloaded):
                    bytesOut?.pointee = downloaded
                    return nil
                case .failure(let message):
                    return strdup(message)
                }
            }
        )
        withUnsafePointer(to: &vtable) { ptr in
            bd_app_register_host(ptr)
        }
    }
}

private func onMain(_ work: @escaping () -> Void) {
    if Thread.isMainThread { work() } else { DispatchQueue.main.async(execute: work) }
}

private func domainIDString(_ raw: UnsafePointer<CChar>?) -> String {
    guard let raw else { return Engine.primaryDomainID }
    let s = String(cString: raw)
    return s.isEmpty ? Engine.primaryDomainID : s
}
