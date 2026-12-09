// C bridge between the BetterDrive engine (Rust) and system integrations
// (File Provider extension in Swift, Cloud Files on Windows).
//
// A single call function: request and response are UTF-8 JSON.
// Request : {"op": "...", ...parameters}
// Response: {"ok": <result>}  or  {"error": "<message>", "code": "<code>"}
//
// Thread safety: `bd_call` may be called concurrently on the same handle from
// multiple threads. `bd_close` must only be called once all concurrent
// `bd_call` calls on that handle have returned.
#ifndef BETTERDRIVE_H
#define BETTERDRIVE_H

#ifdef __cplusplus
extern "C" {
#endif

typedef struct BdHandle BdHandle;

// Opens the state database and the token stored in `data_dir`. Returns NULL on
// failure; `bd_last_error` then gives the reason.
BdHandle *bd_open(const char *data_dir);
void bd_close(BdHandle *handle);

// Runs an operation. The returned string must be released with `bd_string_free`.
// May block (network): do not call from the main thread.
char *bd_call(BdHandle *handle, const char *request_json);
void bd_string_free(char *s);

// Reason of the last `bd_open` failure on this thread (empty string if none).
// Always returns a heap-allocated string that must be released with `bd_string_free`.
char *bd_last_error(void);

#ifdef __APPLE__
#include <stdbool.h>

// Zero-network Office co-authoring metadata lookup for the macOS File Provider
// XPC service (`com.microsoft.office.CoauthoringService.v1`).
// Returns JSON (`{"ok": {...}}` or `{"ok": null}` or `{"error": ..., "code": ...}`)
// that must be released with `bd_string_free`.
char *bd_office_props_for_path(
    BdHandle *handle,
    const char *mount_point,
    const char *local_path,
    const char *item_id
);

// Zero-network offline Office URI resolver for macOS Finder "Open with AutoSave".
// Checks dirty local edits and 0-byte safety rules before returning either:
//   {"ok": {"action": "open_cloud_uri", "uri": "ms-word:ofe|u|https://..."}}
//   {"ok": {"action": "open_local", "reason": "..."}}
//   {"error": "...", "code": "..."}
// Returned string must be released with `bd_string_free`.
char *bd_office_open_uri(
    BdHandle *handle,
    const char *mount_point,
    const char *local_path,
    const char *item_id,
    bool is_dehydrated
);

// Pure zero-network helper that builds a percent-encoded Office URI
// (`ms-word:` / `ms-excel:` / `ms-powerpoint:`) from an `https://` URL and filename.
// Returns `{"ok": "<uri>"}` or `{"ok": null}` (must be released with `bd_string_free`).
char *bd_office_build_uri(
    const char *remote_url,
    const char *filename,
    bool read_only
);
#endif

#ifdef __cplusplus
}
#endif

#endif
