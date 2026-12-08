// BetterDrive window (GPUI) and lightweight menu-bar daemon, as seen from the macOS app.
#ifndef BD_APP_H
#define BD_APP_H
#include <stdint.h>

// Runs the GPUI window process; returns only when it quits. Call from the main thread.
void bd_app_main(void);
// Command from the menu bar or parent host: 0 = show window, 1 = refresh, 2 = open folder, 3 = quit.
void bd_app_command(int32_t command);

// Lightweight zero-GPUI background sync daemon for the resident macOS menu-bar process.
void bd_app_daemon_start(void);
void bd_app_daemon_set_ui_open(int32_t open);
void bd_app_daemon_refresh(void);
void bd_app_daemon_leave_link(const char *link);
void bd_app_daemon_stop(void);

#endif
