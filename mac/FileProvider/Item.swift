import FileProvider
import UniformTypeIdentifiers

/// Un élément du OneDrive tel que le Finder le voit. Lecture seule pour l'instant.
final class Item: NSObject, NSFileProviderItem {
    let itemIdentifier: NSFileProviderItemIdentifier
    let parentItemIdentifier: NSFileProviderItemIdentifier
    let filename: String
    let isFolder: Bool
    let documentSize: NSNumber?
    let contentModificationDate: Date?
    let itemVersion: NSFileProviderItemVersion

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
        itemVersion = NSFileProviderItemVersion(
            contentVersion: Data(content.utf8),
            metadataVersion: Data(version.utf8)
        )
    }

    var contentType: UTType {
        if isFolder { return .folder }
        let ext = (filename as NSString).pathExtension
        return UTType(filenameExtension: ext) ?? .data
    }

    var capabilities: NSFileProviderItemCapabilities {
        isFolder ? [.allowsReading, .allowsContentEnumerating] : [.allowsReading]
    }

    private static func parseDate(_ iso: String) -> Date? {
        let withFraction = ISO8601DateFormatter()
        withFraction.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        if let d = withFraction.date(from: iso) { return d }
        return ISO8601DateFormatter().date(from: iso)
    }
}
