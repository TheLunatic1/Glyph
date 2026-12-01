use std::env;
use std::path::{Path, PathBuf};

fn normalize_embed_path(path: &Path) -> String {
    let abs = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let raw = abs.to_string_lossy().into_owned();
    #[cfg(windows)]
    if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        return stripped.to_string();
    }
    raw
}

fn main() {
    println!("cargo::rustc-check-cfg=cfg(glyph_embedded_libzt)");
    println!("cargo:rerun-if-env-changed=GLYPH_LIBZT_EMBED_PATH");

    if let Ok(custom_path) = env::var("GLYPH_LIBZT_EMBED_PATH") {
        let trimmed = custom_path.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed);
            assert!(
                candidate.is_file(),
                "GLYPH_LIBZT_EMBED_PATH points to a missing file: {}",
                candidate.display()
            );
            let resolved = normalize_embed_path(&candidate);
            println!("cargo:rerun-if-changed={resolved}");
            println!("cargo:rustc-cfg=glyph_embedded_libzt");
            println!("cargo:rustc-env=GLYPH_RESOLVED_LIBZT_PATH={resolved}");
            return;
        }
    }

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));

    let default_asset = match (target_os.as_str(), target_arch.as_str()) {
        ("windows", "x86_64") => Some(manifest_dir.join("../../assets/libzt/win-x64/libzt.dll")),
        ("macos", "aarch64") => Some(manifest_dir.join("../../assets/libzt/macos-arm64/libzt.dylib")),
        ("macos", "x86_64") => Some(manifest_dir.join("../../assets/libzt/macos-x64/libzt.dylib")),
        ("linux", "x86_64") => Some(manifest_dir.join("../../assets/libzt/linux-x64/libzt.so")),
        _ => None,
    };

    if let Some(asset_path) = default_asset {
        println!("cargo:rerun-if-changed={}", asset_path.display());
        if asset_path.is_file() {
            let resolved = normalize_embed_path(&asset_path);
            println!("cargo:rustc-cfg=glyph_embedded_libzt");
            println!("cargo:rustc-env=GLYPH_RESOLVED_LIBZT_PATH={resolved}");
        }
    }
}
