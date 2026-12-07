import AppKit
import FileProvider
import ServiceManagement
import Sparkle
import UserNotifications

/// macOS services for the BetterDrive window (written in Rust, crates/bd-app):
/// Finder folder, menu bar icon, updates, launch at login.
/// The window calls them through the C functions `bd_host_*` at the end of this file.
final class HostServices: NSObject, UNUserNotificationCenterDelegate {
    static let shared = HostServices()

    private let domain = NSFileProviderDomain(
        identifier: NSFileProviderDomainIdentifier("onedrive"),
        displayName: "OneDrive"
    )
    private var statusItem: NSStatusItem?
    private var summaryItem: NSMenuItem?
    private var actionItems: [NSMenuItem] = []
    private var updater: SPUStandardUpdaterController?

    private let lock = NSLock()
    /// 1: folder present in Finder, 0: absent, -1: not known yet.
    private var folderState: Int32 = -1
    private var checkingDomains = false
    /// Incremented whenever `setFolder` runs so stale XPC callbacks cannot overwrite it.
    private var domainGeneration: UInt64 = 0
    /// Cached user-visible root URL path of the File Provider domain (`~/Library/CloudStorage/...`).
    private var cachedFolderPath: String?
    /// Preserves any menu summary/alert set before `ready()` builds the status item.
    private var currentSummary = "BetterDrive"
    private var currentAlert = false

