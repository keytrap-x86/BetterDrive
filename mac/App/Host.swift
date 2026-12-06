import AppKit
import FileProvider
import ServiceManagement
import Sparkle

/// Services de macOS pour la fenêtre BetterDrive (écrite en Rust, crates/bd-app) :
/// dossier du Finder, icône de la barre des menus, mises à jour, ouverture de session.
/// La fenêtre les appelle par les fonctions C `bd_host_*` en bas de ce fichier.
final class HostServices: NSObject {
    static let shared = HostServices()

    private let domain = NSFileProviderDomain(
        identifier: NSFileProviderDomainIdentifier("onedrive"),
        displayName: "OneDrive"
    )
    private var statusItem: NSStatusItem?
    private var summaryItem: NSMenuItem?
    private var updatesItem: NSMenuItem?
    private var updater: SPUStandardUpdaterController?

    private let lock = NSLock()
    /// 1 : dossier présent dans le Finder, 0 : absent, -1 : pas encore su.
    private var folderState: Int32 = -1

    private var info: [String: Any] { Bundle.main.infoDictionary ?? [:] }

    /// Pas de mises à jour sans clé publique ni flux, ni pour la version de
    /// développement (.dev), qui ne doit pas se remplacer par une version publiée.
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

    // MARK: Dossier du Finder

    /// Dernier état connu ; il est redemandé à macOS à chaque appel, sans attendre.
    func currentFolderState() -> Int32 {
        NSFileProviderManager.getDomainsWithCompletionHandler { [weak self] domains, error in
            guard let self, error == nil else { return }
            let present = domains.contains { $0.identifier == self.domain.identifier }
            self.lock.lock()
            self.folderState = present ? 1 : 0
            self.lock.unlock()
        }
        lock.lock()
        defer { lock.unlock() }
        return folderState
    }

    /// Ajoute ou retire le dossier et attend la réponse de macOS. Jamais depuis le fil principal.
    func setFolder(_ enabled: Bool) -> String? {
        let done = DispatchSemaphore(value: 0)
        var failure: String?
        let completion: (Error?) -> Void = { error in
            failure = error?.localizedDescription
            done.signal()
        }
        if enabled {
            NSFileProviderManager.add(domain, completionHandler: completion)
        } else {
            NSFileProviderManager.remove(domain, completionHandler: completion)
        }
        done.wait()
        if failure == nil {
            lock.lock()
            folderState = enabled ? 1 : 0
            lock.unlock()
        }
        return failure
    }

    /// Prévient le Finder qu'il y a du nouveau (sans effet si le dossier n'est pas activé).
    func signal() {
        NSFileProviderManager(for: domain)?.signalEnumerator(for: .workingSet) { _ in }
    }

    // MARK: Barre des menus et mises à jour

    /// À appeler une fois l'app lancée, sur le fil principal.
    func ready() {
        if updatesAvailable {
            updater = SPUStandardUpdaterController(startingUpdater: true, updaterDelegate: nil, userDriverDelegate: nil)
        }
        let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
        let menu = NSMenu()
        let summary = NSMenuItem(title: "BetterDrive", action: nil, keyEquivalent: "")
        summary.isEnabled = false
        menu.addItem(summary)
        menu.addItem(.separator())
        menu.addItem(entry("Ouvrir BetterDrive", #selector(openWindow)))
        menu.addItem(entry("Actualiser maintenant", #selector(refreshNow)))
        let updates = entry("Rechercher des mises à jour…", #selector(checkUpdates))
        updates.isEnabled = updatesAvailable
        menu.addItem(updates)
        menu.addItem(.separator())
        menu.addItem(entry("Quitter BetterDrive", #selector(quit)))
        menu.autoenablesItems = false
        item.menu = menu
        statusItem = item
        summaryItem = summary
        updatesItem = updates
        setMenu(summary: "BetterDrive", alert: false)
    }

    private func entry(_ title: String, _ action: Selector) -> NSMenuItem {
        let item = NSMenuItem(title: title, action: action, keyEquivalent: "")
        item.target = self
        return item
    }

    /// Icône propre à BetterDrive (nuage plein et double chevron), en image modèle :
    /// macOS la teinte selon la barre des menus claire ou sombre.
    func setMenu(summary: String, alert: Bool) {
        summaryItem?.title = summary
        let image = NSImage(named: alert ? "MenuIconAlert" : "MenuIcon")
        image?.isTemplate = true
        statusItem?.button?.image = image
        statusItem?.button?.setAccessibilityLabel("BetterDrive")
    }

    @objc private func openWindow() {
        bd_app_command(0)
        NSApp.activate(ignoringOtherApps: true)
    }

    @objc private func refreshNow() { bd_app_command(1) }

    @objc func checkUpdates() { updater?.checkForUpdates(nil) }

    @objc private func quit() { NSApp.terminate(nil) }

    // MARK: Ouverture de session

    /// -1 : lire seulement ; 0 ou 1 : régler. Renvoie l'état en vigueur, ou -2 si macOS refuse.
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

// MARK: Fonctions C appelées par la fenêtre (crates/bd-app/src/mac.rs)
// Les chaînes renvoyées sont allouées par strdup : la fenêtre les libère.

@_cdecl("bd_host_data_dir")
func bd_host_data_dir() -> UnsafeMutablePointer<CChar>? {
    guard let url = try? Engine.dataDirectory() else { return nil }
    return strdup(url.path)
}

@_cdecl("bd_host_info")
func bd_host_info(_ key: UnsafePointer<CChar>) -> UnsafeMutablePointer<CChar>? {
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

@_cdecl("bd_host_menu")
func bd_host_menu(_ summary: UnsafePointer<CChar>, _ alert: Int32) {
    let text = String(cString: summary)
    onMain { HostServices.shared.setMenu(summary: text, alert: alert != 0) }
}

@_cdecl("bd_host_ready")
func bd_host_ready() { onMain { HostServices.shared.ready() } }
