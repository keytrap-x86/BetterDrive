import FileProvider
import Foundation
import UniformTypeIdentifiers
import XCTest

final class FileProviderTests: XCTestCase {
    // MARK: - Item

    func testRootItemUsesRootContainerAndDisplayName() throws {
        let json: [String: Any] = [
            "id": "root-123",
            "name": "root",
            "folder": true,
            "version": "etag-root",
            "canWrite": false,
            "canAdd": true,
            "canDelete": false,
        ]
        let item = try XCTUnwrap(Item(json: json, rootID: "root-123"))
        XCTAssertEqual(item.itemIdentifier, .rootContainer)
        XCTAssertEqual(item.parentItemIdentifier, .rootContainer)
        XCTAssertEqual(item.filename, "BetterDrive")
        XCTAssertTrue(item.isFolder)
        XCTAssertNil(item.documentSize)
        XCTAssertEqual(item.contentType, .folder)
        XCTAssertEqual(item.userInfo?["isItem"] as? Bool, false)
        XCTAssertEqual(item.userInfo?["isFile"] as? Bool, false)
        XCTAssertTrue(item.capabilities.contains(.allowsReading))
        XCTAssertTrue(item.capabilities.contains(.allowsContentEnumerating))
        XCTAssertTrue(item.capabilities.contains(.allowsAddingSubItems))
        XCTAssertFalse(item.capabilities.contains(.allowsDeleting))
        XCTAssertFalse(item.capabilities.contains(.allowsTrashing))
    }

    func testFileItemParsesMetadataCapabilitiesAndVersion() throws {
        let json: [String: Any] = [
            "id": "file-42",
            "name": "report.pdf",
            "parent": "root-123",
            "folder": false,
            "size": 4096,
            "modified": "2025-05-01T12:34:56.789Z",
            "version": "etag-v1",
            "contentVersion": "ctag-v1",
            "canWrite": true,
            "canAdd": false,
            "canDelete": true,
            "shared": true,
        ]
        let item = try XCTUnwrap(Item(json: json, rootID: "root-123"))
        XCTAssertEqual(item.itemIdentifier, NSFileProviderItemIdentifier("file-42"))
        XCTAssertEqual(item.parentItemIdentifier, .rootContainer)
        XCTAssertEqual(item.filename, "report.pdf")
        XCTAssertFalse(item.isFolder)
        XCTAssertEqual(item.documentSize, NSNumber(value: 4096))
        XCTAssertNotNil(item.contentModificationDate)
        XCTAssertEqual(item.contentType, .pdf)
        XCTAssertEqual(item.userInfo?["isItem"] as? Bool, true)
        XCTAssertEqual(item.userInfo?["isFile"] as? Bool, true)

        XCTAssertTrue(item.capabilities.contains(.allowsReading))
        XCTAssertTrue(item.capabilities.contains(.allowsWriting))
        XCTAssertTrue(item.capabilities.contains(.allowsRenaming))
        XCTAssertTrue(item.capabilities.contains(.allowsDeleting))
        XCTAssertTrue(item.capabilities.contains(.allowsReparenting))
        XCTAssertFalse(item.capabilities.contains(.allowsTrashing))
        XCTAssertFalse(item.capabilities.contains(.allowsContentEnumerating))

        XCTAssertEqual(Item.engineVersion(of: item.itemVersion), "etag-v1")
        XCTAssertEqual(String(data: item.itemVersion.contentVersion, encoding: .utf8), "ctag-v1")
    }

    func testContributeWithoutDeleteOmitsDeleteAndReparent() throws {
        let json: [String: Any] = [
            "id": "file-99",
            "name": "notes.txt",
            "parent": "folder-7",
            "folder": false,
            "modified": "2025-05-01T12:34:56Z",
            "version": "etag-plain",
            "canWrite": true,
            "canDelete": false,
        ]
        let item = try XCTUnwrap(Item(json: json, rootID: "root-123"))
        XCTAssertEqual(item.parentItemIdentifier, NSFileProviderItemIdentifier("folder-7"))
        XCTAssertNotNil(item.contentModificationDate)
        XCTAssertTrue(item.capabilities.contains(.allowsWriting))
        XCTAssertTrue(item.capabilities.contains(.allowsRenaming))
        XCTAssertFalse(item.capabilities.contains(.allowsDeleting))
        XCTAssertFalse(item.capabilities.contains(.allowsReparenting))
    }

