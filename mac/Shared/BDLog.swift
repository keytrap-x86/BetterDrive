import Foundation
import os.log

/// Unified structured diagnostic logger forwarding Swift events into BetterDrive's
/// Rust rotating `.jsonl` and human-readable `.log` files via `bd_log_init` / `bd_log_event`.
///
/// Safe to call from any thread. Never writes to `stdout` (which is reserved for `\u{1E}BDIPC:`
/// framing between the parent host and the `--ui-window` child).
enum BDLog {
    private static let lock = NSLock()
    private static var initialized = false
    private static var opSequence: UInt64 = 0
    private static let osLogger = Logger(subsystem: "betterdrive", category: "bdlog")

    static func initialize(sharedDataDir: String, processRole: String) {
        lock.lock()
        let already = initialized
        if !already {
            initialized = true
        }
        lock.unlock()
        guard !already else { return }
        sharedDataDir.withCString { dirPtr in
            processRole.withCString { rolePtr in
                bd_log_init(dirPtr, rolePtr)
            }
        }
    }

    static func nextOpId(_ prefix: String) -> String {
        lock.lock()
        opSequence &+= 1
        let seq = opSequence
        lock.unlock()
        return "\(prefix)-\(ProcessInfo.processInfo.processIdentifier)-\(seq)"
    }

    static func trace(
        target: String,
        domainId: String? = nil,
        opId: String? = nil,
        _ message: String,
        fields: [String: Any] = [:]
    ) {
        emit(level: 0, target: target, domainId: domainId, opId: opId, message: message, fields: fields)
    }

    static func debug(
        target: String,
        domainId: String? = nil,
        opId: String? = nil,
        _ message: String,
        fields: [String: Any] = [:]
    ) {
        emit(level: 1, target: target, domainId: domainId, opId: opId, message: message, fields: fields)
    }

    static func info(
        target: String,
        domainId: String? = nil,
        opId: String? = nil,
        _ message: String,
        fields: [String: Any] = [:]
    ) {
        emit(level: 2, target: target, domainId: domainId, opId: opId, message: message, fields: fields)
    }

    static func warn(
        target: String,
        domainId: String? = nil,
        opId: String? = nil,
        _ message: String,
        fields: [String: Any] = [:]
    ) {
        emit(level: 3, target: target, domainId: domainId, opId: opId, message: message, fields: fields)
    }

    static func error(
        target: String,
        domainId: String? = nil,
        opId: String? = nil,
        _ message: String,
        fields: [String: Any] = [:]
    ) {
        emit(level: 4, target: target, domainId: domainId, opId: opId, message: message, fields: fields)
    }

    private static func emit(
        level: UInt8,
        target: String,
        domainId: String?,
        opId: String?,
        message: String,
        fields: [String: Any]
    ) {
        if level >= 4 {
            osLogger.error("[\(target, privacy: .public)] \(message, privacy: .public)")
        }

        let fieldsJSON: String?
        if !fields.isEmpty,
           JSONSerialization.isValidJSONObject(fields),
           let data = try? JSONSerialization.data(withJSONObject: fields, options: []),
           let text = String(data: data, encoding: .utf8) {
            fieldsJSON = text
        } else {
            fieldsJSON = nil
        }

        withOptionalCString(domainId) { domainPtr in
            withOptionalCString(opId) { opPtr in
                withOptionalCString(fieldsJSON) { fieldsPtr in
                    target.withCString { targetPtr in
                        message.withCString { msgPtr in
                            bd_log_event(level, targetPtr, domainPtr, opPtr, msgPtr, fieldsPtr)
                        }
                    }
                }
            }
        }
    }

    private static func withOptionalCString<R>(_ value: String?, _ body: (UnsafePointer<CChar>?) -> R) -> R {
        if let value {
            return value.withCString { body($0) }
        }
        return body(nil)
    }
}
