import FileProvider
import AppKit
import ServiceManagement
import Sparkle
import SwiftUI

/// App hôte minimale : elle enregistre le dossier BetterDrive auprès de macOS
/// et relit OneDrive en arrière-plan. Elle vit dans la barre des menus : fermer
/// la fenêtre n'arrête pas la relecture. L'interface finale sera en GPUI.
@main
struct BetterDriveApp: App {
    @StateObject private var model = Model()
    @StateObject private var updates = Updates()

    var body: some Scene {
        Window("BetterDrive", id: "main") {
            ContentView(model: model, updates: updates).frame(minWidth: 680, minHeight: 620)
        }
        MenuBarExtra {
            MenuContent(model: model, updates: updates)
        } label: {
            // Icône propre à BetterDrive (nuage plein et double chevron), en image
            // modèle : macOS la teinte selon la barre des menus claire ou sombre.
            Image(model.refusals.isEmpty ? "MenuIcon" : "MenuIconAlert")
                .accessibilityLabel("BetterDrive")
        }
    }
}

struct MenuContent: View {
    @ObservedObject var model: Model
    @ObservedObject var updates: Updates
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        Text(model.menuSummary)
        if !model.refusals.isEmpty {
            Text("\(model.refusals.count) élément(s) non envoyé(s)")
        }
        Divider()
        Button("Ouvrir BetterDrive") {
            openWindow(id: "main")
            NSApp.activate(ignoringOtherApps: true)
        }
        Button("Actualiser maintenant") { model.refresh() }.disabled(model.busy || !model.signedIn)
        Button("Rechercher des mises à jour…") { updates.check() }.disabled(!updates.available)
        Divider()
        Button("Quitter BetterDrive") { NSApp.terminate(nil) }
    }
}

/// Mises à jour par Sparkle : l'app consulte le flux publié avec chaque version,
/// vérifie la signature de la mise à jour, puis se remplace elle-même.
@MainActor
final class Updates: ObservableObject {
    private let controller: SPUStandardUpdaterController?

    init() {
        // Sans clé publique ni flux (build de développement), pas de mises à jour.
        let info = Bundle.main.infoDictionary ?? [:]
        let key = info["SUPublicEDKey"] as? String ?? ""
        let feed = info["SUFeedURL"] as? String ?? ""
        // La version de développement (.dev) ne doit pas se remplacer par une version publiée.
        let isDev = (Bundle.main.bundleIdentifier ?? "").hasSuffix(".dev")
        if key.isEmpty || feed.isEmpty || isDev {
            controller = nil
        } else {
            controller = SPUStandardUpdaterController(startingUpdater: true, updaterDelegate: nil, userDriverDelegate: nil)
        }
    }

    var available: Bool { controller != nil }

    var version: String {
        let info = Bundle.main.infoDictionary ?? [:]
        return "\(info["CFBundleShortVersionString"] as? String ?? "?") (\(info["CFBundleVersion"] as? String ?? "?"))"
    }

    func check() { controller?.checkForUpdates(nil) }
}

/// Une écriture que le moteur a refusée, à montrer telle quelle.
struct Refusal: Identifiable {
    let id: Int
    let text: String
}

@MainActor
final class Model: ObservableObject {
    @Published var refusals: [Refusal] = []

    @Published var status = "Prêt."
    @Published var busy = false
    @Published var signedIn = false
    /// Code à saisir sur la page Microsoft pendant une connexion.
    @Published var loginCode: String?
    /// Dernière relecture automatique de OneDrive.
    @Published var lastSync: Date?
    /// Chemin saisi pour le dossier d'écriture, et celui qui est en vigueur (nil = lecture seule).
    @Published var writeFolder = "BetterDrive-Test"
    @Published var writeScope: String?

    private let domain = NSFileProviderDomain(
        identifier: NSFileProviderDomainIdentifier("onedrive"),
        displayName: "OneDrive"
    )
    private var engine: Engine?
    private var background: [Task<Void, Never>] = []

