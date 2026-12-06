import AppKit

// The window is written in Rust (GPUI, crates/bd-app). This app only provides
// the macOS services: see Host.swift. The call returns when the app quits.
bd_app_main()
