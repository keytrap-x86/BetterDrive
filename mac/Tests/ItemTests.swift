import FileProvider
import UniformTypeIdentifiers
import XCTest

final class ItemTests: XCTestCase {
    func testInitRejectsMalformedJSON() {
        XCTAssertNil(Item(json: "not a dict", rootID: "root-1"))
        XCTAssertNil(Item(json: ["name": "missing-id.txt"], rootID: "root-1"))
        XCTAssertNil(Item(json: ["id": "item-1"], rootID: "root-1"))
    }

    func testRootItemMapsToRootContainerAndUsesBetterDriveFilename() {
        let json: [String: Any] = [
            "id": "root-1",
            "name": "root",
            "folder": true,
            "version": "etag-root",
            "canWrite": true,
            "canAdd": true,
            "canDelete": false,
        ]
        let item = try? XCTUnwrap(Item(json: json, rootID: "root-1"))
        XCTAssertNotNil(item)
        XCTAssertEqual(item?.itemIdentifier, .rootContainer)
        XCTAssertEqual(item?.parentItemIdentifier, .rootContainer)
        XCTAssertEqual(item?.filename, "BetterDrive")
        XCTAssertEqual(item?.isFolder, true)
        XCTAssertNil(item?.documentSize)
        XCTAssertEqual(item?.contentType, .folder)
        XCTAssertEqual(item?.userInfo?["isItem"] as? Bool, false)
        XCTAssertEqual(item?.userInfo?["isFile"] as? Bool, false)
    }

    func testFileItemParsesMetadataDatesContentTypeAndVersions() throws {
        let json: [String: Any] = [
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
            "shared": true,
        ]
        let item = try XCTUnwrap(Item(json: json, rootID: "root-1"))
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

        let plainDateJSON: [String: Any] = [
            "id": "file-43",
            "parent": "folder-7",
            "name": "notes.unknownext",
            "modified": "2026-05-10T14:30:00Z",
        ]
        let plainItem = try XCTUnwrap(Item(json: plainDateJSON, rootID: "root-1"))
        XCTAssertEqual(plainItem.parentItemIdentifier, NSFileProviderItemIdentifier("folder-7"))
        XCTAssertNotNil(plainItem.contentModificationDate)
        XCTAssertEqual(plainItem.contentType, .data)
    }

    func testCapabilitiesReflectGranularSharePointPermissions() throws {
        // Read-only file.
        let roFile = try XCTUnwrap(Item(json: [
            "id": "f-ro",
            "name": "Policy.docx",
            "folder": false,
            "canWrite": false,
            "canDelete": false,
        ], rootID: "root"))
        XCTAssertEqual(roFile.capabilities, [.allowsReading])

        // Contribute-without-delete file: writable & renamable, not deletable or reparentable.
        let contribFile = try XCTUnwrap(Item(json: [
            "id": "f-contrib",
            "name": "Draft.docx",
            "folder": false,
            "canWrite": true,
            "canDelete": false,
        ], rootID: "root"))
        XCTAssertTrue(contribFile.capabilities.contains(.allowsReading))
        XCTAssertTrue(contribFile.capabilities.contains(.allowsWriting))
        XCTAssertTrue(contribFile.capabilities.contains(.allowsRenaming))
        XCTAssertFalse(contribFile.capabilities.contains(.allowsDeleting))
        XCTAssertFalse(contribFile.capabilities.contains(.allowsReparenting))

        // Full-access folder: enumerating, renaming, reparenting, deleting, adding sub-items (no .allowsWriting on folders).
        let rwFolder = try XCTUnwrap(Item(json: [
            "id": "d-rw",
            "name": "Projects",
            "folder": true,
            "canWrite": true,
            "canAdd": true,
            "canDelete": true,
        ], rootID: "root"))
        XCTAssertTrue(rwFolder.capabilities.contains(.allowsReading))
        XCTAssertTrue(rwFolder.capabilities.contains(.allowsContentEnumerating))
        XCTAssertTrue(rwFolder.capabilities.contains(.allowsRenaming))
        XCTAssertTrue(rwFolder.capabilities.contains(.allowsReparenting))
        XCTAssertTrue(rwFolder.capabilities.contains(.allowsDeleting))
        XCTAssertTrue(rwFolder.capabilities.contains(.allowsAddingSubItems))
        XCTAssertFalse(rwFolder.capabilities.contains(.allowsWriting))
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