    override init() {
        super.init()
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

    var clientID: String { info["BDClientID"] as? String ?? "" }

    // MARK: Finder folder

    private func refreshDomainState() {
        lock.lock()
        if checkingDomains {
            lock.unlock()
            return
        }
        checkingDomains = true
        let gen = domainGeneration
        lock.unlock()

        NSFileProviderManager.getDomainsWithCompletionHandler { [weak self] domains, error in
            guard let self else { return }
            self.lock.lock()
            self.checkingDomains = false
            let current = self.domainGeneration == gen
            let present = error == nil && domains.contains { $0.identifier == self.domain.identifier }
            if error == nil && current {
                self.folderState = present ? 1 : 0
                if !present { self.cachedFolderPath = nil }
            }
            self.lock.unlock()
            if error == nil && current && present {
                self.refreshFolderPath()
            }
        }
    }

    private func refreshFolderPath() {
        NSFileProviderManager(for: domain)?.getUserVisibleURL(for: .rootContainer) { [weak self] url, _ in
            guard let self, let url else { return }
            self.lock.lock()
            self.cachedFolderPath = url.path
            self.lock.unlock()
        }
    }

    func currentFolderPath() -> String? {
        lock.lock()
        let path = cachedFolderPath
        let enabled = folderState == 1
        lock.unlock()
        if path == nil && enabled {
            refreshFolderPath()
        }
        return path
    }

    /// Last known state; refreshes from macOS asynchronously without flooding XPC.
    func currentFolderState() -> Int32 {
        lock.lock()
        let state = folderState
        lock.unlock()
        refreshDomainState()
        return state
    }

    /// Adds or removes the folder and waits for macOS to answer. Never call from the main thread.
    func setFolder(_ enabled: Bool) -> String? {
        precondition(!Thread.isMainThread, "setFolder must not block the main thread")
        lock.lock()
        domainGeneration &+= 1
        lock.unlock()
        let done = DispatchSemaphore(value: 0)
        var failure: String?
        let completion: (Error?) -> Void = { error in
            failure = error?.localizedDescription
            done.signal()
        }
        if enabled {
            NSFileProviderManager.add(domain, completionHandler: completion)
        } else {
            // Preserve unsent local files instead of failing with "dirty user data".
            NSFileProviderManager.remove(domain, mode: .preserveDirtyUserData) { _, error in
                completion(error)
            }
        }
        if done.wait(timeout: .now() + 30) == .timedOut {
            return "Finder did not answer in time"
        }
        if failure == nil {
            lock.lock()
            domainGeneration &+= 1
            folderState = enabled ? 1 : 0
            if !enabled { cachedFolderPath = nil }
            lock.unlock()
            if enabled { refreshFolderPath() }
        }
        return failure
    }

    /// Tells Finder that something changed (no effect while the folder is not enabled).
    func signal() {
        NSFileProviderManager(for: domain)?.signalEnumerator(for: .workingSet) { _ in }
    }

    // MARK: Menu bar and updates

    /// Call once the app has launched, on the main thread.
    func ready() {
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
        // Titles come from the window, in its language: see setMenuLabels.
        let open = entry(labels[0], #selector(openWindow))
        let folder = entry(labels[1], #selector(openFolderFromMenu))
        let refresh = entry(labels[2], #selector(refreshNow))
        let updates = entry(labels[3], #selector(checkUpdates))
        updates.isEnabled = updatesAvailable
        let quit = entry(labels[4], #selector(quit))
        menu.addItem(open)
        menu.addItem(folder)
        menu.addItem(refresh)
        menu.addItem(updates)
        menu.addItem(.separator())
        menu.addItem(quit)
        actionItems = [open, folder, refresh, updates, quit]
        menu.autoenablesItems = false
        item.menu = menu
        statusItem = item
        summaryItem = summary
        setMenu(summary: currentSummary, alert: currentAlert)
        refreshDomainState()
    }

    private func entry(_ title: String, _ action: Selector) -> NSMenuItem {
        let item = NSMenuItem(title: title, action: action, keyEquivalent: "")
        item.target = self
        return item
    }

    /// Titles of the menu entries: open, open folder, refresh, check for updates, quit.
    private var labels = ["Open BetterDrive", "Open folder", "Refresh now", "Check for updates…", "Quit BetterDrive"]

    func setMenuLabels(_ titles: [String]) {
        labels = titles
        for (item, title) in zip(actionItems, titles) { item.title = title }
    }

    /// BetterDrive's own icon (filled cloud with a double chevron), as a template
    /// image: macOS tints it for a light or dark menu bar.
    func setMenu(summary: String, alert: Bool) {
        if summary == currentSummary && alert == currentAlert && statusItem?.button?.toolTip != nil {
            return
        }
        currentSummary = summary
        currentAlert = alert
        summaryItem?.title = summary
        let image = NSImage(named: alert ? "MenuIconAlert" : "MenuIcon")
        image?.isTemplate = true
        statusItem?.button?.image = image
        let label = "BetterDrive — \(summary)"
        statusItem?.button?.toolTip = label
        statusItem?.button?.setAccessibilityLabel(label)
    }

    @objc private func openWindow() {
        bd_app_command(0)
        NSApp.activate(ignoringOtherApps: true)
    }

    @objc private func openFolderFromMenu() { bd_app_command(2) }

    @objc private func refreshNow() { bd_app_command(1) }

    @objc func checkUpdates() { updater?.checkForUpdates(nil) }

    @objc private func quit() { NSApp.terminate(nil) }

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

    // MARK: Notifications and folder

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

    /// Shows the BetterDrive folder in Finder.
    /// Keeps security-scoped access alive across both `open(_:configuration:)` and its
    /// `activateFileViewerSelecting` fallback so App Sandbox does not reject `~/Library/CloudStorage`.
    func openFolder() {
        NSFileProviderManager(for: domain)?.getUserVisibleURL(for: .rootContainer) { [weak self] url, _ in
            guard let url else { return }
            self?.lock.lock()
            self?.cachedFolderPath = url.path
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
    /// and opens or reveals it in Finder.
    func openOrRevealItem(relativePath: String, reveal: Bool) -> Bool {
        guard let manager = NSFileProviderManager(for: domain) else { return false }
        let parts = relativePath.split(separator: "/").map(String.init).filter { !$0.isEmpty && $0 != "." && $0 != ".." }
        guard !parts.isEmpty else {
            openFolder()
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

    /// Measures physical on-disk bytes of materialized files inside the File Provider folder
    /// without hydrating dataless cloud-only items (`SF_DATALESS`). Never call on the main thread.
    func diskUsage() -> (UInt64, UInt64)? {
        precondition(!Thread.isMainThread, "diskUsage must not block the main thread")
        guard let manager = NSFileProviderManager(for: domain) else { return nil }
        let done = DispatchSemaphore(value: 0)
        var rootURL: URL?
        manager.getUserVisibleURL(for: .rootContainer) { url, _ in
            rootURL = url
            done.signal()
        }
        if done.wait(timeout: .now() + 10) == .timedOut {
            return nil
        }
        guard let root = rootURL else { return nil }
        let accessing = root.startAccessingSecurityScopedResource()
        defer { if accessing { root.stopAccessingSecurityScopedResource() } }

        let sfDataless: UInt32 = 0x4000_0000
        var files: UInt64 = 0
        var bytes: UInt64 = 0
        var dirs: [URL] = [root]
        let fm = FileManager.default
        while let dir = dirs.popLast() {
            var dirStat = stat()
            if dir.withUnsafeFileSystemRepresentation({ $0.map { lstat($0, &dirStat) } }) != 0 {
                continue
            }
            if (dirStat.st_flags & sfDataless) != 0 {
                continue
            }
            guard let children = try? fm.contentsOfDirectory(
                at: dir,
                includingPropertiesForKeys: nil,
                options: [.skipsHiddenFiles]
            ) else { continue }
            for child in children {
                var st = stat()
                if child.withUnsafeFileSystemRepresentation({ $0.map { lstat($0, &st) } }) != 0 {
                    continue
                }
                let kind = st.st_mode & S_IFMT
                if kind == S_IFLNK { continue }
                if (st.st_flags & sfDataless) != 0 { continue }
                if kind == S_IFDIR {
                    dirs.append(child)
                } else if kind == S_IFREG {
                    let allocated = UInt64(max(0, st.st_blocks)) * 512
                    if allocated > 0 {
                        files += 1
                        bytes += allocated
                    }
                }
            }
        }
        return (files, bytes)
    }

    // MARK: Launch at login

    /// -1: read only; 0 or 1: set. Returns the state in force, or -2 if macOS refuses.
    func loginItem(_ action: Int32) -> Int32 {
        if action >= 0 {
            do {
                if action == 1 { try SMAppService.mainApp.register() } else { try SMAppService.mainApp.unregister() }
            } catch {
                return -2
            }
        }
        return SMAppService.mainApp.status == .enabled ? 1 : 0
    }
}

private func onMain(_ work: @escaping () -> Void) {
    if Thread.isMainThread { work() } else { DispatchQueue.main.async(execute: work) }
}

// MARK: C functions called by the window (crates/bd-app/src/mac.rs)
// Returned strings are allocated with strdup: the window frees them.

@_cdecl("bd_host_data_dir")
func bd_host_data_dir() -> UnsafeMutablePointer<CChar>? {
    guard let url = try? Engine.dataDirectory() else { return nil }
    return strdup(url.path)
}

@_cdecl("bd_host_info")
func bd_host_info(_ key: UnsafePointer<CChar>?) -> UnsafeMutablePointer<CChar>? {
    guard let key else { return nil }
    let host = HostServices.shared
    switch String(cString: key) {
    case "client_id": return strdup(host.clientID)
    case "version": return strdup(host.version)
    case "updates": return strdup(host.updatesAvailable ? "1" : "0")
    default: return nil
    }
}

@_cdecl("bd_host_folder_state")
func bd_host_folder_state() -> Int32 { HostServices.shared.currentFolderState() }

@_cdecl("bd_host_folder_path")
func bd_host_folder_path() -> UnsafeMutablePointer<CChar>? {
    HostServices.shared.currentFolderPath().flatMap { strdup($0) }
}

@_cdecl("bd_host_set_folder")
func bd_host_set_folder(_ enabled: Int32) -> UnsafeMutablePointer<CChar>? {
    HostServices.shared.setFolder(enabled != 0).flatMap { strdup($0) }
}

@_cdecl("bd_host_signal")
func bd_host_signal() { HostServices.shared.signal() }

@_cdecl("bd_host_check_updates")
func bd_host_check_updates() { onMain { HostServices.shared.checkUpdates() } }

@_cdecl("bd_host_login_item")
func bd_host_login_item(_ action: Int32) -> Int32 { HostServices.shared.loginItem(action) }

@_cdecl("bd_host_launched_at_login")
func bd_host_launched_at_login() -> Int32 { HostServices.shared.launchedAsLoginItem() ? 1 : 0 }

@_cdecl("bd_host_window_visible")
func bd_host_window_visible(_ visible: Int32) { HostServices.shared.setWindowVisible(visible != 0) }

@_cdecl("bd_host_menu")
func bd_host_menu(_ summary: UnsafePointer<CChar>?, _ alert: Int32) {
    guard let summary else { return }
    let text = String(cString: summary)
    onMain { HostServices.shared.setMenu(summary: text, alert: alert != 0) }
}

@_cdecl("bd_host_menu_labels")
func bd_host_menu_labels(
    _ show: UnsafePointer<CChar>?, _ folder: UnsafePointer<CChar>?,
    _ refresh: UnsafePointer<CChar>?, _ updates: UnsafePointer<CChar>?,
    _ quit: UnsafePointer<CChar>?
) {
    guard let show, let folder, let refresh, let updates, let quit else { return }
    let titles = [show, folder, refresh, updates, quit].map { String(cString: $0) }
    onMain { HostServices.shared.setMenuLabels(titles) }
}

@_cdecl("bd_host_ready")
func bd_host_ready() { onMain { HostServices.shared.ready() } }

/// 0: state (bit 0 installed, bit 1 running). 1: quit, returns 1 when it no
/// longer runs. 2: launch, returns 1 when found. 3: show the login items.
@_cdecl("bd_host_onedrive")
func bd_host_onedrive(_ action: Int32) -> Int32 {
    switch action {
    case 1: return HostServices.shared.quitOneDrive() ? 1 : 0
    case 2: return HostServices.shared.launchOneDrive() ? 1 : 0
    case 3:
        onMain { HostServices.shared.openLoginItems() }
        return 1
    default: return HostServices.shared.oneDriveState()
    }
}

@_cdecl("bd_host_notify")
func bd_host_notify(_ title: UnsafePointer<CChar>?, _ body: UnsafePointer<CChar>?) {
    guard let title, let body else { return }
    HostServices.shared.notify(title: String(cString: title), body: String(cString: body))
}

@_cdecl("bd_host_open_folder")
func bd_host_open_folder() { HostServices.shared.openFolder() }

@_cdecl("bd_host_open_item")
func bd_host_open_item(_ relPath: UnsafePointer<CChar>?) -> Int32 {
    guard let relPath else { return 0 }
    return HostServices.shared.openOrRevealItem(relativePath: String(cString: relPath), reveal: false) ? 1 : 0
}

@_cdecl("bd_host_reveal_item")
func bd_host_reveal_item(_ relPath: UnsafePointer<CChar>?) -> Int32 {
    guard let relPath else { return 0 }
    return HostServices.shared.openOrRevealItem(relativePath: String(cString: relPath), reveal: true) ? 1 : 0
}

@_cdecl("bd_host_disk_usage")
func bd_host_disk_usage(_ files: UnsafeMutablePointer<UInt64>?, _ bytes: UnsafeMutablePointer<UInt64>?) -> Int32 {
    guard let (f, b) = HostServices.shared.diskUsage() else { return 0 }
    files?.pointee = f
    bytes?.pointee = b
    return 1
}