    init() {
        loadStatus()
        // Relecture automatique de OneDrive : toutes les 10 secondes tant que l'app tourne,
        // fenêtre ouverte ou non.
        background.append(Task { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: 10_000_000_000)
                await self?.autoRefresh()
            }
        })
        // L'extension note ses refus dans un fichier partagé : on le relit régulièrement.
        background.append(Task { [weak self] in
            while !Task.isCancelled {
                self?.loadRefusals()
                try? await Task.sleep(nanoseconds: 4_000_000_000)
            }
        })
    }

    /// BetterDrive se lance-t-il à l'ouverture de session ? (Réglage de macOS, modifiable
    /// aussi dans Réglages Système > Général > Ouverture.)
    @Published var launchAtLogin = SMAppService.mainApp.status == .enabled

    func setLaunchAtLogin(_ wanted: Bool) {
        do {
            if wanted { try SMAppService.mainApp.register() } else { try SMAppService.mainApp.unregister() }
        } catch {
            status = "Erreur : \(error.localizedDescription)"
        }
        launchAtLogin = SMAppService.mainApp.status == .enabled
    }

    var menuSummary: String {
        guard signedIn else { return "Pas connecté à OneDrive" }
        guard let lastSync else { return "Connecté à OneDrive" }
        return "À jour à \(lastSync.formatted(date: .omitted, time: .shortened))"
    }

    var dataPath: String { (try? Engine.dataDirectory().path) ?? "(groupe d'apps introuvable)" }

    /// Une seule instance du moteur pour toute l'app.
    private func shared() throws -> Engine {
        if let engine { return engine }
        let opened = try Engine(dataDirectory: try Engine.dataDirectory())
        engine = opened
        return opened
    }

    func loadStatus() {
        do {
            let reply = try shared().call("status") as? [String: Any] ?? [:]
            signedIn = (reply["signedIn"] as? Bool ?? false) && (reply["ready"] as? Bool ?? false)
            status = signedIn ? "Connecté à OneDrive." : "Pas encore connecté à OneDrive."
            if signedIn {
                writeScope = (try shared().call("write_scope") as? [String: Any])?["path"] as? String
            }
        } catch {
            status = "Erreur : \(error.localizedDescription)"
        }
    }

    /// Connexion par code : la page Microsoft s'ouvre, on y saisit le code affiché.
    func signIn() {
        guard let clientID = Bundle.main.object(forInfoDictionaryKey: "BDClientID") as? String, !clientID.isEmpty else {
            status = "Erreur : identifiant d'application manquant (BD_CLIENT_ID)."
            return
        }
        run("Demande d'un code de connexion…") {
            let engine = try self.shared()
            let begin: [String: String] = try await Task.detached {
                let reply = try engine.call("login_begin", ["client_id": clientID]) as? [String: Any] ?? [:]
                return ["uri": reply["uri"] as? String ?? "", "code": reply["code"] as? String ?? ""]
            }.value
            let code = begin["code"] ?? ""
            self.loginCode = code
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString(code, forType: .string)
            if let url = URL(string: begin["uri"] ?? "") { NSWorkspace.shared.open(url) }
            self.status = "Saisis le code \(code) sur la page Microsoft qui vient de s'ouvrir (il est déjà copié)."

            let owner: String = try await Task.detached {
                let reply = try engine.call("login_finish") as? [String: Any] ?? [:]
                return reply["owner"] as? String ?? ""
            }.value
            self.loginCode = nil
            self.signedIn = true

            self.status = "Connecté\(owner.isEmpty ? "" : " (\(owner))"). Première lecture du OneDrive…"
            let summary = try await self.readRemote(engine)
            return "Connecté. \(summary) Tu peux activer le dossier dans le Finder."
        }
    }

    func enable() {
        run("Activation du dossier…") {
            try await NSFileProviderManager.add(self.domain)
            return "Dossier activé. S'il reste vide dans le Finder, autorise BetterDrive dans Réglages Système > Général > Ouverture et extensions > Fournisseurs de fichiers."
        }
    }

    func disable() {
        run("Retrait du dossier…") {
            try await NSFileProviderManager.remove(self.domain)
            return "Dossier retiré du Finder. Rien n'a été supprimé sur OneDrive."
        }
    }

    /// Relit le journal des écritures refusées (lecture d'un petit fichier, sans réseau).
    func loadRefusals() {
        guard let list = try? shared().call("refusals") as? [[String: Any]] else { return }
        let formatter = DateFormatter()
        formatter.dateFormat = "HH:mm:ss"
        refusals = list.enumerated().map { index, entry in
            let when = Date(timeIntervalSince1970: (entry["when"] as? NSNumber)?.doubleValue ?? 0)
            let action = entry["action"] as? String ?? ""
            let what = entry["what"] as? String ?? ""
            let reason = entry["reason"] as? String ?? ""
            return Refusal(id: list.count - index, text: "\(formatter.string(from: when))  Impossible de \(action) « \(what) » : \(reason)")
        }
    }

    func clearRefusals() {
        _ = try? shared().call("clear_refusals")
        refusals = []
    }

    /// Autorise les écritures dans un seul dossier du OneDrive ; partout ailleurs, lecture seule.
    func allowWrites() {
        let path = writeFolder.trimmingCharacters(in: CharacterSet(charactersIn: "/ "))
        guard !path.isEmpty else {
            status = "Indique le chemin du dossier de test dans OneDrive."
            return
        }
        run("Recherche du dossier…") {
            let engine = try self.shared()
            let found: String = try await Task.detached {
                // Relit d'abord OneDrive : le dossier vient peut-être d'être créé.
                try engine.call("refresh")
                let reply = try engine.call("set_write_scope", ["path": path]) as? [String: Any] ?? [:]
                return reply["path"] as? String ?? path
            }.value
            self.writeScope = found
            await self.signal()
            return "Écriture autorisée dans « \(found) » seulement. Le reste du OneDrive reste en lecture seule."
        }
    }

    func forbidWrites() {
        run("Retour en lecture seule…") {
            let engine = try self.shared()
            try await Task.detached { _ = try engine.call("set_write_scope") }.value
            self.writeScope = nil
            await self.signal()
            return "Lecture seule partout."
        }
    }

    /// Prévient le Finder qu'il y a du nouveau (sans effet si le dossier n'est pas activé).
    private func signal() async {
        if let manager = NSFileProviderManager(for: domain) {
            try? await manager.signalEnumerator(for: .workingSet)
        }
    }

    /// Relit OneDrive en arrière-plan, sans toucher à la ligne d'état : c'est ce
    /// qui fait arriver dans le Finder les changements faits ailleurs.
    func autoRefresh() async {
        guard signedIn, !busy, let engine = try? shared() else { return }
        let changed: Bool = await Task.detached {
            guard let reply = try? engine.call("refresh", ["min_interval": 8]) as? [String: Any] else { return false }
            let upserted = (reply["upserted"] as? NSNumber)?.intValue ?? 0
            let deleted = (reply["deleted"] as? NSNumber)?.intValue ?? 0
            return upserted + deleted > 0
        }.value
        if changed { await signal() }
        lastSync = Date()
    }

    func refresh() {
        run("Lecture du OneDrive…") {
            try await self.readRemote(try self.shared())
        }
    }

    private func readRemote(_ engine: Engine) async throws -> String {
        let summary: String = try await Task.detached {
            let reply = try engine.call("refresh") as? [String: Any] ?? [:]
            return "Lu : \(reply["upserted"] ?? 0) éléments, \(reply["deleted"] ?? 0) suppressions."
        }.value
        await signal()
        return summary
    }

    private func run(_ label: String, _ work: @escaping @MainActor () async throws -> String) {
        busy = true
        status = label
        Task {
            do { status = try await work() } catch {
                loginCode = nil
                status = "Erreur : \(error.localizedDescription)"
            }
            busy = false
        }
    }
}