    func testInvalidItemJsonReturnsNil() {
        XCTAssertNil(Item(json: "not-a-dict", rootID: "root-123"))
        XCTAssertNil(Item(json: ["id": "missing-name"], rootID: "root-123"))
        XCTAssertNil(Item(json: ["name": "missing-id"], rootID: "root-123"))
    }

    func testEngineVersionReturnsNilWithoutMarker() {
        let raw = NSFileProviderItemVersion(
            contentVersion: Data("c1".utf8),
            metadataVersion: Data("plain-etag".utf8)
        )
        XCTAssertNil(Item.engineVersion(of: raw))
    }

    // MARK: - Enumerator

    func testAnchorRoundTripAndRootMismatch() {
        let anchor = Enumerator.anchor(for: 12345, rootID: "drive-A")
        XCTAssertEqual(Enumerator.number(from: anchor, expectedRoot: "drive-A"), 12345)
        XCTAssertNil(Enumerator.number(from: anchor, expectedRoot: "drive-B"))

        let malformed = NSFileProviderSyncAnchor(Data("legacy:123".utf8))
        XCTAssertNil(Enumerator.number(from: malformed, expectedRoot: "drive-A"))
    }

    func testPageCursorRoundTripAndSystemPage() {
        let page = Enumerator.page(for: 500)
        XCTAssertEqual(Enumerator.cursor(from: page), 500)
        XCTAssertNil(Enumerator.cursor(from: NSFileProviderPage.initialPageSortedByName as NSFileProviderPage))
        XCTAssertNil(Enumerator.cursor(from: NSFileProviderPage.initialPageSortedByDate as NSFileProviderPage))
    }

    func testProviderErrorMapping() {
        let notFound = Enumerator.providerError(EngineError(code: "not_found", message: "missing")) as NSError
        XCTAssertEqual(notFound.domain, NSFileProviderErrorDomain)
        XCTAssertEqual(notFound.code, NSFileProviderError.Code.noSuchItem.rawValue)

        let unauth = Enumerator.providerError(EngineError(code: "not_signed_in", message: "sign in")) as NSError
        XCTAssertEqual(unauth.domain, NSFileProviderErrorDomain)
        XCTAssertEqual(unauth.code, NSFileProviderError.Code.notAuthenticated.rawValue)

        let unreachable = Enumerator.providerError(EngineError(code: "sync_pending", message: "syncing")) as NSError
        XCTAssertEqual(unreachable.domain, NSFileProviderErrorDomain)
        XCTAssertEqual(unreachable.code, NSFileProviderError.Code.serverUnreachable.rawValue)

        let collision = Enumerator.providerError(EngineError(code: "name_taken", message: "exists")) as NSError
        XCTAssertEqual(collision.domain, NSFileProviderErrorDomain)
        XCTAssertEqual(collision.code, NSFileProviderError.Code.filenameCollision.rawValue)

        let denied = Enumerator.providerError(EngineError(code: "access_denied", message: "denied")) as NSError
        XCTAssertEqual(denied.domain, NSCocoaErrorDomain)
        XCTAssertEqual(denied.code, NSFileWriteNoPermissionError)

        let readOnly = Enumerator.providerError(EngineError(code: "read_only", message: "ro")) as NSError
        XCTAssertEqual(readOnly.domain, NSFileProviderErrorDomain)
        XCTAssertEqual(readOnly.code, NSFileProviderError.Code.cannotSynchronize.rawValue)
    }

    func testEmptyEnumeratorReturnsAnchor() {
        let enumerator = EmptyEnumerator()
        let exp = expectation(description: "anchor")
        enumerator.currentSyncAnchor { anchor in
            XCTAssertNotNil(anchor)
            exp.fulfill()
        }
        wait(for: [exp], timeout: 2.0)
    }

    // MARK: - Engine FFI

    func testEngineOpensFreshDirectoryAndReportsSignedOutStatus() throws {
        let tempDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("betterdrive-tests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tempDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tempDir) }

        let engine = try Engine(dataDirectory: tempDir)
        let status = try XCTUnwrap(try engine.call("status") as? [String: Any])
        XCTAssertEqual(status["signedIn"] as? Bool, false)

        XCTAssertThrowsError(try engine.call("nonexistent_op")) { error in
            XCTAssertTrue(error is EngineError)
        }
    }
}
