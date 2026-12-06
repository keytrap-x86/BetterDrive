// C bridge between the BetterDrive engine (Rust) and system integrations
// (File Provider extension in Swift, later Cloud Files on Windows).
//
// A single call function: request and response are UTF-8 JSON.
// Request : {"op": "...", ...parameters}
// Response: {"ok": <result>}  or  {"error": "<message>", "code": "<code>"}
#ifndef BETTERDRIVE_H
#define BETTERDRIVE_H

typedef struct BdHandle BdHandle;

// Opens the state database and the token stored in `data_dir`. Returns NULL on
// failure; `bd_last_error` then gives the reason.
BdHandle *bd_open(const char *data_dir);
void bd_close(BdHandle *handle);

// Runs an operation. The returned string must be released with `bd_string_free`.
// May block (network): do not call from the main thread.
char *bd_call(BdHandle *handle, const char *request_json);
void bd_string_free(char *s);

// Reason of the last `bd_open` failure on this thread; release with `bd_string_free`.
char *bd_last_error(void);

#endif
