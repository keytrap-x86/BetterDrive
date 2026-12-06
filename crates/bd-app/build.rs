//! Windows: gives the executable its icon and version details. The resource
//! compiler ships with the MSVC tools; other toolchains build without them.

fn main() {
    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=windows/BetterDrive.ico");
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            let mut resource = winresource::WindowsResource::new();
            resource
                .set_icon_with_id("windows/BetterDrive.ico", "1")
                .set("ProductName", "BetterDrive")
                .set("FileDescription", "BetterDrive")
                .set("LegalCopyright", "MIT OR Apache-2.0")
                .set_manifest(
                    r#"<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0" xmlns:asmv3="urn:schemas-microsoft-com:asm.v3">
  <asmv3:application>
    <asmv3:windowsSettings xmlns:ws2="http://schemas.microsoft.com/SMI/2016/WindowsSettings">
      <ws2:longPathAware>true</ws2:longPathAware>
    </asmv3:windowsSettings>
  </asmv3:application>
</assembly>"#,
                );
            if let Err(e) = resource.compile() {
                println!("cargo:warning=no icon in the executable: {e}");
            }
        }
    }
}
