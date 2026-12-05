import FileProvider
import SwiftUI

/// App hôte minimale : elle enregistre le dossier BetterDrive auprès de macOS
/// et relit le OneDrive à la demande. L'interface finale sera en GPUI.
@main
struct BetterDriveApp: App {
    var body: some Scene {
        WindowGroup("BetterDrive") {
            ContentView().frame(minWidth: 460, minHeight: 320)
        }
    }
}

@MainActor
final class Model: ObservableObject {
    @Published var status = "Prêt."
    @Published var busy = false

    private let domain = NSFileProviderDomain(
        identifier: NSFileProviderDomainIdentifier("onedrive"),
        displayName: "OneDrive"
    )

    var dataPath: String { (try? Engine.dataDirectory().path) ?? "(groupe d'apps introuvable)" }

    func enable() {
        run("Activation du dossier…") {
            try await NSFileProviderManager.add(self.domain)
            return "Dossier activé : BetterDrive apparaît dans le Finder, sous Emplacements."
        }
    }

    func disable() {
        run("Retrait du dossier…") {
            try await NSFileProviderManager.remove(self.domain)
            return "Dossier retiré du Finder. Rien n'a été supprimé sur OneDrive."
        }
    }

    func refresh() {
        run("Lecture du OneDrive…") {
            let summary: String = try await Task.detached {
                let engine = try Engine(dataDirectory: try Engine.dataDirectory())
                let reply = try engine.call("refresh") as? [String: Any] ?? [:]
                return "Lu : \(reply["upserted"] ?? 0) éléments, \(reply["deleted"] ?? 0) suppressions."
            }.value
            // Prévient le Finder qu'il y a du nouveau.
            if let manager = NSFileProviderManager(for: self.domain) {
                try await manager.signalEnumerator(for: .workingSet)
            }
            return summary
        }
    }

    private func run(_ label: String, _ work: @escaping () async throws -> String) {
        busy = true
        status = label
        Task {
            do { status = try await work() } catch { status = "Erreur : \(error.localizedDescription)" }
            busy = false
        }
    }
}

struct ContentView: View {
    @StateObject private var model = Model()

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("BetterDrive").font(.title2).bold()
            Text("Prototype en lecture seule : le dossier liste ton OneDrive et télécharge un fichier quand tu l'ouvres. Il ne peut rien modifier sur OneDrive.")
                .fixedSize(horizontal: false, vertical: true)
            HStack {
                Button("Activer le dossier dans le Finder") { model.enable() }
                Button("Actualiser depuis OneDrive") { model.refresh() }
                Button("Retirer le dossier") { model.disable() }
            }
            .disabled(model.busy)
            Text(model.status).foregroundStyle(.secondary)
            Divider()
            Text("Données (base d'état et jeton) :").font(.caption)
            Text(model.dataPath).font(.caption.monospaced()).textSelection(.enabled)
            Spacer()
        }
        .padding(20)
    }
}
