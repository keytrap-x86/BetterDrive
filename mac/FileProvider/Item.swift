import FileProvider
import UniformTypeIdentifiers

/// Un élément du OneDrive tel que le Finder le voit. Modifiable seulement dans
/// le dossier d'écriture choisi dans l'app (`canWrite`, `canAdd`).
final class Item: NSObject, NSFileProviderItem {
    let itemIdentifier: NSFileProviderItemIdentifier
    let parentItemIdentifier: NSFileProviderItemIdentifier
    let filename: String
    let isFolder: Bool
    let documentSize: NSNumber?
    let contentModificationDate: Date?
    let itemVersion: NSFileProviderItemVersion
    let canWrite: Bool
    let canAdd: Bool

    /// `rootID` est l'identifiant de la racine du drive : le Finder la désigne
    /// toujours par `.rootContainer`, jamais par son identifiant OneDrive.
    init?(json: Any, rootID: String) {
        guard let d = json as? [String: Any],
              let id = d["id"] as? String,
              let name = d["name"] as? String
        else { return nil }
        let folder = d["folder"] as? Bool ?? false
        let parent = d["parent"] as? String
        itemIdentifier = id == rootID ? .rootContainer : NSFileProviderItemIdentifier(id)
        parentItemIdentifier = (parent == nil || parent == rootID) ? .rootContainer : NSFileProviderItemIdentifier(parent!)
        filename = id == rootID ? "BetterDrive" : name
        isFolder = folder
        documentSize = folder ? nil : (d["size"] as? NSNumber)
        if let iso = d["modified"] as? String {
            contentModificationDate = Item.parseDate(iso)
        } else {
            contentModificationDate = nil
        }
        let version = (d["version"] as? String ?? "")
        let content = (d["contentVersion"] as? String ?? version)
        canWrite = d["canWrite"] as? Bool ?? false
        canAdd = d["canAdd"] as? Bool ?? false
        // Les droits font partie de la version : s'ils changent, le Finder relit l'élément.
        let rights = (canWrite ? "w" : "") + (canAdd ? "a" : "")
        itemVersion = NSFileProviderItemVersion(
            contentVersion: Data(content.utf8),
            metadataVersion: Data((version + Item.rightsMark + rights).utf8)
        )
    }

    var contentType: UTType {
        if isFolder { return .folder }
        let ext = (filename as NSString).pathExtension
        return UTType(filenameExtension: ext) ?? .data
    }

    private static let rightsMark = "|bd:"

    /// La version OneDrive (eTag) contenue dans une version vue par le Finder.
    static func engineVersion(of version: NSFileProviderItemVersion) -> String? {
        guard let text = String(data: version.metadataVersion, encoding: .utf8),
              let mark = text.range(of: rightsMark, options: .backwards)
        else { return nil }
        return String(text[..<mark.lowerBound])
    }

    /// Pas de `.allowsTrashing` : il n'y a pas de corbeille locale, une
    /// suppression part directement dans la corbeille de OneDrive.
    var capabilities: NSFileProviderItemCapabilities {
        var caps: NSFileProviderItemCapabilities = isFolder ? [.allowsReading, .allowsContentEnumerating] : [.allowsReading]
        if canWrite {
            caps.formUnion([.allowsRenaming, .allowsReparenting, .allowsDeleting])
            if !isFolder { caps.insert(.allowsWriting) }
        }
        if canAdd { caps.insert(.allowsAddingSubItems) }
        return caps
    }

    private static func parseDate(_ iso: String) -> Date? {
        let withFraction = ISO8601DateFormatter()
        withFraction.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        if let d = withFraction.date(from: iso) { return d }
        return ISO8601DateFormatter().date(from: iso)
    }
}
