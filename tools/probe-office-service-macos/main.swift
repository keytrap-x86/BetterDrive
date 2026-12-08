import CryptoKit
import Foundation

// Official Microsoft Office macOS XPC co-authoring service protocol.
// Header reference: Microsoft Learn — Metadata and sync client integration (macOS).
private let officeCoauthoringServiceName = NSFileProviderServiceName("com.microsoft.office.CoauthoringService.v1")

@objc(OfficeCoauthoringService)
private protocol OfficeCoauthoringService {
    @objc(retrievePropertiesAtItem:reply:)
    func retrieveProperties(atItem localPath: URL, reply: @escaping (NSDictionary?) -> Void)
}

private func hexString(_ data: Data) -> String {
    data.map { String(format: "%02x", $0) }.joined()
}

/// Computes OneDrive's 160-bit QuickXorHash (raw 20 bytes) to compare with service hashes.
private func quickXorHash(of url: URL) -> Data? {
    guard let handle = try? FileHandle(forReadingFrom: url) else { return nil }
    defer { try? handle.close() }

    let widthBits = 160
    let shift = 11
    var lanes = [UInt8](repeating: 0, count: widthBits)
    var offset = 0
    var totalLen: UInt64 = 0

    while true {
        let chunk = (try? handle.read(upToCount: 64 * 1024)) ?? Data()
        if chunk.isEmpty { break }
        totalLen &+= UInt64(chunk.count)
        for byte in chunk {
            lanes[offset] ^= byte
            offset += 1
            if offset == widthBits { offset = 0 }
        }
    }

    var reg = [UInt8](repeating: 0, count: 20)
    var pos = 0
    for b in lanes {
        if b != 0 {
            let idx = pos / 8
            let off = pos % 8
            reg[idx] ^= b << off
            if off != 0 {
                reg[(idx + 1) % 20] ^= b >> (8 - off)
            }
        }
        pos = (pos + shift) % widthBits
    }
    var leLen = totalLen.littleEndian
    withUnsafeBytes(of: &leLen) { lenBytes in
        for i in 0..<8 {
            reg[12 + i] ^= lenBytes[i]
        }
    }
    return Data(reg)
}

private struct LocalHashes {
    let sha512: Data
    let sha256: Data
    let sha1: Data
    let quickXor: Data?
}

private func computeLocalHashes(for url: URL) -> LocalHashes? {
    guard let handle = try? FileHandle(forReadingFrom: url) else { return nil }
    defer { try? handle.close() }

    var sha512 = SHA512()
    var sha256 = SHA256()
    var sha1 = Insecure.SHA1()

    while true {
        let chunk = (try? handle.read(upToCount: 64 * 1024)) ?? Data()
        if chunk.isEmpty { break }
        sha512.update(data: chunk)
        sha256.update(data: chunk)
        sha1.update(data: chunk)
    }

    return LocalHashes(
        sha512: Data(sha512.finalize()),
        sha256: Data(sha256.finalize()),
        sha1: Data(sha1.finalize()),
        quickXor: quickXorHash(of: url)
    )
}

private func identifyHashMatch(_ data: Data, local: LocalHashes?) -> String? {
    guard let local else { return nil }
    let candidates: [(String, Data)] = [
        ("SHA512", local.sha512),
        ("SHA256", local.sha256),
        ("SHA1", local.sha1),
    ] + (local.quickXor.map { [("QuickXorHash", $0)] } ?? [])

    for (name, digest) in candidates {
        if data == digest {
            return "MATCHES local \(name) (raw \(digest.count) bytes)"
        }
        if let utf8 = String(data: data, encoding: .utf8) {
            if utf8 == digest.base64EncodedString() {
                return "MATCHES local \(name) (UTF-8 base64)"
            }
            if utf8.lowercased() == hexString(digest) {
                return "MATCHES local \(name) (UTF-8 hex)"
            }
        }
    }
    return nil
}

