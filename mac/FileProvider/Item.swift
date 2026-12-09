import FileProvider
import UniformTypeIdentifiers

/// A OneDrive item as Finder sees it. Granular write capabilities
/// (`canWrite`, `canAdd`, `canDelete`) reflect the user's OneDrive and SharePoint permissions.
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
    let canDelete: Bool
    let isShared: Bool

    /// `rootID` is the identifier of the drive root: Finder always refers to it
    /// as `.rootContainer`, never by its OneDrive identifier.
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
        canDelete = (d["canDelete"] as? Bool) ?? canWrite
        isShared = d["shared"] as? Bool ?? false
        // Rights and shared state are part of the version: if they change, Finder reads the item again.
        let rights = (canWrite ? "w" : "") + (canAdd ? "a" : "") + (canDelete ? "d" : "") + (isShared ? "s" : "")
        itemVersion = NSFileProviderItemVersion(
            contentVersion: Data(content.utf8),
            metadataVersion: Data((version + Item.rightsMark + rights).utf8)
        )
    }

    private static let officeExtensions: Set<String> = [
        "docx", "docm", "xlsx", "xlsm", "xlsb", "pptx", "pptm",
    ]

    /// Matches `crates/bd-ffi/src/office_integration/core.rs::is_office_temp_file`.
    static func isOfficeTempFilename(_ name: String) -> Bool {
        let lower = name.lowercased()
        return lower.hasPrefix("~$")
            || lower.hasPrefix(".~")
            || lower.hasSuffix(".tmp")
            || lower.hasPrefix("~wrl")
            || (lower.hasPrefix("~") && lower.hasSuffix(".tmp"))
    }

    /// Returns `true` for supported Office document extensions eligible for "Open with AutoSave".
    static func isSupportedOfficeFilename(_ name: String) -> Bool {
        guard !name.isEmpty, !isOfficeTempFilename(name) else { return false }
        let ext = (name as NSString).pathExtension.lowercased()
        return officeExtensions.contains(ext)
    }

    var userInfo: [AnyHashable: Any]? {
        let isItem = itemIdentifier != .rootContainer
        let isFile = isItem && !isFolder
        return [
            "isItem": isItem,
            "isFile": isFile,
            "isOfficeFile": isFile && Item.isSupportedOfficeFilename(filename),
        ]
    }

    var contentType: UTType {
        if isFolder { return .folder }
        let ext = (filename as NSString).pathExtension
        return UTType(filenameExtension: ext) ?? .data
    }

    private static let rightsMark = "|bd:"

    /// The OneDrive version (eTag) contained in a version Finder saw.
    static func engineVersion(of version: NSFileProviderItemVersion) -> String? {
        guard let text = String(data: version.metadataVersion, encoding: .utf8),
              let mark = text.range(of: rightsMark, options: .backwards)
        else { return nil }
        return String(text[..<mark.lowerBound])
    }

    /// No `.allowsTrashing`: there is no local trash, a deletion goes straight
    /// to the OneDrive recycle bin. Granular SharePoint roles (e.g. Contribute
    /// without Delete) are reflected directly in Finder capabilities.
    var capabilities: NSFileProviderItemCapabilities {
        var caps: NSFileProviderItemCapabilities = isFolder ? [.allowsReading, .allowsContentEnumerating] : [.allowsReading]
        if canWrite {
            caps.insert(.allowsRenaming)
            if !isFolder { caps.insert(.allowsWriting) }
            if canDelete { caps.insert(.allowsReparenting) }
        }
        if canDelete { caps.insert(.allowsDeleting) }
        if canAdd { caps.insert(.allowsAddingSubItems) }
        return caps
    }

    private static let isoWithFractional = Date.ISO8601FormatStyle(includingFractionalSeconds: true)
    private static let isoPlain = Date.ISO8601FormatStyle(includingFractionalSeconds: false)

    private static func parseDate(_ iso: String) -> Date? {
        (try? isoWithFractional.parse(iso)) ?? (try? isoPlain.parse(iso))
    }
}
