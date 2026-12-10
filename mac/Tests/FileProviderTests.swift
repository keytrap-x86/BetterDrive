import FileProvider
import Foundation
import XCTest

final class FileProviderTests: XCTestCase {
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
        XCTAssertEqual(collision.code, NSFileProviderError.Code.cannotSynchronize.rawValue)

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
        let status = try engine.status()
        XCTAssertFalse(status.signedIn)
        XCTAssertFalse(status.ready)

        XCTAssertThrowsError(try engine.anchor()) { error in
            guard let engineError = error as? EngineError else {
                return XCTFail("Expected EngineError, got \(error)")
            }
            XCTAssertEqual(engineError.code, "not_signed_in")
        }

        XCTAssertThrowsError(try engine.root()) { error in
            guard let engineError = error as? EngineError else {
                return XCTFail("Expected EngineError, got \(error)")
            }
            XCTAssertEqual(engineError.code, "not_signed_in")
        }
    }
}
