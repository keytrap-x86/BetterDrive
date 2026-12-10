import FileProvider
import UniformTypeIdentifiers
import XCTest

final class ItemTests: XCTestCase {
    private func decodeItem(_ json: String) throws -> EngineItem {
        try JSONDecoder().decode(EngineItem.self, from: Data(json.utf8))
    }

    func testEngineItemRejectsMalformedJSON() {
        XCTAssertThrowsError(try decodeItem(#""not a dict""#))
        XCTAssertThrowsError(try decodeItem(#"{"name": "missing-id.txt", "folder": false}"#))
        XCTAssertThrowsError(try decodeItem(#"{"id": "item-1", "folder": false}"#))
    }

    func testRootItemMapsToRootContainerAndUsesBetterDriveFilename() throws {
        let engineItem = try decodeItem(#"""
        {
            "id": "root-1",
            "name": "root",
            "folder": true,
            "version": "etag-root",
            "canWrite": true,
            "canAdd": true,
            "canDelete": false
        }
        """#)
        let item = Item(engineItem: engineItem, rootID: "root-1")
        XCTAssertEqual(item.itemIdentifier, .rootContainer)
        XCTAssertEqual(item.parentItemIdentifier, .rootContainer)
        XCTAssertEqual(item.filename, "BetterDrive")
        XCTAssertEqual(item.isFolder, true)
        XCTAssertNil(item.documentSize)
        XCTAssertEqual(item.contentType, .folder)
        XCTAssertEqual(item.userInfo?["isItem"] as? Bool, false)
        XCTAssertEqual(item.userInfo?["isFile"] as? Bool, false)
    }

    func testFileItemParsesMetadataDatesContentTypeAndVersions() throws {
        let engineItem = try decodeItem(#"""
        {
            "id": "file-42",
            "parent": "root-1",
            "name": "Quarterly.pdf",
            "folder": false,
            "size": 4096,
            "modified": "2026-05-10T14:30:00.123Z",
            "version": "\"{GUID},3\"",
            "contentVersion": "ctag-9",
            "canWrite": true,
            "canAdd": false,
            "canDelete": true,
            "shared": true
        }
        """#)
        let item = Item(engineItem: engineItem, rootID: "root-1")
        XCTAssertEqual(item.itemIdentifier, NSFileProviderItemIdentifier("file-42"))
        XCTAssertEqual(item.parentItemIdentifier, .rootContainer)
        XCTAssertEqual(item.filename, "Quarterly.pdf")
        XCTAssertFalse(item.isFolder)
        XCTAssertEqual(item.documentSize, NSNumber(value: 4096))
        XCTAssertNotNil(item.contentModificationDate)
        XCTAssertEqual(item.contentType, .pdf)
        XCTAssertTrue(item.isShared)
        XCTAssertEqual(item.userInfo?["isItem"] as? Bool, true)
        XCTAssertEqual(item.userInfo?["isFile"] as? Bool, true)

        XCTAssertEqual(String(data: item.itemVersion.contentVersion, encoding: .utf8), "ctag-9")
        XCTAssertEqual(Item.engineVersion(of: item.itemVersion), "\"{GUID},3\"")

        let plainEngineItem = try decodeItem(#"""
        {
            "id": "file-43",
            "parent": "folder-7",
            "name": "README",
            "folder": false,
            "modified": "2026-05-10T14:30:00Z"
        }
        """#)
        let plainItem = Item(engineItem: plainEngineItem, rootID: "root-1")
        XCTAssertEqual(plainItem.parentItemIdentifier, NSFileProviderItemIdentifier("folder-7"))
        XCTAssertNotNil(plainItem.contentModificationDate)
        XCTAssertEqual(plainItem.contentType, .data)
    }

    func testCapabilitiesReflectGranularSharePointPermissions() throws {
        // Read-only file.
        let roFile = Item(engineItem: try decodeItem(#"""
        {
            "id": "f-ro",
            "name": "Policy.docx",
            "folder": false,
            "canWrite": false,
            "canDelete": false
        }
        """#), rootID: "root")
        XCTAssertEqual(roFile.capabilities, [.allowsReading])

        // Contribute-without-delete file: writable & renamable, not deletable or reparentable.
        let contribFile = Item(engineItem: try decodeItem(#"""
        {
            "id": "f-contrib",
            "name": "Draft.docx",
            "folder": false,
            "canWrite": true,
            "canDelete": false
        }
        """#), rootID: "root")
        XCTAssertTrue(contribFile.capabilities.contains(.allowsReading))
        XCTAssertTrue(contribFile.capabilities.contains(.allowsWriting))
        XCTAssertTrue(contribFile.capabilities.contains(.allowsRenaming))
        XCTAssertFalse(contribFile.capabilities.contains(.allowsDeleting))
        XCTAssertFalse(contribFile.capabilities.contains(.allowsReparenting))

        // Full-access folder: enumerating, renaming, reparenting, deleting, adding sub-items.
        // Note: on macOS FileProvider, `.allowsAddingSubItems` and `.allowsWriting` share the same bitmask.
        let rwFolder = Item(engineItem: try decodeItem(#"""
        {
            "id": "d-rw",
            "name": "Projects",
            "folder": true,
            "canWrite": true,
            "canAdd": true,
            "canDelete": true
        }
        """#), rootID: "root")
        XCTAssertTrue(rwFolder.capabilities.contains(.allowsReading))
        XCTAssertTrue(rwFolder.capabilities.contains(.allowsContentEnumerating))
        XCTAssertTrue(rwFolder.capabilities.contains(.allowsRenaming))
        XCTAssertTrue(rwFolder.capabilities.contains(.allowsReparenting))
        XCTAssertTrue(rwFolder.capabilities.contains(.allowsDeleting))
        XCTAssertTrue(rwFolder.capabilities.contains(.allowsAddingSubItems))

        // Writable folder without `canAdd` must not advertise `.allowsAddingSubItems` / `.allowsWriting`.
        let noAddFolder = Item(engineItem: try decodeItem(#"""
        {
            "id": "d-noadd",
            "name": "LockedInbox",
            "folder": true,
            "canWrite": true,
            "canAdd": false,
            "canDelete": false
        }
        """#), rootID: "root")
        XCTAssertTrue(noAddFolder.capabilities.contains(.allowsRenaming))
        XCTAssertFalse(noAddFolder.capabilities.contains(.allowsAddingSubItems))
        XCTAssertFalse(noAddFolder.capabilities.contains(.allowsWriting))
    }

    func testEngineVersionReturnsNilWithoutRightsMarker() {
        let rawVersion = NSFileProviderItemVersion(
            contentVersion: Data("c1".utf8),
            metadataVersion: Data("plain-etag".utf8)
        )
        XCTAssertNil(Item.engineVersion(of: rawVersion))
    }

    func testProviderErrorNeverReturnsBareFilenameCollisionForNameTaken() {
        let err = Enumerator.providerError(EngineError(code: "name_taken", message: "an item with this name already exists")) as NSError
        XCTAssertEqual(err.domain, NSFileProviderErrorDomain)
        XCTAssertEqual(err.code, NSFileProviderError.Code.cannotSynchronize.rawValue)
    }
}
