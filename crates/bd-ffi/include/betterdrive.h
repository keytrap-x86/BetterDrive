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

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct BdHandle BdHandle;
typedef struct BdCancelToken BdCancelToken;

// Progress callback invoked from a worker thread during a transfer (`fetch`,
// `create_file`, `replace`). Never invoked while holding internal Rust locks,
// and guaranteed never to be invoked after `bd_call_transfer` returns.
typedef void (*BdProgressCallback)(uint64_t completed, uint64_t total, void *ctx);

// Opens the state database and the token stored in `data_dir`. Returns NULL on
// failure; `bd_last_error` then gives the reason.
BdHandle *bd_open(const char *data_dir);
void bd_close(BdHandle *handle);

// Runs an operation. The returned string must be released with `bd_string_free`.
// May block (network): do not call from the main thread.
char *bd_call(BdHandle *handle, const char *request_json);

// Creates a thread-safe cancellation token for `bd_call_transfer`.
// `bd_cancel` may be called from any thread (including a Progress cancellationHandler).
// Release with `bd_cancel_token_free` once no thread will call `bd_cancel` on it.
BdCancelToken *bd_cancel_token_new(void);
void bd_cancel(BdCancelToken *token);
void bd_cancel_token_free(BdCancelToken *token);

// Runs a transfer operation (`fetch`, `create_file`, `replace`, or any other op)
// with an optional cancellation token and byte progress callback.
// `cancel_token`, `progress_cb`, and `progress_ctx` may be NULL.
// The returned string must be released with `bd_string_free`.
char *bd_call_transfer(
    BdHandle *handle,
    const char *request_json,
    BdCancelToken *cancel_token,
    BdProgressCallback progress_cb,
    void *progress_ctx
);

void bd_string_free(char *s);

// Reason of the last `bd_open` failure on this thread (empty string if none).
// Always returns a heap-allocated string that must be released with `bd_string_free`.
char *bd_last_error(void);

// Canonical profile-path and File Provider domain-ID helpers (matching `bd_ffi::profiles`).
// All returned strings must be released with `bd_string_free`.
char *bd_primary_domain_id(void);
char *bd_domain_id_for_profile(const char *data_dir);
char *bd_profile_dir_for_domain(const char *root_dir, const char *domain_id);
char *bd_domain_default_display_name(const char *domain_id);

#ifdef __APPLE__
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
#endif

#ifdef __cplusplus
}
#endif

#endif
