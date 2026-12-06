use sha2::{Digest, Sha256};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// SHA-256 of the committed `assets/libzt/win-x64/libzt.dll`, as recorded in
/// `assets/libzt/PROVENANCE.md`. The build fails if the file in the tree is not this exact file,
/// so the DLL cannot be swapped or corrupted without this line (and the provenance record)
/// being changed in the same commit, where a reviewer sees it.
///
/// This proves the file is the one that was recorded. It does not prove where that file came
/// from; see PROVENANCE.md for what is and is not known about its origin.
const COMMITTED_WIN_X64_LIBZT_SHA256: &str =
    "e03f95c2acf6eedca449c7b610f2dfd4e415ea010f4ddf76b73ed31d2520cbe1";

/// Optional: the SHA-256 that a library given through `GLYPH_LIBZT_EMBED_PATH` must have.
/// A CI job that builds libzt from source can set this to pin the result it expects.
const EMBED_SHA256_ENV: &str = "GLYPH_LIBZT_EMBED_SHA256";

fn normalize_embed_path(path: &Path) -> String {
    let abs = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let raw = abs.to_string_lossy().into_owned();
    #[cfg(windows)]
    if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        return stripped.to_string();
    }
    raw
}

fn sha256_hex_of_file(path: &Path) -> String {
    let bytes = fs::read(path)
        .unwrap_or_else(|e| panic!("cannot read ZeroTier library {}: {e}", path.display()));
    Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn assert_library_hash(path: &Path, expected: &str, what: &str) {
    let actual = sha256_hex_of_file(path);
    assert!(
        actual.eq_ignore_ascii_case(expected.trim()),
        "\n\nZeroTier library hash mismatch.\n  file:     {}\n  expected: {} ({what})\n  actual:   {actual}\n\nThe library that would be built into Glyph is not the recorded one. If the change is \
         intended, update the recorded hash and assets/libzt/PROVENANCE.md together.\n",
        path.display(),
        expected.trim(),
    );
}

fn main() {
    println!("cargo::rustc-check-cfg=cfg(glyph_embedded_libzt)");
    println!("cargo:rerun-if-env-changed=GLYPH_LIBZT_EMBED_PATH");
    println!("cargo:rerun-if-env-changed={EMBED_SHA256_ENV}");

    if let Ok(custom_path) = env::var("GLYPH_LIBZT_EMBED_PATH") {
        let trimmed = custom_path.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed);
            assert!(
                candidate.is_file(),
                "GLYPH_LIBZT_EMBED_PATH points to a missing file: {}",
                candidate.display()
            );
            match env::var(EMBED_SHA256_ENV) {
                Ok(expected) if !expected.trim().is_empty() => {
                    assert_library_hash(&candidate, &expected, EMBED_SHA256_ENV);
                }
                _ => {
                    println!(
                        "cargo:warning=embedding ZeroTier library {} (sha256 {}) without a pinned hash; set {EMBED_SHA256_ENV} to pin it",
                        candidate.display(),
                        sha256_hex_of_file(&candidate)
                    );
                }
            }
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

    // (path, recorded hash if the file is committed to the repository)
    let default_asset = match (target_os.as_str(), target_arch.as_str()) {
        ("windows", "x86_64") => Some((
            manifest_dir.join("../../assets/libzt/win-x64/libzt.dll"),
            Some(COMMITTED_WIN_X64_LIBZT_SHA256),
        )),
        ("macos", "aarch64") => Some((
            manifest_dir.join("../../assets/libzt/macos-arm64/libzt.dylib"),
            None,
        )),
        ("macos", "x86_64") => Some((
            manifest_dir.join("../../assets/libzt/macos-x64/libzt.dylib"),
            None,
        )),
        ("linux", "x86_64") => Some((
            manifest_dir.join("../../assets/libzt/linux-x64/libzt.so"),
            None,
        )),
        _ => None,
    };

    if let Some((asset_path, recorded_hash)) = default_asset {
        println!("cargo:rerun-if-changed={}", asset_path.display());
        if asset_path.is_file() {
            if let Some(expected) = recorded_hash {
                assert_library_hash(&asset_path, expected, "assets/libzt/PROVENANCE.md");
            }
            let resolved = normalize_embed_path(&asset_path);
            println!("cargo:rustc-cfg=glyph_embedded_libzt");
            println!("cargo:rustc-env=GLYPH_RESOLVED_LIBZT_PATH={resolved}");
        }
    }
}