private func formatValue(_ key: String, _ raw: Any, localHashes: LocalHashes?) -> String {
    let objcClass = NSStringFromClass(type(of: raw as AnyObject))
    if let data = raw as? Data {
        var parts: [String] = [
            "Data (objc=\(objcClass), len=\(data.count))",
            "hex=\(hexString(data))",
            "b64=\(data.base64EncodedString())",
        ]
        if data.count == 1 {
            parts.append("u8=\(data[0])")
        } else if data.count == 4 {
            let le = data.withUnsafeBytes { $0.loadUnaligned(as: UInt32.self).littleEndian }
            let be = data.withUnsafeBytes { $0.loadUnaligned(as: UInt32.self).bigEndian }
            parts.append("u32_le=0x\(String(le, radix: 16)) u32_be=0x\(String(be, radix: 16))")
        }
        if let text = String(data: data, encoding: .utf8),
           !text.isEmpty,
           text.unicodeScalars.allSatisfy({ $0.value >= 0x20 && $0.value < 0x7F }) {
            parts.append("ascii=\"\(text)\"")
        }
        if key.lowercased().contains("hash"), let match = identifyHashMatch(data, local: localHashes) {
            parts.append("[\(match)]")
        }
        return parts.joined(separator: " | ")
    }
    if let str = raw as? String {
        return "String (objc=\(objcClass), len=\(str.count)) = \"\(str)\""
    }
    if let num = raw as? NSNumber {
        let encoding = String(cString: num.objCType)
        return "NSNumber (objc=\(objcClass), objCType=\(encoding)) = \(num)"
    }
    return "\(objcClass) = \(raw)"
}