struct ContentView: View {
    @ObservedObject var model: Model
    @ObservedObject var updates: Updates

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("BetterDrive").font(.title2).bold()
            Text("Le dossier liste ton OneDrive et télécharge un fichier quand tu l'ouvres. Il ne peut rien modifier sur OneDrive, sauf dans le dossier de test que tu autorises ci-dessous.")
                .fixedSize(horizontal: false, vertical: true)
            HStack {
                Button(model.signedIn ? "Se reconnecter" : "Se connecter à OneDrive") { model.signIn() }
                Button("Activer le dossier dans le Finder") { model.enable() }.disabled(!model.signedIn)
                Button("Actualiser depuis OneDrive") { model.refresh() }.disabled(!model.signedIn)
                Button("Retirer le dossier") { model.disable() }
            }
            .disabled(model.busy)
            if let code = model.loginCode {
                Text(code).font(.system(.title, design: .monospaced)).bold().textSelection(.enabled)
            }
            Text(model.status).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            if let last = model.lastSync {
                Text("Relecture automatique de OneDrive toutes les 10 s, même fenêtre fermée (icône dans la barre des menus). Dernière : \(last.formatted(date: .omitted, time: .standard)).")
                    .font(.caption).foregroundStyle(.secondary)
            }
            Toggle("Lancer BetterDrive à l'ouverture de session", isOn: Binding(
                get: { model.launchAtLogin },
                set: { model.setLaunchAtLogin($0) }
            ))
            Divider()
            Text("Écriture (essai)").font(.headline)
            Text(model.writeScope.map { "Autorisée dans « \($0) » seulement." } ?? "Désactivée : lecture seule partout.")
                .foregroundStyle(model.writeScope == nil ? Color.secondary : Color.orange)
            HStack {
                TextField("Dossier de test dans OneDrive", text: $model.writeFolder).frame(maxWidth: 260)
                Button("Autoriser l'écriture dans ce dossier") { model.allowWrites() }
                Button("Lecture seule") { model.forbidWrites() }.disabled(model.writeScope == nil)
            }
            .disabled(model.busy || !model.signedIn)
            if !model.refusals.isEmpty {
                HStack {
                    Text("Non envoyé sur OneDrive (\(model.refusals.count))").font(.headline).foregroundStyle(.red)
                    Button("Effacer la liste") { model.clearRefusals() }
                }
                ScrollView {
                    VStack(alignment: .leading, spacing: 4) {
                        ForEach(model.refusals) { refusal in
                            Text(refusal.text).font(.callout).textSelection(.enabled)
                                .frame(maxWidth: .infinity, alignment: .leading)
                        }
                    }
                }
                .frame(maxHeight: 120)
            }
            Divider()
            HStack {
                Text("Version \(updates.version)").font(.caption)
                Button("Rechercher des mises à jour…") { updates.check() }.disabled(!updates.available)
                if !updates.available {
                    Text("(désactivées dans cette version de développement)").font(.caption).foregroundStyle(.secondary)
                }
            }
            Text("Données (base d'état et jeton) :").font(.caption)
            Text(model.dataPath).font(.caption.monospaced()).textSelection(.enabled)
            Spacer()
        }
        .padding(20)
    }
}
