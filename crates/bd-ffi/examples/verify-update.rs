//! Verify files from a release before distributing or installing them manually.
use bd_update_signature::{MAX_MANIFEST_BYTES, SIGNATURE_LEN};
use std::{fs::File, io::Read, path::PathBuf};

fn read(path: PathBuf, limit: usize) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1).map(PathBuf::from);
    if args.len() < 3 {
        return Err("Usage: verify-update latest.json latest.json.sig FILE...".into());
    }
    let manifest = read(args.next().ok_or("missing manifest")?, MAX_MANIFEST_BYTES)?;
    let signature = read(args.next().ok_or("missing signature")?, SIGNATURE_LEN)?;
    for path in args {
        bd_ffi::verify_release_file(&manifest, &signature, &path)?;
        println!("Verified {}", path.display());
    }
    Ok(())
}
