#![allow(dead_code)]

pub mod audio;
pub mod desktop_lyrics;
pub mod karaoke;
pub mod media;
pub mod sandbox;
pub mod win_host;

use anyhow::{Result, bail};
use std::path::PathBuf;

/// Locate a bundled native DLL (`lxaudio.dll`, `lxmedia.dll`, `lxsandbox.dll`).
/// Searches next to the executable, under `runtime/windows-x64`, and under the repo root for dev/tests.
pub fn find_native_dll(file_name: &str) -> Result<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(file_name));
            candidates.push(dir.join("runtime").join("windows-x64").join(file_name));
            // When running `cargo test` inside `target/debug/deps`, walk up to workspace root
            for ancestor in dir.ancestors().take(5) {
                candidates.push(ancestor.join("runtime").join("windows-x64").join(file_name));
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("runtime").join("windows-x64").join(file_name));
    }
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    candidates.push(manifest_dir.join("runtime").join("windows-x64").join(file_name));

    for path in &candidates {
        if path.is_file() {
            return Ok(path.clone());
        }
    }
    bail!("Native library not found: {file_name} (searched {} locations)", candidates.len());
}
