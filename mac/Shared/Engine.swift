import Foundation

/// Erreur renvoyée par le moteur, avec son code (`not_found`, `network`, …).
struct EngineError: Error, LocalizedError {
    let code: String
    let message: String
    var errorDescription: String? { message }
}

/// Le moteur BetterDrive (Rust), appelé par son pont C en JSON.
/// Les appels peuvent bloquer sur le réseau : jamais depuis le fil principal.
/// Le pont protège son état par des verrous : une instance peut servir plusieurs fils.
final class Engine: @unchecked Sendable {
    private let handle: OpaquePointer

    /// Dossier partagé entre l'app et l'extension : base d'état et jeton.
    static func dataDirectory() throws -> URL {
        guard let group = Bundle.main.object(forInfoDictionaryKey: "BDAppGroup") as? String,
              let url = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: group)
        else {
            throw EngineError(code: "no_group", message: "Groupe d'apps introuvable (clé BDAppGroup).")
        }
        let dir = url.appendingPathComponent("BetterDrive", isDirectory: true)
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    init(dataDirectory: URL) throws {
        guard let h = dataDirectory.path.withCString({ bd_open($0) }) else {
            let raw = bd_last_error()
            defer { bd_string_free(raw) }
            let message = raw.map { String(cString: $0) } ?? "ouverture impossible"
            throw EngineError(code: "open_failed", message: message)
        }
        handle = h
    }

    deinit { bd_close(handle) }

    /// Exécute une opération et renvoie la valeur de `ok`.
    @discardableResult
    func call(_ op: String, _ params: [String: Any] = [:]) throws -> Any {
        var request = params
        request["op"] = op
        let body = try JSONSerialization.data(withJSONObject: request)
        guard let text = String(data: body, encoding: .utf8) else {
            throw EngineError(code: "bad_request", message: "requête illisible")
        }
        guard let raw = text.withCString({ bd_call(handle, $0) }) else {
            throw EngineError(code: "internal", message: "pas de réponse du moteur")
        }
        defer { bd_string_free(raw) }
        let reply = try JSONSerialization.jsonObject(with: Data(String(cString: raw).utf8), options: [.fragmentsAllowed])
        guard let dict = reply as? [String: Any] else {
            throw EngineError(code: "internal", message: "réponse inattendue du moteur")
        }
        if let message = dict["error"] as? String {
            throw EngineError(code: dict["code"] as? String ?? "internal", message: message)
        }
        return dict["ok"] ?? NSNull()
    }
}
