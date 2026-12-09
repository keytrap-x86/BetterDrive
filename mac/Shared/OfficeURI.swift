import Foundation

/// Shared helpers for Microsoft Office URI scheme handoff (`ms-word:`, `ms-excel:`, `ms-powerpoint:`).
/// Mirrors `office_uri_scheme` and `build_office_open_uri` in `crates/bd-ffi/src/office_integration/core.rs`.
enum OfficeURI {
    private static let wordExtensions: Set<String> = ["docx", "docm", "dotx", "dotm"]
    private static let excelExtensions: Set<String> = ["xlsx", "xlsm", "xlsb", "xltx", "xltm"]
    private static let powerPointExtensions: Set<String> = ["pptx", "pptm", "ppsx", "ppsm", "potx", "potm"]

    /// Returns `true` for temporary lock/autosave files created by Microsoft Office.
    static func isOfficeTempFile(_ name: String) -> Bool {
        let lower = name.lowercased()
        return lower.hasPrefix("~$")
            || lower.hasPrefix(".~")
            || lower.hasSuffix(".tmp")
            || lower.hasPrefix("~wrl")
    }

    /// Returns the Microsoft Office URI scheme (`ms-word`, `ms-excel`, `ms-powerpoint`)
    /// for a supported OOXML filename, or `nil` for non-Office or temporary files.
    static func scheme(forFilename name: String) -> String? {
        guard !name.isEmpty, !isOfficeTempFile(name) else { return nil }
        let ext = (name as NSString).pathExtension.lowercased()
        if wordExtensions.contains(ext) {
            return "ms-word"
        }
        if excelExtensions.contains(ext) {
            return "ms-excel"
        }
        if powerPointExtensions.contains(ext) {
            return "ms-powerpoint"
        }
        return nil
    }

    /// Builds an Office URI (`ms-word:ofe|u|https://...`) for opening a synced document
    /// with native AutoSave & Co-Authoring. Strictly requires an `https://` remote URL.
    static func buildOpenURI(remoteURL: String, filename: String) -> String? {
        guard let scheme = scheme(forFilename: filename) else { return nil }
        guard remoteURL.hasPrefix("https://") else { return nil }
        let encoded = percentEncodeURLPath(remoteURL)
        return "\(scheme):ofe|u|\(encoded)"
    }

    /// Validates that a pre-built Office URI uses one of the allowed Office schemes
    /// targeting an `https://` remote URL.
    static func isValidOfficeURI(_ uri: String) -> Bool {
        let allowedPrefixes = [
            "ms-word:ofe|u|https://",
            "ms-excel:ofe|u|https://",
            "ms-powerpoint:ofe|u|https://",
            "ms-word:ofv|u|https://",
            "ms-excel:ofv|u|https://",
            "ms-powerpoint:ofv|u|https://",
        ]
        return allowedPrefixes.contains { uri.hasPrefix($0) }
    }

    /// Constructs a `URL` for an Office URI, handling both macOS 14+ and macOS 13
    /// (where strict RFC 3986 parsing rejects unencoded `|` characters).
    static func url(from uri: String) -> URL? {
        guard isValidOfficeURI(uri) else { return nil }
        return URL(string: uri) ?? URL(string: uri.replacingOccurrences(of: "|", with: "%7C"))
    }

    /// Percent-encodes path segments without double-encoding existing `%XX` escapes,
    /// matching `percent_encode_url_path` in `crates/bd-ffi/src/office_integration/core.rs`.
    private static func percentEncodeURLPath(_ url: String) -> String {
        guard let schemeRange = url.range(of: "://") else { return url }
        let afterScheme = url[schemeRange.upperBound...]
        guard let slashIdx = afterScheme.firstIndex(of: "/") else { return url }
        let origin = String(url[..<slashIdx])
        let remainder = String(url[slashIdx...])

        let pathPart: String
        let queryPart: String
        if let qIdx = remainder.firstIndex(of: "?") {
            pathPart = String(remainder[..<qIdx])
            queryPart = String(remainder[qIdx...])
        } else {
            pathPart = remainder
            queryPart = ""
        }

        var out = origin
        for rawSeg in pathPart.split(separator: "/", omittingEmptySubsequences: false) {
            if !out.hasSuffix("/") {
                out.append("/")
            }
            if rawSeg.isEmpty { continue }
            let segStr = String(rawSeg)
            let decoded = segStr.removingPercentEncoding ?? segStr
            for byte in decoded.utf8 {
                if isUnreserved(byte) {
                    out.append(Character(UnicodeScalar(byte)))
                } else {
                    out.append(String(format: "%%%02X", byte))
                }
            }
        }
        out.append(queryPart)
        return out
    }

    private static func isUnreserved(_ b: UInt8) -> Bool {
        (b >= 0x41 && b <= 0x5A)      // A-Z
            || (b >= 0x61 && b <= 0x7A) // a-z
            || (b >= 0x30 && b <= 0x39) // 0-9
            || b == 0x2D                // -
            || b == 0x5F                // _
            || b == 0x2E                // .
            || b == 0x7E                // ~
    }
}
