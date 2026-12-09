import FileProvider
import XCTest

final class EngineTests: XCTestCase {
    func testEngineErrorExposesCodeAndLocalizedDescription() {
        let err = EngineError(code: "not_found", message: "item does not exist")
        XCTAssertEqual(err.code, "not_found")
        XCTAssertEqual(err.message, "item does not exist")
        XCTAssertEqual(err.errorDescription, "item does not exist")
        XCTAssertEqual(err.localizedDescription, "item does not exist")
    }

    func testDomainDirectoryRoutesPrimaryAndSecondaryDomains() {
        let root = URL(fileURLWithPath: "/tmp/BetterDrive", isDirectory: true)

        // Primary domain maps directly to the root directory.
        XCTAssertEqual(
            Engine.domainDirectory(root: root, domainIdentifier: "onedrive").path,
            "/tmp/BetterDrive"
        )

        // Additional accounts (`onedrive-<N>` with N > 1) map to `accounts/<N>`.
        XCTAssertEqual(
            Engine.domainDirectory(root: root, domainIdentifier: "onedrive-2").path,
            "/tmp/BetterDrive/accounts/2"
        )
        XCTAssertEqual(
            Engine.domainDirectory(root: root, domainIdentifier: "onedrive-12").path,
            "/tmp/BetterDrive/accounts/12"
        )

        // Invalid or legacy indices (<= 1, non-numeric, unknown prefix) fall back to root.
        for fallback in ["onedrive-1", "onedrive-0", "onedrive--3", "onedrive-abc", "other"] {
            XCTAssertEqual(
                Engine.domainDirectory(root: root, domainIdentifier: fallback).path,
                "/tmp/BetterDrive",
                "expected fallback to root for \(fallback)"
            )
        }
    }

    func testDataDirectoryThrowsNoGroupWithoutAppGroupInfoPlistKey() {
        // In the standalone unit test bundle, BDAppGroup is not configured in Info.plist.
        XCTAssertThrowsError(try Engine.dataDirectory()) { error in
            guard let engineErr = error as? EngineError else {
                XCTFail("expected EngineError, got \(error)")
                return
            }
            XCTAssertEqual(engineErr.code, "no_group")
        }
    }
}