private func probeFile(at rawPath: String) -> Int32 {
    let expanded = (rawPath as NSString).expandingTildeInPath
    let url = URL(fileURLWithPath: expanded).standardizedFileURL

    print("================================================================================")
    print("Target path : \(url.path)")
    print("Exists      : \(FileManager.default.fileExists(atPath: url.path))")
    print("CloudStorage: \(url.path.contains("/Library/CloudStorage/"))")

    // 1. NSURLIsUbiquitousItemKey & related resource values.
    let keys: Set<URLResourceKey> = [
        .isUbiquitousItemKey,
        .ubiquitousItemDownloadingStatusKey,
        .ubiquitousItemIsUploadedKey,
        .ubiquitousItemIsUploadingKey,
        .ubiquitousItemContainerDisplayNameKey,
        .fileSizeKey,
        .contentModificationDateKey,
    ]
    do {
        let values = try url.resourceValues(forKeys: keys)
        print("NSURLIsUbiquitousItemKey            : \(values.isUbiquitousItem.map(String.init) ?? "nil")")
        print("ubiquitousItemDownloadingStatusKey  : \(values.ubiquitousItemDownloadingStatus?.rawValue ?? "nil")")
        print("ubiquitousItemIsUploadedKey         : \(values.ubiquitousItemIsUploaded.map(String.init) ?? "nil")")
        print("ubiquitousItemIsUploadingKey        : \(values.ubiquitousItemIsUploading.map(String.init) ?? "nil")")
        print("ubiquitousItemContainerDisplayName  : \(values.ubiquitousItemContainerDisplayName ?? "nil")")
        print("fileSizeKey                         : \(values.fileSize.map(String.init) ?? "nil")")
    } catch {
        print("ERROR reading resourceValues: \(error)")
    }

    // Compute local digests for comparison (note: opens the file, hydrating it if cloud-only).
    let localHashes = computeLocalHashes(for: url)
    if let lh = localHashes {
        print("Local digests:")
        print("  SHA512       (\(lh.sha512.count) B): \(hexString(lh.sha512))")
        print("  SHA256       (\(lh.sha256.count) B): \(hexString(lh.sha256))")
        print("  SHA1         (\(lh.sha1.count) B): \(hexString(lh.sha1))")
        if let qx = lh.quickXor {
            print("  QuickXorHash (\(qx.count) B): \(hexString(qx))  (b64=\(qx.base64EncodedString()))")
        }
    }

    // 2. Enumerate File Provider services for this file.
    let servicesSem = DispatchSemaphore(value: 0)
    var discoveredServices: [NSFileProviderServiceName: NSFileProviderService]?
    var servicesError: Error?

    FileManager.default.getFileProviderServicesForItem(at: url) { services, error in
        discoveredServices = services
        servicesError = error
        servicesSem.signal()
    }

    if servicesSem.wait(timeout: .now() + 15) == .timedOut {
        print("ERROR: getFileProviderServicesForItem timed out after 15s")
        return 2
    }
    if let servicesError {
        print("ERROR: getFileProviderServicesForItem failed: \(servicesError)")
        return 1
    }
    guard let services = discoveredServices, !services.isEmpty else {
        print("File Provider services: (none)")
        return 1
    }

    let sortedNames = services.keys.map(\.rawValue).sorted()
    print("File Provider services (\(sortedNames.count)):")
    for name in sortedNames {
        print("  - \(name)")
    }

    // 3. Connect to com.microsoft.office.CoauthoringService.v1 and call retrievePropertiesAtItem:reply:.
    guard let service = services[officeCoauthoringServiceName] else {
        print("Service '\(officeCoauthoringServiceName.rawValue)' NOT exposed for this item.")
        return 1
    }

    print("\nConnecting to \(officeCoauthoringServiceName.rawValue)...")
    let connSem = DispatchSemaphore(value: 0)
    var xpcConnection: NSXPCConnection?
    var connError: Error?

    service.getFileProviderConnection { connection, error in
        xpcConnection = connection
        connError = error
        connSem.signal()
    }

    if connSem.wait(timeout: .now() + 15) == .timedOut {
        print("ERROR: getFileProviderConnection timed out after 15s")
        return 2
    }
    if let connError {
        print("ERROR: getFileProviderConnection failed: \(connError)")
        return 1
    }
    guard let connection = xpcConnection else {
        print("ERROR: getFileProviderConnection returned nil connection without error")
        return 1
    }

    let interface = NSXPCInterface(with: OfficeCoauthoringService.self)
    if let allowedClasses = NSSet(array: [
        NSDictionary.self,
        NSString.self,
        NSData.self,
        NSNumber.self,
        NSArray.self,
        NSURL.self,
        NSDate.self,
        NSNull.self,
    ]) as? Set<AnyHashable> {
        interface.setClasses(
            allowedClasses,
            for: #selector(OfficeCoauthoringService.retrieveProperties(atItem:reply:)),
            argumentIndex: 0,
            ofReply: true
        )
    }
    connection.remoteObjectInterface = interface

    let replySem = DispatchSemaphore(value: 0)
    var replyDict: NSDictionary?
    var proxyError: Error?
    var finished = false
    let finishLock = NSLock()

    func finishOnce(_ body: () -> Void) {
        finishLock.lock()
        defer { finishLock.unlock() }
        guard !finished else { return }
        finished = true
        body()
        replySem.signal()
    }

    connection.interruptionHandler = {
        finishOnce {
            proxyError = NSError(domain: "probe", code: -1, userInfo: [NSLocalizedDescriptionKey: "XPC connection interrupted"])
        }
    }
    connection.invalidationHandler = {
        finishOnce {
            proxyError = NSError(domain: "probe", code: -2, userInfo: [NSLocalizedDescriptionKey: "XPC connection invalidated"])
        }
    }

    connection.resume()
    defer { connection.invalidate() }

    let proxy = connection.remoteObjectProxyWithErrorHandler { error in
        finishOnce {
            proxyError = error
        }
    }

    guard let officeService = proxy as? OfficeCoauthoringService else {
        print("ERROR: remoteObjectProxy does not conform to OfficeCoauthoringService")
        return 1
    }

    let startedAt = Date()
    officeService.retrieveProperties(atItem: url) { result in
        finishOnce {
            replyDict = result
        }
    }

    if replySem.wait(timeout: .now() + 15) == .timedOut {
        print("ERROR: retrievePropertiesAtItem:reply: timed out after 15s")
        return 2
    }

    let elapsedMs = Int(Date().timeIntervalSince(startedAt) * 1000)
    if let proxyError {
        print("ERROR calling retrievePropertiesAtItem:reply: (\(elapsedMs) ms): \(proxyError)")
        return 1
    }

    guard let dict = replyDict else {
        print("Reply (\(elapsedMs) ms): nil")
        return 0
    }

    print("Reply (\(elapsedMs) ms) — \(dict.count) properties:")
    let keysSorted = dict.allKeys.map { String(describing: $0) }.sorted()
    for key in keysSorted {
        if let val = dict.object(forKey: key) {
            print("  \(key): \(formatValue(key, val, localHashes: localHashes))")
        }
    }
    return 0
}

let args = Array(CommandLine.arguments.dropFirst())
if args.isEmpty || args.contains("-h") || args.contains("--help") {
    let exe = (CommandLine.arguments.first as NSString?)?.lastPathComponent ?? "probe-office-service-macos"
    fputs("""
    Usage: \(exe) <path-to-file> [<path-to-file> ...]

    Probes macOS File Provider & Microsoft Office XPC co-authoring metadata
    (com.microsoft.office.CoauthoringService.v1) for one or more files.

    Example:
      \(exe) ~/Library/CloudStorage/OneDrive-Personal/Test.docx
      \(exe) ~/Library/CloudStorage/OneDrive-Contoso/Test.docx
    \n
    """, stderr)
    exit(args.isEmpty ? 64 : 0)
}

var exitCode: Int32 = 0
for path in args {
    let rc = probeFile(at: path)
    if rc != 0 {
        exitCode = rc
    }
}
exit(exitCode)
