//! Windows: gives the executable its icon and version details. The resource
//! compiler ships with the MSVC tools; other toolchains build without them.

fn main() {
    #[cfg(windows)]
    {
        for icon in [
            "windows/BetterDrive.ico",
            "windows/Shared.ico",
            "windows/Share.ico",
            "windows/CopyLink.ico",
            "windows/ManageAccess.ico",
            "windows/ViewOnline.ico",
            "windows/VersionHistory.ico",
            "windows/BetterDriveCloud.ico",
            "windows/ReadOnly.ico",
        ] {
            println!("cargo:rerun-if-changed={icon}");
        }
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            let mut resource = winresource::WindowsResource::new();
            resource
                .set_icon_with_id("windows/BetterDrive.ico", "1")
                .set_icon_with_id("windows/Shared.ico", "2")
                .set_icon_with_id("windows/Share.ico", "3")
                .set_icon_with_id("windows/CopyLink.ico", "4")
                .set_icon_with_id("windows/ManageAccess.ico", "5")
                .set_icon_with_id("windows/ViewOnline.ico", "6")
                .set_icon_with_id("windows/VersionHistory.ico", "7")
                .set_icon_with_id("windows/BetterDriveCloud.ico", "8")
                .set_icon_with_id("windows/ReadOnly.ico", "9")
                .set("ProductName", "BetterDrive")
                .set("FileDescription", "BetterDrive")
                .set("LegalCopyright", "MIT OR Apache-2.0");
            if let Err(e) = resource.compile() {
                println!("cargo:warning=no icon in the executable: {e}");
            }
        }
    }
}
