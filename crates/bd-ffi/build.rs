//! Generates `include/betterdrive.h` from the Rust FFI surface using `cbindgen`.

use std::path::PathBuf;

fn main() {
    let crate_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    println!("cargo:rerun-if-changed=cbindgen.toml");
    println!("cargo:rerun-if-changed=src/lib.rs");
    println!("cargo:rerun-if-changed=src/office_integration/macos.rs");

    #[allow(unused_mut)]
    let mut config = cbindgen::Config::from_file(crate_dir.join("cbindgen.toml"))
        .expect("failed to load crates/bd-ffi/cbindgen.toml");
    #[cfg(feature = "macos-office-xpc")]
    {
        config.export.exclude.retain(|name| name != "bd_office_props_for_path");
    }

    let out_path = crate_dir.join("include/betterdrive.h");
    if let Ok(bindings) = cbindgen::generate_with_config(&crate_dir, config) {
        bindings.write_to_file(&out_path);
    }
}
