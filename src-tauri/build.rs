use std::fs;
use std::path::Path;

/// FNV-1a over a path's name and contents, recursively and deterministically.
fn hash_path(path: &Path, hash: &mut u64) {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(_) => return,
    };
    if meta.is_dir() {
        let mut entries: Vec<_> = match fs::read_dir(path) {
            Ok(entries) => entries.filter_map(|entry| entry.ok()).collect(),
            Err(_) => return,
        };
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            hash_path(&entry.path(), hash);
        }
    } else if meta.is_file() {
        hash_bytes(hash, path.to_string_lossy().as_bytes());
        if let Ok(bytes) = fs::read(path) {
            hash_bytes(hash, &bytes);
        }
    }
}

fn hash_bytes(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= u64::from(*byte);
        *hash = hash.wrapping_mul(0x100000001b3);
    }
}

fn main() {
    // Tauri embeds ../dist through a proc macro, so Cargo has no dep-info for
    // the frontend. Hash the assets into an env var to make UI-only changes
    // invalidate this crate and re-embed the current build.
    println!("cargo:rerun-if-changed=../dist");
    let mut hash: u64 = 0xcbf29ce484222325;
    hash_path(Path::new("../dist"), &mut hash);
    println!("cargo:rustc-env=SPARK_DIST_HASH={hash:016x}");

    tauri_build::build()
}
