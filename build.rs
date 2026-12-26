// Embed the Windows app icon and version metadata into lx-pure-rust.exe.
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if !cfg!(target_os = "windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let icon_path = manifest_dir.join("assets").join("app-icon.ico");
    println!("cargo:rerun-if-changed={}", icon_path.display());

    let Some(rc_exe) = find_rc_exe() else {
        println!("cargo:warning=rc.exe not found; skipping icon and version resource");
        return;
    };

    let version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_string());
    let (major, minor, patch) = parse_version(&version);
    let version_csv = format!("{major},{minor},{patch},0");
    let version_dot = format!("{major}.{minor}.{patch}");
    let icon_escaped = icon_path.display().to_string().replace('\\', "\\\\");

    let rc_source = format!(
        r#"1 ICON "{icon_escaped}"

1 VERSIONINFO
FILEVERSION {version_csv}
PRODUCTVERSION {version_csv}
FILEOS 0x40004L
FILETYPE 0x1L
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "CompanyName", "LX Pure Music"
      VALUE "FileDescription", "LX Pure Music (Rust)"
      VALUE "FileVersion", "{version_dot}"
      VALUE "InternalName", "lx-pure-rust"
      VALUE "OriginalFilename", "lx-pure-rust.exe"
      VALUE "ProductName", "LX Pure Music"
      VALUE "ProductVersion", "{version_dot}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x0409, 1200
  END
END
"#
    );

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let rc_path = out_dir.join("lx_pure_rust.rc");
    let res_path = out_dir.join("lx_pure_rust.res");
    fs::write(&rc_path, rc_source).expect("failed to write lx_pure_rust.rc");

    let output = Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_path)
        .arg(&rc_path)
        .output()
        .expect("failed to run rc.exe");
    if !output.status.success() {
        panic!(
            "rc.exe failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Link the resource only into binaries so test harnesses are unaffected.
    println!("cargo:rustc-link-arg-bins={}", res_path.display());
}

fn parse_version(version: &str) -> (u16, u16, u16) {
    let mut parts = version.split('.').map(|p| p.parse::<u16>().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

fn find_rc_exe() -> Option<PathBuf> {
    if let Ok(path_var) = env::var("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    let kits_root = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let entries = fs::read_dir(kits_root).ok()?;
    let mut versions: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    versions.sort_by_key(|p| version_sort_key(p));
    for version_dir in versions.iter().rev() {
        let candidate = version_dir.join("x64").join("rc.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn version_sort_key(path: &Path) -> (u64, u64, u64) {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let mut parts = name.split('.').map(|p| p.parse::<u64>().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}
