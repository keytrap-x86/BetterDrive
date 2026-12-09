import AppKit

/// Resident macOS menu-bar host delegate. Runs with `.accessory` policy and
/// never initializes GPUI or Metal, spawning `--ui-window` on demand so closing
/// the window releases 100% of GPU, shader compiler, and UI memory back to macOS.
private final class HostAppDelegate: NSObject, NSApplicationDelegate {
    private var launchedInBackground = false

    func applicationDidFinishLaunching(_ notification: Notification) {
        launchedInBackground =
            CommandLine.arguments.contains("--background")
            || HostServices.shared.launchedAsLoginItem()
        HostServices.shared.ready()
        bd_app_daemon_start()
        if !launchedInBackground {
            HostServices.shared.openUIWindow()
        }
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        HostServices.shared.openUIWindow()
        return true
    }

    func application(_ application: NSApplication, open urls: [URL]) {
        for url in urls {
            url.absoluteString.withCString { bd_app_daemon_leave_link($0) }
        }
        HostServices.shared.openUIWindow()
    }

    func applicationWillTerminate(_ notification: Notification) {
        HostServices.shared.terminateUIChild()
        bd_app_daemon_stop()
    }
}

HostServices.registerHost()

if CommandLine.arguments.contains("--ui-window") {
    // Ephemeral UI child process: owns the GPUI window and exits when it closes.
    HostServices.shared.configureAsUIChild()
    bd_app_main()
} else {
    // Resident menu-bar host process: zero GPUI, zero Metal, zero MTLCompiler.
    let app = NSApplication.shared
    app.setActivationPolicy(.accessory)
    let delegate = HostAppDelegate()
    app.delegate = delegate
    withExtendedLifetime(delegate) {
        app.run()
    }
}
