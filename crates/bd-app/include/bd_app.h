// BetterDrive window (GPUI), as seen from the macOS app.
#ifndef BD_APP_H
#define BD_APP_H
#include <stdint.h>

// Runs the app; returns only when it quits. Call from the main thread.
void bd_app_main(void);
// Command from the menu bar: 0 = show the window, 1 = refresh.
void bd_app_command(int32_t command);

#endif
