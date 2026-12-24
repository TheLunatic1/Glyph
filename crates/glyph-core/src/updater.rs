use anyhow::{anyhow, bail, Context, Result};
use futures::StreamExt;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

static RUSTLS_INIT: Once = Once::new();

/// Ensures the process-wide `rustls` crypto provider uses `ring`.
pub fn ensure_rustls_ring_provider() {
    RUSTLS_INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Installed by the `glyph-ssh` system packages (packaging/linux/nfpm.yaml). Holds the
/// command that updates the package.
const PACKAGE_UPDATE_COMMAND_FILE: &str = "/usr/share/glyph-ssh/update-command";

/// The command that updates Glyph when this copy belongs to a system package (`apt`, `dnf`,
/// `zypper` or `pacman`). Such a copy must not replace its own files: the package manager
/// would no longer know what is installed. `None` for every other kind of install.
pub fn system_package_update_command() -> Option<&'static str> {
    static COMMAND: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    COMMAND
        .get_or_init(|| {
            if !cfg!(target_os = "linux") {
                return None;
            }
            package_update_command(
                &std::env::current_exe().ok()?,
                Path::new(PACKAGE_UPDATE_COMMAND_FILE),
            )
        })
        .as_deref()
}

/// A copy in the user's own folder is not the package's, even when the package is installed
/// as well.
fn package_update_command(exe: &Path, command_file: &Path) -> Option<String> {
    if exe.parent() != Some(Path::new("/usr/bin")) {
        return None;
    }
    let text = std::fs::read_to_string(command_file).ok()?;
    let command = text.lines().next()?.trim();
    (!command.is_empty()).then(|| command.to_string())
}

/// Metadata describing an individual downloadable asset attached to a GitHub release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub download_url: String,
    pub size: u64,
}

/// Normalized metadata for a GitHub release and its downloadable artifacts.
#[derive(Debug, Clone)]
pub struct ReleaseInfo {
    pub tag_name: String,
    pub version: String,
    pub html_url: String,
    pub asset_name: Option<String>,
    pub download_url: Option<String>,
    pub asset_size: Option<u64>,
    pub published_at: Option<String>,
    pub release_notes: String,
    pub checksums_url: Option<String>,
    pub assets: Vec<ReleaseAsset>,
}

/// Platform installer strategy selected for a downloaded desktop update artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateInstallKind {
    WindowsInstaller,
    WindowsStandalone,
    WindowsZipBundle,
    MacOsAppZip,
    MacOsDmgOpen,
    LinuxAppImage,
    LinuxTarball,
}

/// Streaming download progress snapshot emitted while fetching a release binary.
#[derive(Debug, Clone)]
pub struct UpdateDownloadProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub percent: u8,
    pub bytes_per_sec: f64,
}

/// Completed release download whose SHA-256 matched the release's checksum manifest.
#[derive(Debug, Clone)]
pub struct DownloadedUpdate {
    pub version: String,
    pub tag_name: String,
    pub asset_name: String,
    pub file_path: PathBuf,
    /// Digest that matched `SHA256SUMS.txt`; re-checked against the file before installing.
    pub sha256_hex: String,
    /// Always `true` for values produced by this module: a download without a matching
    /// manifest entry is an error, not an unverified success.
    pub sha256_verified: bool,
    pub install_kind: UpdateInstallKind,
}

/// `major.minor.patch` plus the dot-separated pre-release identifiers (empty for a release).
fn parse_semver(raw: &str) -> Option<([u64; 3], Vec<String>)> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    // Build metadata (`+...`) never takes part in precedence (semver.org, item 10).
    let without_build = trimmed.split_once('+').map_or(trimmed, |(v, _)| v);
    let (core, pre) = match without_build.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (without_build, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    let pre = match pre {
        Some(p) if p.is_empty() || p.split('.').any(str::is_empty) => return None,
        Some(p) => p.split('.').map(str::to_string).collect(),
        None => Vec::new(),
    };
    Some(([major, minor, patch], pre))
}

/// Pre-release precedence per semver.org item 11: a release outranks any pre-release;
/// identifiers compare left to right, numeric ones as numbers and below alphanumeric ones;
/// when all shared identifiers are equal the longer list is the newer one.
fn compare_prerelease(a: &[String], b: &[String]) -> Ordering {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => return Ordering::Equal,
        (true, false) => return Ordering::Greater,
        (false, true) => return Ordering::Less,
        (false, false) => {}
    }
    for (x, y) in a.iter().zip(b) {
        let numeric = |s: &str| {
            (!s.is_empty() && s.bytes().all(|c| c.is_ascii_digit()))
                .then(|| s.trim_start_matches('0').to_string())
        };
        let ord = match (numeric(x), numeric(y)) {
            // Compare as numbers without parsing, so very long identifiers cannot overflow.
            (Some(n), Some(m)) => n.len().cmp(&m.len()).then_with(|| n.cmp(&m)),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => x.cmp(y),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

/// Returns `true` if `latest` represents a strictly newer semver than `current`.
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    let Some((c_nums, c_pre)) = parse_semver(current) else {
        return false;
    };
    let Some((l_nums, l_pre)) = parse_semver(latest) else {
        return false;
    };
    l_nums
        .cmp(&c_nums)
        .then_with(|| compare_prerelease(&l_pre, &c_pre))
        == Ordering::Greater
}

/// Fetches the latest GitHub release for `repo_slug` from `https://api.github.com`, or from the
/// public download pages when the API does not answer.
pub async fn fetch_latest_release(
    repo_slug: &str,
    preferred_suffix: Option<&str>,
) -> Result<ReleaseInfo> {
    fetch_latest_release_with_fallback(
        "https://api.github.com",
        "https://github.com",
        repo_slug,
        preferred_suffix,
    )
    .await
}

/// The API allows 60 requests an hour per IP address without a sign-in, shared by everyone
/// behind that address. The download pages are not part of that limit. When both fail, the
/// API's error is returned, because it says when the limit ends.
async fn fetch_latest_release_with_fallback(
    api_base: &str,
    web_base: &str,
    repo_slug: &str,
    preferred_suffix: Option<&str>,
) -> Result<ReleaseInfo> {
    let api_error =
        match fetch_latest_release_from_base(api_base, repo_slug, preferred_suffix).await {
            Ok(release) => return Ok(release),
            Err(e) => e,
        };
    match fetch_latest_release_from_pages(web_base, repo_slug, preferred_suffix).await {
        Ok(release) => {
            log::info!("GitHub API unavailable ({api_error}); used the release pages instead");
            Ok(release)
        }
        Err(page_error) => {
            log::warn!("The GitHub release pages failed too: {page_error}");
            Err(api_error)
        }
    }
}

/// True for names GitHub release tags and Glyph's files use; anything else is not put in a URL.
fn is_plain_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'))
}

/// Builds the release from pages outside the API: `releases/latest` redirects to the newest
/// tag, and that release's `SHA256SUMS.txt` lists its files. Release notes, dates and file
/// sizes are not available this way. Downloads are checked exactly as usual.
async fn fetch_latest_release_from_pages(
    web_base: &str,
    repo_slug: &str,
    preferred_suffix: Option<&str>,
) -> Result<ReleaseInfo> {
    ensure_rustls_ring_provider();
    let repo_url = format!("{}/{repo_slug}", web_base.trim_end_matches('/'));
    let client = reqwest::Client::builder()
        .user_agent("Glyph-Desktop")
        .timeout(Duration::from_secs(15))
        .build()?;
    let latest = client
        .head(format!("{repo_url}/releases/latest"))
        .send()
        .await?
        .error_for_status()?;
    let tag_name = latest
        .url()
        .path()
        .split_once("/releases/tag/")
        .map(|(_, tag)| tag.to_string())
        .filter(|tag| is_plain_name(tag))
        .ok_or_else(|| anyhow!("GitHub did not name a latest release for {repo_slug}"))?;

    let files_url = format!("{repo_url}/releases/download/{tag_name}");
    let checksums_url = format!("{files_url}/SHA256SUMS.txt");
    let resp = client.get(&checksums_url).send().await?;
    // A release without the file is still reported, with a link but nothing to download.
    let has_checksums = resp.status() != reqwest::StatusCode::NOT_FOUND;
    let assets: Vec<ReleaseAsset> = if has_checksums {
        resp.error_for_status()?
            .text()
            .await?
            .lines()
            .filter_map(|line| line.split_whitespace().nth(1))
            .map(|name| name.trim_start_matches('*'))
            .filter(|name| is_plain_name(name))
            .map(|name| ReleaseAsset {
                name: name.to_string(),
                download_url: format!("{files_url}/{name}"),
                size: 0,
            })
            .collect()
    } else {
        Vec::new()
    };

    let html_url = format!("{repo_url}/releases/tag/{tag_name}");
    let picked = pick_asset(&assets, preferred_suffix);
    Ok(ReleaseInfo {
        version: version_of(&tag_name),
        asset_name: picked.as_ref().map(|a| a.name.clone()),
        download_url: picked.map(|a| a.download_url),
        asset_size: None,
        published_at: None,
        release_notes: format!("The release notes could not be loaded. Read them at {html_url}"),
        checksums_url: has_checksums.then_some(checksums_url),
        html_url,
        tag_name,
        assets,
    })
}

fn version_of(tag_name: &str) -> String {
    if tag_name.starts_with('v') {
        tag_name.to_string()
    } else {
        format!("v{tag_name}")
    }
}

fn pick_asset(assets: &[ReleaseAsset], preferred_suffix: Option<&str>) -> Option<ReleaseAsset> {
    if let Some(suf) = preferred_suffix {
        find_asset(assets, |n| n.ends_with(suf))
    } else {
        select_desktop_asset_from_slice(assets).map(|(a, _)| a)
    }
    .or_else(|| assets.first().cloned())
}

/// Explains an API refusal. GitHub answers 403 or 429 when the hourly limit is used up and
/// gives the Unix time at which it ends.
fn api_error_text(status: reqwest::StatusCode, headers: &reqwest::header::HeaderMap) -> String {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let limited = status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || (status == reqwest::StatusCode::FORBIDDEN
            && header("x-ratelimit-remaining") == Some("0"));
    if !limited {
        return format!("GitHub API returned HTTP {status}");
    }
    let when = header("x-ratelimit-reset")
        .and_then(|v| v.parse::<i64>().ok())
        .and_then(|secs| chrono::DateTime::from_timestamp(secs, 0))
        .map(|t| format!("after {}", t.with_timezone(&chrono::Local).format("%H:%M")))
        .unwrap_or_else(|| "in an hour".to_string());
    format!(
        "GitHub has had too many requests from your internet connection. Try again {when}, or download the new version from the release page."
    )
}

/// Fetches the latest release JSON from a configurable GitHub-compatible API base URL.
pub async fn fetch_latest_release_from_base(
    api_base: &str,
    repo_slug: &str,
    preferred_suffix: Option<&str>,
) -> Result<ReleaseInfo> {
    ensure_rustls_ring_provider();
    let base = api_base.trim_end_matches('/');
    let url = format!("{base}/repos/{repo_slug}/releases/latest");
    let client = reqwest::Client::builder()
        .user_agent("Glyph-Desktop")
        .timeout(Duration::from_secs(15))
        .build()?;
    let resp = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .with_context(|| format!("Failed to reach GitHub releases at {url}"))?;
    if !resp.status().is_success() {
        return Err(anyhow!(api_error_text(resp.status(), resp.headers())));
    }
    let json: Value = resp.json().await?;
    let tag_name = json["tag_name"].as_str().unwrap_or("v0.0.0").to_string();
    let version = version_of(&tag_name);
    let html_url = json["html_url"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| format!("https://github.com/{repo_slug}/releases/latest"));
    let release_notes = json["body"].as_str().unwrap_or("").trim().to_string();

    let assets: Vec<ReleaseAsset> = json["assets"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|a| {
                    let name = a["name"].as_str()?.trim().to_string();
                    let download_url = a["browser_download_url"].as_str()?.trim().to_string();
                    if name.is_empty() || download_url.is_empty() {
                        return None;
                    }
                    Some(ReleaseAsset {
                        name,
                        download_url,
                        size: a["size"].as_u64().unwrap_or(0),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let checksums_url = assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case("SHA256SUMS.txt"))
        .map(|a| a.download_url.clone());

    let picked = pick_asset(&assets, preferred_suffix);

    Ok(ReleaseInfo {
        tag_name,
        version,
        html_url,
        asset_name: picked.as_ref().map(|a| a.name.clone()),
        download_url: picked.as_ref().map(|a| a.download_url.clone()),
        asset_size: picked.as_ref().map(|a| a.size),
        published_at: json["published_at"].as_str().map(str::to_string),
        release_notes,
        checksums_url,
        assets,
    })
}

/// Extracts the lowercase SHA-256 hex digest for `asset_name` from `SHA256SUMS.txt` content.
pub fn parse_sha256_for_asset(checksums_text: &str, asset_name: &str) -> Option<String> {
    let target = asset_name.trim();
    if target.is_empty() {
        return None;
    }
    for raw_line in checksums_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((hash_part, rest)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        let hash = hash_part.trim();
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let file_token = rest.trim_start().trim_start_matches('*').trim();
        let basename = file_token.rsplit(['/', '\\']).next().unwrap_or(file_token);
        if basename == target {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn find_asset(assets: &[ReleaseAsset], pred: impl Fn(&str) -> bool) -> Option<ReleaseAsset> {
    assets.iter().find(|a| pred(&a.name)).cloned()
}

/// Selects the best update artifact and install mode for explicit platform flags.
pub fn select_desktop_update_asset_for(
    assets: &[ReleaseAsset],
    os: &str,
    win_is_installed: bool,
    win_has_mcp_sibling: bool,
    linux_is_appimage: bool,
    mac_in_app_bundle: bool,
) -> Option<(ReleaseAsset, UpdateInstallKind)> {
    match os {
        "windows" => {
            let is_installer = |n: &str| n.starts_with("Glyph-Setup-") && n.ends_with(".exe");
            let is_standalone =
                |n: &str| n.ends_with("-windows-x64.exe") && !n.ends_with("-cli.exe");
            let is_zip = |n: &str| n.ends_with("-windows-x64.zip");

            if win_is_installed {
                if let Some(a) = find_asset(assets, is_installer) {
                    return Some((a, UpdateInstallKind::WindowsInstaller));
                }
            }
            if win_has_mcp_sibling {
                if let Some(a) = find_asset(assets, is_zip) {
                    return Some((a, UpdateInstallKind::WindowsZipBundle));
                }
            }
            find_asset(assets, is_standalone)
                .map(|a| (a, UpdateInstallKind::WindowsStandalone))
                .or_else(|| {
                    find_asset(assets, is_installer)
                        .map(|a| (a, UpdateInstallKind::WindowsInstaller))
                })
                .or_else(|| {
                    find_asset(assets, is_zip).map(|a| (a, UpdateInstallKind::WindowsZipBundle))
                })
        }
        "macos" => {
            let is_zip = |n: &str| n.ends_with("-macos-universal.zip");
            let is_dmg = |n: &str| n.ends_with("-macos-universal.dmg");

            if mac_in_app_bundle {
                if let Some(a) = find_asset(assets, is_zip) {
                    return Some((a, UpdateInstallKind::MacOsAppZip));
                }
            }
            find_asset(assets, is_dmg)
                .map(|a| (a, UpdateInstallKind::MacOsDmgOpen))
                .or_else(|| find_asset(assets, is_zip).map(|a| (a, UpdateInstallKind::MacOsAppZip)))
        }
        "linux" => {
            let is_appimage = |n: &str| n.ends_with(".AppImage");
            let is_tarball = |n: &str| n.ends_with("-linux-x64.tar.gz");

            if linux_is_appimage {
                if let Some(a) = find_asset(assets, is_appimage) {
                    return Some((a, UpdateInstallKind::LinuxAppImage));
                }
            }
            find_asset(assets, is_tarball)
                .map(|a| (a, UpdateInstallKind::LinuxTarball))
                .or_else(|| {
                    find_asset(assets, is_appimage).map(|a| (a, UpdateInstallKind::LinuxAppImage))
                })
        }
        _ => None,
    }
}

fn select_desktop_asset_from_slice(
    assets: &[ReleaseAsset],
) -> Option<(ReleaseAsset, UpdateInstallKind)> {
    let exe_path = std::env::current_exe().ok();
    let exe_dir = exe_path.as_deref().and_then(Path::parent);
    let win_is_installed = exe_dir.is_some_and(|d| d.join("Uninstall Glyph.exe").exists());
    let win_has_mcp_sibling = exe_dir.is_some_and(|d| d.join("glyph-mcp.exe").exists());
    let linux_is_appimage = std::env::var_os("APPIMAGE").is_some_and(|v| !v.is_empty());
    let mac_in_app_bundle = exe_path.as_deref().is_some_and(|p| {
        p.ancestors()
            .any(|a| a.extension().is_some_and(|e| e == "app"))
    });
    select_desktop_update_asset_for(
        assets,
        std::env::consts::OS,
        win_is_installed,
        win_has_mcp_sibling,
        linux_is_appimage,
        mac_in_app_bundle,
    )
}

/// Chooses the appropriate update binary and install mode for the current OS & packaging layout.
pub fn select_desktop_update_asset(
    release: &ReleaseInfo,
) -> Option<(ReleaseAsset, UpdateInstallKind)> {
    select_desktop_asset_from_slice(&release.assets)
}

/// Selects the standalone CLI release artifact for an explicit OS identifier.
pub fn select_cli_update_asset_for(assets: &[ReleaseAsset], os: &str) -> Option<ReleaseAsset> {
    match os {
        "linux" => find_asset(assets, |n| n.ends_with("-linux-x64-cli.tar.gz"))
            .or_else(|| find_asset(assets, |n| n.ends_with("-linux-x64.tar.gz"))),
        "macos" => find_asset(assets, |n| n.ends_with("-macos-universal-cli.tar.gz"))
            .or_else(|| find_asset(assets, |n| n.ends_with("-macos-universal.zip"))),
        "windows" => find_asset(assets, |n| n.ends_with("-windows-x64-cli.exe"))
            .or_else(|| find_asset(assets, |n| n.ends_with("-windows-x64.zip"))),
        _ => None,
    }
}

/// Selects the standalone CLI release artifact for the current host OS.
pub fn select_cli_update_asset(release: &ReleaseInfo) -> Option<ReleaseAsset> {
    select_cli_update_asset_for(&release.assets, std::env::consts::OS)
}

/// What the checksum manifest proves about a download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestTrust {
    /// The manifest came from the same GitHub release as the binary and carries no signature.
    /// A matching hash shows the download is complete and uncorrupted; it does not show who
    /// published it.
    IntegrityOnly,
}

/// SIGNATURE VERIFICATION GOES HERE.
///
/// Glyph releases are not signed yet: signing needs a private key that only the project owner
/// can create and keep out of the repository and CI logs. Until a public key is embedded in this
/// file and `SHA256SUMS.txt` is published with a detached signature, this function checks
/// nothing and reports [`ManifestTrust::IntegrityOnly`]. When signing exists, verify
/// `_manifest_text` against the embedded key here and return an error on any mismatch, so every
/// caller of [`fetch_expected_sha256`] fails closed without further changes.
fn verify_checksum_manifest_signature(_manifest_text: &str) -> Result<ManifestTrust> {
    Ok(ManifestTrust::IntegrityOnly)
}

/// Fetches `SHA256SUMS.txt` and returns the expected lowercase digest for `asset_name`.
/// Every way of not obtaining a digest is an error: the caller must not install without one.
async fn fetch_expected_sha256(
    client: &reqwest::Client,
    checksums_url: Option<&str>,
    asset_name: &str,
    tag_name: &str,
) -> Result<String> {
    let refusal = "Glyph will not install an update it cannot check";
    let Some(url) = checksums_url else {
        bail!(
            "Release {tag_name} has no SHA256SUMS.txt checksum file (it may still be publishing). {refusal}; try again later or download it manually from the release page."
        );
    };
    let resp = client
        .get(url)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| {
            anyhow!("Could not fetch the checksum file for {tag_name}: {e}. {refusal}.")
        })?;
    if !resp.status().is_success() {
        bail!(
            "The checksum file for {tag_name} returned HTTP {}. {refusal}.",
            resp.status()
        );
    }
    let body = resp
        .text()
        .await
        .map_err(|e| anyhow!("Could not read the checksum file for {tag_name}: {e}. {refusal}."))?;
    verify_checksum_manifest_signature(&body)?;
    parse_sha256_for_asset(&body, asset_name).ok_or_else(|| {
        anyhow!("The checksum file for {tag_name} has no entry for {asset_name}. {refusal}.")
    })
}

/// SHA-256 of a file on disk, as lowercase hex.
pub fn sha256_file_hex(path: &Path) -> Result<String> {
    use std::io::Read;
    let mut file =
        std::fs::File::open(path).with_context(|| format!("Failed opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .with_context(|| format!("Failed reading {}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(bytes_to_hex(hasher.finalize().as_slice()))
}

/// Re-hashes the downloaded file on disk and compares it with the digest that was verified
/// against the checksum manifest. Call this immediately before installing: the file may have
/// been replaced or damaged since the download finished.
pub fn verify_downloaded_update(downloaded: &DownloadedUpdate) -> Result<()> {
    if !downloaded.sha256_verified {
        bail!(
            "{} was never checked against the release checksum file; refusing to install it.",
            downloaded.asset_name
        );
    }
    if !downloaded.file_path.is_file() {
        bail!(
            "Downloaded update package does not exist at {}",
            downloaded.file_path.display()
        );
    }
    let on_disk = sha256_file_hex(&downloaded.file_path)?;
    if !on_disk.eq_ignore_ascii_case(&downloaded.sha256_hex) {
        bail!(
            "{} changed on disk after it was verified (expected SHA-256 {}, found {}). Refusing to install it; download the update again.",
            downloaded.file_path.display(),
            downloaded.sha256_hex,
            on_disk
        );
    }
    Ok(())
}

/// Creates a new, empty directory for staging an update that only the current user can enter.
///
/// The name carries 122 random bits and the directory is created with a non-recursive `mkdir`
/// (mode 0700 on Unix), which fails rather than adopt a directory or symlink that already
/// exists. That matters on shared hosts where the temp directory is world-writable.
pub fn create_private_staging_dir() -> Result<PathBuf> {
    let base = std::env::temp_dir();
    let mut last_err = None;
    for _ in 0..4 {
        let dir = base.join(format!("glyph-upd-{}", uuid::Uuid::new_v4().simple()));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) => last_err = Some(e),
        }
    }
    Err(anyhow!(
        "Could not create a private staging directory under {}: {}",
        base.display(),
        last_err.map(|e| e.to_string()).unwrap_or_default()
    ))
}

/// Removes leftovers of earlier downloads: other entries next to `dest_dir`, when (and only
/// when) `dest_dir` is `<something>/updates/<tag>` as the desktop app lays it out.
fn prune_sibling_update_dirs(dest_dir: &Path) {
    let Some(root) = dest_dir.parent() else {
        return;
    };
    if root.file_name().and_then(|n| n.to_str()) != Some("updates") {
        return;
    }
    let Ok(read) = std::fs::read_dir(root) else {
        return;
    };
    for entry in read.flatten() {
        let path = entry.path();
        if path == dest_dir {
            continue;
        }
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        let _ = if is_dir {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
    }
}

fn update_failure_marker_path() -> Option<PathBuf> {
    directories::BaseDirs::new().map(|b| b.home_dir().join(".glyph").join("last-update-error.txt"))
}

/// Returns and clears the message left by an update helper that failed after the app had
/// already quit (the helpers run detached, so this is the only way to tell the user).
pub fn take_last_update_failure() -> Option<String> {
    let path = update_failure_marker_path()?;
    let text = std::fs::read_to_string(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    // Windows PowerShell 5.1 writes UTF-8 with a byte-order mark.
    let msg = text.trim_start_matches('\u{feff}').trim();
    (!msg.is_empty()).then(|| msg.to_string())
}

/// Fails with a readable message when `dir` cannot be written, so the user learns that before
/// the app quits to let a detached helper replace its files.
#[cfg(any(target_os = "windows", target_os = "linux"))]
fn ensure_dir_writable(dir: &Path, what: &str) -> Result<()> {
    let probe = dir.join(format!(
        ".glyph-write-probe-{}",
        uuid::Uuid::new_v4().simple()
    ));
    match std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            Ok(())
        }
        Err(e) => bail!(
            "Cannot update {what}: {} is not writable ({e}). Reinstall Glyph to a folder you own, or update it the way it was installed.",
            dir.display()
        ),
    }
}

/// Streams a named release asset to `dest_dir` and verifies its SHA-256 against the release's
/// `SHA256SUMS.txt`. Fails, without downloading the asset, when no expected digest is available.
pub async fn download_named_release_asset(
    release: &ReleaseInfo,
    asset: &ReleaseAsset,
    install_kind: UpdateInstallKind,
    dest_dir: &Path,
    cancel: CancellationToken,
    on_progress: impl Fn(UpdateDownloadProgress) + Send + 'static,
) -> Result<DownloadedUpdate> {
    if cancel.is_cancelled() {
        bail!("Update download cancelled");
    }
    ensure_rustls_ring_provider();

    let client = reqwest::Client::builder()
        .user_agent("Glyph-Desktop")
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(600))
        .build()?;

    let expected_sha = fetch_expected_sha256(
        &client,
        release.checksums_url.as_deref(),
        &asset.name,
        &release.tag_name,
    )
    .await?;

    if cancel.is_cancelled() {
        bail!("Update download cancelled");
    }

    tokio::fs::create_dir_all(dest_dir)
        .await
        .with_context(|| format!("Failed to create update directory {}", dest_dir.display()))?;

    let safe_name = Path::new(&asset.name)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("Invalid release asset filename: {}", asset.name))?;

    let part_path = dest_dir.join(format!("{safe_name}.part"));
    let final_path = dest_dir.join(safe_name);
    let _ = tokio::fs::remove_file(&part_path).await;

    let resp = client
        .get(&asset.download_url)
        .send()
        .await
        .with_context(|| format!("Failed to download {}", asset.download_url))?;
    if !resp.status().is_success() {
        bail!("Download server returned HTTP {}", resp.status());
    }

    let total_bytes = resp.content_length().unwrap_or(asset.size);
    let mut stream = resp.bytes_stream();
    // `create_new` refuses to write through a file or symlink that appeared after the cleanup above.
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part_path)
        .await
        .with_context(|| format!("Failed to create {}", part_path.display()))?;

    let mut hasher = Sha256::new();
    let mut downloaded_bytes: u64 = 0;
    let started_at = Instant::now();
    let mut last_emit = Instant::now() - Duration::from_secs(1);

    loop {
        let next_chunk = tokio::select! {
            _ = cancel.cancelled() => {
                drop(file);
                let _ = tokio::fs::remove_file(&part_path).await;
                bail!("Update download cancelled");
            }
            chunk = stream.next() => chunk,
        };

        let Some(chunk_res) = next_chunk else {
            break;
        };

        let chunk = match chunk_res {
            Ok(c) => c,
            Err(e) => {
                drop(file);
                let _ = tokio::fs::remove_file(&part_path).await;
                return Err(anyhow!("Download interrupted: {e}"));
            }
        };

        if let Err(e) = file.write_all(&chunk).await {
            drop(file);
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err(anyhow!("Failed writing update file: {e}"));
        }

        hasher.update(&chunk);
        downloaded_bytes = downloaded_bytes.saturating_add(chunk.len() as u64);

        if last_emit.elapsed() >= Duration::from_millis(100) {
            last_emit = Instant::now();
            on_progress(build_progress(
                downloaded_bytes,
                total_bytes,
                started_at.elapsed().as_secs_f64(),
            ));
        }
    }

    if let Err(e) = file.flush().await {
        drop(file);
        let _ = tokio::fs::remove_file(&part_path).await;
        return Err(anyhow!("Failed flushing update file: {e}"));
    }
    drop(file);

    on_progress(build_progress(
        downloaded_bytes,
        total_bytes.max(downloaded_bytes),
        started_at.elapsed().as_secs_f64(),
    ));

    let sha256_hex = bytes_to_hex(hasher.finalize().as_slice());
    if !sha256_hex.eq_ignore_ascii_case(&expected_sha) {
        let _ = tokio::fs::remove_file(&part_path).await;
        bail!(
            "SHA-256 verification failed for {}: expected {}, got {}",
            safe_name,
            expected_sha,
            sha256_hex
        );
    }

    if final_path.exists() {
        let _ = tokio::fs::remove_file(&final_path).await;
    }
    tokio::fs::rename(&part_path, &final_path)
        .await
        .with_context(|| format!("Failed finalizing update at {}", final_path.display()))?;

    let downloaded = DownloadedUpdate {
        version: release.version.clone(),
        tag_name: release.tag_name.clone(),
        asset_name: safe_name.to_string(),
        file_path: final_path,
        sha256_hex,
        sha256_verified: true,
        install_kind,
    };
    // The digest above covers the bytes received; this covers the bytes that reached the disk.
    let check = downloaded.clone();
    let on_disk = tokio::task::spawn_blocking(move || verify_downloaded_update(&check))
        .await
        .context("Update verification task failed")?;
    if let Err(e) = on_disk {
        let _ = tokio::fs::remove_file(&downloaded.file_path).await;
        return Err(e);
    }
    Ok(downloaded)
}

/// Streams the selected desktop update asset to `dest_dir`, verifies it against the release's
/// SHA-256 manifest (failing if there is none), and supports cancellation.
pub async fn download_update_asset(
    release: &ReleaseInfo,
    dest_dir: &Path,
    cancel: CancellationToken,
    on_progress: impl Fn(UpdateDownloadProgress) + Send + 'static,
) -> Result<DownloadedUpdate> {
    if cancel.is_cancelled() {
        bail!("Update download cancelled");
    }
    if let Some(command) = system_package_update_command() {
        bail!("Glyph was installed as a system package. Update it with: {command}");
    }
    let (asset, install_kind) = select_desktop_update_asset(release).ok_or_else(|| {
        anyhow!(
            "No compatible update binary found in {} for {}",
            release.tag_name,
            std::env::consts::OS
        )
    })?;
    prune_sibling_update_dirs(dest_dir);
    download_named_release_asset(release, &asset, install_kind, dest_dir, cancel, on_progress).await
}

fn build_progress(
    downloaded_bytes: u64,
    total_bytes: u64,
    elapsed_secs: f64,
) -> UpdateDownloadProgress {
    let percent = downloaded_bytes
        .saturating_mul(100)
        .checked_div(total_bytes)
        .map_or(0, |v| v.min(100) as u8);
    let bytes_per_sec = if elapsed_secs > 0.05 {
        downloaded_bytes as f64 / elapsed_secs
    } else {
        0.0
    };
    UpdateDownloadProgress {
        downloaded_bytes,
        total_bytes,
        percent,
        bytes_per_sec,
    }
}

/// Launches the platform-specific detached installer/replacer for a downloaded update.
///
/// The file on disk is re-hashed first, and the install location is probed for write access
/// where a helper will replace files after the app quits, so those failures are reported while
/// there is still a window to show them in. A helper that fails later leaves a message for
/// [`take_last_update_failure`].
pub fn launch_update_installer(downloaded: &DownloadedUpdate) -> Result<()> {
    verify_downloaded_update(downloaded)?;
    if let Some(marker) = update_failure_marker_path() {
        let _ = std::fs::remove_file(marker);
    }
    #[cfg(target_os = "windows")]
    {
        launch_windows_updater(downloaded)
    }
    #[cfg(target_os = "linux")]
    {
        launch_linux_updater(downloaded)
    }
    #[cfg(target_os = "macos")]
    {
        launch_macos_updater(downloaded)
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        let _ = downloaded;
        bail!("In-app self-update is not supported on this operating system")
    }
}

#[cfg(target_os = "windows")]
const WIN_CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
#[cfg(target_os = "windows")]
const WIN_CREATE_NO_WINDOW_NEW_GROUP: u32 = 0x0800_0200;

#[cfg(target_os = "windows")]
fn launch_windows_updater(downloaded: &DownloadedUpdate) -> Result<()> {
    use std::os::windows::process::CommandExt;

    if !downloaded.file_path.exists() {
        bail!(
            "Downloaded update package does not exist at {}",
            downloaded.file_path.display()
        );
    }

    if downloaded.install_kind == UpdateInstallKind::WindowsInstaller {
        std::process::Command::new(&downloaded.file_path)
            .args(["/S", "--updated", "--force-run"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(WIN_CREATE_NEW_PROCESS_GROUP)
            .spawn()
            .with_context(|| {
                format!(
                    "Failed launching Windows NSIS installer at {}",
                    downloaded.file_path.display()
                )
            })?;
        return Ok(());
    }

    let mode = match downloaded.install_kind {
        UpdateInstallKind::WindowsStandalone => "standalone",
        UpdateInstallKind::WindowsZipBundle => "zip",
        _ => bail!("Unsupported update package type for Windows"),
    };

    let current_exe = std::env::current_exe().context("Cannot locate current executable")?;
    if let Some(dir) = current_exe.parent() {
        ensure_dir_writable(dir, "Glyph")?;
    }
    // A fresh name per run: the helper deletes itself when it finishes.
    let script_path = std::env::temp_dir().join(format!(
        "glyph-apply-update-{}.ps1",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::write(&script_path, WINDOWS_UPDATE_HELPER_PS1)
        .with_context(|| format!("Failed writing updater helper {}", script_path.display()))?;

    let mut cmd = std::process::Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
        .arg(&script_path)
        .arg("-OldPid")
        .arg(std::process::id().to_string())
        .arg("-SourcePath")
        .arg(&downloaded.file_path)
        .arg("-TargetExe")
        .arg(&current_exe)
        .arg("-Mode")
        .arg(mode);
    if let Some(marker) = update_failure_marker_path() {
        cmd.arg("-ErrorFile").arg(marker);
    }
    let spawned = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(WIN_CREATE_NO_WINDOW_NEW_GROUP)
        .spawn();
    if let Err(e) = spawned {
        let _ = std::fs::remove_file(&script_path);
        return Err(anyhow!(
            "Failed launching the Windows update helper (PowerShell): {e}. Glyph was not changed; download the update manually from the release page."
        ));
    }
    Ok(())
}

/// Replaces the running executable after the app exits. On any failure it records the reason in
/// `-ErrorFile`, leaves the previous version in place and starts it again, so the user is not
/// left with an app that silently never comes back. `-NoRelaunch` exists for tests.
#[cfg(target_os = "windows")]
const WINDOWS_UPDATE_HELPER_PS1: &str = r#"param(
  [int]$OldPid,
  [string]$SourcePath,
  [string]$TargetExe,
  [string]$Mode,
  [string]$ErrorFile = '',
  [switch]$NoRelaunch
)
$ErrorActionPreference = 'Stop'
$logDir = Join-Path $env:USERPROFILE '.glyph'
$logFile = Join-Path $logDir 'updater.log'
function Write-UpdaterLog([string]$msg) {
  try {
    if (-not (Test-Path -LiteralPath $logDir)) {
      New-Item -ItemType Directory -Force -Path $logDir | Out-Null
    }
    $ts = Get-Date -Format 'yyyy-MM-dd HH:mm:ss'
    Add-Content -LiteralPath $logFile -Value "[$ts] $msg" -ErrorAction SilentlyContinue
  } catch {}
}
function Copy-WithRetry([string]$Src, [string]$Dst) {
  $bak = "$Dst.bak"
  if (Test-Path -LiteralPath $Dst) {
    for ($i = 0; $i -lt 20; $i++) {
      try {
        Move-Item -LiteralPath $Dst -Destination $bak -Force
        break
      } catch {
        Start-Sleep -Milliseconds 250
      }
    }
  }
  try {
    Copy-Item -LiteralPath $Src -Destination $Dst -Force
    Remove-Item -LiteralPath $bak -Force -ErrorAction SilentlyContinue
  } catch {
    if ((Test-Path -LiteralPath $bak) -and -not (Test-Path -LiteralPath $Dst)) {
      Move-Item -LiteralPath $bak -Destination $Dst -Force -ErrorAction SilentlyContinue
    }
    throw
  }
}
function Write-UpdateNote([string]$msg) {
  Write-UpdaterLog $msg
  if (-not $ErrorFile) { return }
  try {
    $errDir = Split-Path -Parent $ErrorFile
    if ($errDir -and -not (Test-Path -LiteralPath $errDir)) {
      New-Item -ItemType Directory -Force -Path $errDir | Out-Null
    }
    Set-Content -LiteralPath $ErrorFile -Value $msg -Encoding UTF8
  } catch {}
}
function Replace-Sibling([string]$Src, [string]$Dst) {
  $old = "$Dst.old"
  Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue
  if (Test-Path -LiteralPath $Dst) {
    try { Move-Item -LiteralPath $Dst -Destination $old -Force } catch {}
  }
  try {
    Copy-Item -LiteralPath $Src -Destination $Dst -Force
  } catch {
    if ((Test-Path -LiteralPath $old) -and -not (Test-Path -LiteralPath $Dst)) {
      Move-Item -LiteralPath $old -Destination $Dst -Force -ErrorAction SilentlyContinue
    }
    throw
  }
}
$failed = $false
try {
  for ($i = 0; $i -lt 60; $i++) {
    if (-not (Get-Process -Id $OldPid -ErrorAction SilentlyContinue)) { break }
    Start-Sleep -Milliseconds 250
  }
  Start-Sleep -Milliseconds 300
  if ($Mode -eq 'standalone') {
    Copy-WithRetry -Src $SourcePath -Dst $TargetExe
    Remove-Item -LiteralPath $SourcePath -Force -ErrorAction SilentlyContinue
  } elseif ($Mode -eq 'zip') {
    $stage = Join-Path ([System.IO.Path]::GetTempPath()) ("glyph-upd-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Force -Path $stage | Out-Null
    try {
      Expand-Archive -LiteralPath $SourcePath -DestinationPath $stage -Force
      $newExe = Get-ChildItem -LiteralPath $stage -Recurse -Filter 'Glyph.exe' | Select-Object -First 1
      if (-not $newExe) {
        $newExe = Get-ChildItem -LiteralPath $stage -Recurse -Filter 'glyph-desktop.exe' | Select-Object -First 1
      }
      if (-not $newExe) { throw 'Glyph executable missing in update zip' }
      Copy-WithRetry -Src $newExe.FullName -Dst $TargetExe
      $targetDir = Split-Path -Parent $TargetExe
      $skipped = @()
      $targetMcp = Join-Path $targetDir 'glyph-mcp.exe'
      $newMcp = Get-ChildItem -LiteralPath $stage -Recurse -Filter 'glyph-mcp.exe' | Select-Object -First 1
      if ($newMcp -and (Test-Path -LiteralPath $targetMcp)) {
        try { Replace-Sibling -Src $newMcp.FullName -Dst $targetMcp } catch { $skipped += 'glyph-mcp.exe' }
      }
      $targetCli = Join-Path $targetDir 'glyph-cli.exe'
      $newCli = Get-ChildItem -LiteralPath $stage -Recurse -Filter 'glyph-cli.exe' | Select-Object -First 1
      if ($newCli) {
        try { Replace-Sibling -Src $newCli.FullName -Dst $targetCli } catch { $skipped += 'glyph-cli.exe' }
      }
      if ($skipped.Count -gt 0) {
        Write-UpdateNote ("Glyph was updated, but these files could not be replaced and are still the previous version: " + ($skipped -join ', ') + ". Close any program using them and update again.")
      }
      Remove-Item -LiteralPath $SourcePath -Force -ErrorAction SilentlyContinue
    } finally {
      Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
    }
  } else {
    throw "Unknown update mode '$Mode'"
  }
} catch {
  $failed = $true
  Write-UpdateNote "The update could not be installed: $($_.Exception.Message) Glyph was left on the previous version."
}
if (-not $NoRelaunch -and (Test-Path -LiteralPath $TargetExe)) {
  try { Start-Process -FilePath $TargetExe } catch { Write-UpdaterLog "Relaunch failed: $($_.Exception.Message)" }
}
Remove-Item -LiteralPath $PSCommandPath -Force -ErrorAction SilentlyContinue
if ($failed) { exit 1 }
exit 0
"#;

/// Arguments: old PID, downloaded AppImage, installed AppImage, failure-note file (may be empty).
/// A failed replacement keeps the download, records why, and restarts the previous version.
/// `GLYPH_UPDATER_NO_RELAUNCH` exists for tests.
#[cfg(any(target_os = "linux", all(test, unix)))]
const LINUX_APPIMAGE_UPDATE_SCRIPT: &str = r#"
PID="$1"; SRC="$2"; TARGET="$3"; ERRFILE="$4"
note() {
  if [ -n "$ERRFILE" ]; then
    mkdir -p "$(dirname "$ERRFILE")" 2>/dev/null
    printf '%s\n' "$1" > "$ERRFILE" 2>/dev/null
  fi
}
i=0
while [ "$i" -lt 60 ] && kill -0 "$PID" 2>/dev/null; do
  sleep 0.25
  i=$((i + 1))
done
STATUS=0
if cp -f "$SRC" "$TARGET.new" && chmod +x "$TARGET.new" && mv -f "$TARGET.new" "$TARGET"; then
  rm -f "$SRC"
else
  rm -f "$TARGET.new"
  note "The update could not be installed: $TARGET could not be replaced. Glyph was left on the previous version; the download is at $SRC."
  STATUS=1
fi
if [ -z "$GLYPH_UPDATER_NO_RELAUNCH" ]; then
  nohup "$TARGET" >/dev/null 2>&1 &
fi
exit "$STATUS"
"#;

/// Arguments: old PID, downloaded tarball, installed `glyph-desktop`, failure-note file (may be
/// empty). Nothing is deleted unless the main binary was replaced; any failure is recorded and
/// the installed binary is started again either way.
#[cfg(any(target_os = "linux", all(test, unix)))]
const LINUX_TARBALL_UPDATE_SCRIPT: &str = r#"
PID="$1"; SRC="$2"; TARGET="$3"; ERRFILE="$4"
note() {
  if [ -n "$ERRFILE" ]; then
    mkdir -p "$(dirname "$ERRFILE")" 2>/dev/null
    printf '%s\n' "$1" > "$ERRFILE" 2>/dev/null
  fi
}
replace() {
  if cp -f "$1" "$2.new" && chmod +x "$2.new" && mv -f "$2.new" "$2"; then
    return 0
  fi
  rm -f "$2.new"
  return 1
}
relaunch() {
  if [ -z "$GLYPH_UPDATER_NO_RELAUNCH" ]; then
    nohup "$TARGET" >/dev/null 2>&1 &
  fi
}
give_up() {
  note "The update could not be installed: $1. Glyph was left on the previous version; the download is at $SRC."
  if [ -n "$STAGE" ]; then rm -rf "$STAGE"; fi
  relaunch
  exit 1
}
i=0
while [ "$i" -lt 60 ] && kill -0 "$PID" 2>/dev/null; do
  sleep 0.25
  i=$((i + 1))
done
STAGE="$(mktemp -d)" || { STAGE=""; give_up "no staging directory could be created"; }
tar -xzf "$SRC" -C "$STAGE" || give_up "the package could not be unpacked"
NEW_BIN="$(find "$STAGE" -name 'glyph-desktop' -type f | head -n 1)"
[ -n "$NEW_BIN" ] || give_up "the package does not contain glyph-desktop"
replace "$NEW_BIN" "$TARGET" || give_up "$TARGET could not be replaced"
TARGET_DIR="$(dirname "$TARGET")"
SKIPPED=""
NEW_MCP="$(find "$STAGE" -name 'glyph-mcp' -type f | head -n 1)"
if [ -n "$NEW_MCP" ] && [ -e "$TARGET_DIR/glyph-mcp" ]; then
  replace "$NEW_MCP" "$TARGET_DIR/glyph-mcp" || SKIPPED="$SKIPPED glyph-mcp"
fi
NEW_CLI="$(find "$STAGE" -name 'glyph-cli' -type f | head -n 1)"
if [ -n "$NEW_CLI" ]; then
  replace "$NEW_CLI" "$TARGET_DIR/glyph-cli" || SKIPPED="$SKIPPED glyph-cli"
fi
if [ -n "$SKIPPED" ]; then
  note "Glyph was updated, but these files could not be replaced and are still the previous version:$SKIPPED."
fi
rm -rf "$STAGE" "$SRC"
relaunch
exit 0
"#;

#[cfg(target_os = "linux")]
fn launch_linux_updater(downloaded: &DownloadedUpdate) -> Result<()> {
    let pid = std::process::id().to_string();
    let marker = update_failure_marker_path().unwrap_or_default();
    match downloaded.install_kind {
        UpdateInstallKind::LinuxAppImage => {
            let target = std::env::var_os("APPIMAGE")
                .map(PathBuf::from)
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(std::env::current_exe().context("Cannot locate current executable")?);
            if let Some(dir) = target.parent() {
                ensure_dir_writable(dir, "the Glyph AppImage")?;
            }
            std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(LINUX_APPIMAGE_UPDATE_SCRIPT)
                .arg("glyph-updater")
                .arg(&pid)
                .arg(&downloaded.file_path)
                .arg(&target)
                .arg(&marker)
                .spawn()
                .context("Failed spawning Linux AppImage updater")?;
        }
        UpdateInstallKind::LinuxTarball => {
            let target = std::env::current_exe().context("Cannot locate current executable")?;
            if let Some(dir) = target.parent() {
                ensure_dir_writable(dir, "Glyph")?;
            }
            std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(LINUX_TARBALL_UPDATE_SCRIPT)
                .arg("glyph-updater")
                .arg(&pid)
                .arg(&downloaded.file_path)
                .arg(&target)
                .arg(&marker)
                .spawn()
                .context("Failed spawning Linux tarball updater")?;
        }
        _ => bail!("Unsupported update package type for Linux"),
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn find_macos_app_bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    exe.ancestors()
        .find(|p| p.extension().is_some_and(|e| e == "app"))
        .map(Path::to_path_buf)
}

#[cfg(target_os = "macos")]
fn is_dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".glyph-write-probe-{}", std::process::id()));
    match std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

#[cfg(target_os = "macos")]
fn launch_macos_updater(downloaded: &DownloadedUpdate) -> Result<()> {
    match downloaded.install_kind {
        UpdateInstallKind::MacOsAppZip => {
            if let Some(app_bundle) = find_macos_app_bundle() {
                let parent_ok = app_bundle.parent().is_some_and(is_dir_writable);
                if parent_ok {
                    let pid = std::process::id().to_string();
                    let script = r#"
PID="$1"; SRC="$2"; APP="$3"; ERRFILE="$4"
note() {
  if [ -n "$ERRFILE" ]; then
    mkdir -p "$(dirname "$ERRFILE")" 2>/dev/null
    printf '%s\n' "$1" > "$ERRFILE" 2>/dev/null
  fi
}
i=0
while [ "$i" -lt 60 ] && kill -0 "$PID" 2>/dev/null; do
  sleep 0.25
  i=$((i + 1))
done
INSTALLED=0
STAGE="$(mktemp -d)"
if [ -n "$STAGE" ] && ditto -xk "$SRC" "$STAGE"; then
  NEW_APP="$(find "$STAGE" -maxdepth 2 -name '*.app' -type d | head -n 1)"
  if [ -n "$NEW_APP" ]; then
    BAK="$APP.bak"
    rm -rf "$BAK"
    if mv "$APP" "$BAK"; then
      if mv "$NEW_APP" "$APP"; then
        rm -rf "$BAK"
        xattr -dr com.apple.quarantine "$APP" 2>/dev/null || true
        INSTALLED=1
      else
        mv "$BAK" "$APP" 2>/dev/null || true
      fi
    fi
  fi
fi
if [ -n "$STAGE" ]; then rm -rf "$STAGE"; fi
if [ "$INSTALLED" = 1 ]; then
  rm -f "$SRC"
else
  note "The update could not be installed: $APP could not be replaced. Glyph was left on the previous version; the download is at $SRC."
fi
open -n "$APP"
"#;
                    std::process::Command::new("/bin/sh")
                        .arg("-c")
                        .arg(script)
                        .arg("glyph-updater")
                        .arg(&pid)
                        .arg(&downloaded.file_path)
                        .arg(&app_bundle)
                        .arg(update_failure_marker_path().unwrap_or_default())
                        .spawn()
                        .context("Failed spawning macOS app bundle updater")?;
                    return Ok(());
                }
            }
            std::process::Command::new("open")
                .arg("-R")
                .arg(&downloaded.file_path)
                .spawn()
                .context("Failed revealing downloaded macOS update archive")?;
        }
        UpdateInstallKind::MacOsDmgOpen => {
            std::process::Command::new("open")
                .arg(&downloaded.file_path)
                .spawn()
                .context("Failed opening macOS disk image")?;
        }
        _ => bail!("Unsupported update package type for macOS"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_packaged_copy_reports_a_package_update_command() {
        let dir = std::env::temp_dir().join(format!("glyph-pkg-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("update-command");
        let packaged = Path::new("/usr/bin/glyph-desktop");
        assert_eq!(package_update_command(packaged, &file), None);

        std::fs::write(&file, "sudo apt install glyph-ssh\n").unwrap();
        assert_eq!(
            package_update_command(packaged, &file).as_deref(),
            Some("sudo apt install glyph-ssh")
        );
        for other in [
            "/home/me/.local/bin/glyph-desktop",
            "/usr/local/bin/glyph-cli",
            "glyph-cli",
        ] {
            assert_eq!(package_update_command(Path::new(other), &file), None);
        }

        std::fs::write(&file, "\n").unwrap();
        assert_eq!(package_update_command(packaged, &file), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn sample_release_assets() -> Vec<ReleaseAsset> {
        vec![
            ReleaseAsset {
                name: "Glyph-Setup-3.0.0.exe".into(),
                download_url: "https://example.invalid/Glyph-Setup-3.0.0.exe".into(),
                size: 1000,
            },
            ReleaseAsset {
                name: "Glyph-v3.0.0-windows-x64.exe".into(),
                download_url: "https://example.invalid/Glyph-v3.0.0-windows-x64.exe".into(),
                size: 900,
            },
            ReleaseAsset {
                name: "Glyph-v3.0.0-windows-x64.zip".into(),
                download_url: "https://example.invalid/Glyph-v3.0.0-windows-x64.zip".into(),
                size: 800,
            },
            ReleaseAsset {
                name: "Glyph-v3.0.0-macos-universal.dmg".into(),
                download_url: "https://example.invalid/Glyph-v3.0.0-macos-universal.dmg".into(),
                size: 1100,
            },
            ReleaseAsset {
                name: "Glyph-v3.0.0-macos-universal.zip".into(),
                download_url: "https://example.invalid/Glyph-v3.0.0-macos-universal.zip".into(),
                size: 1050,
            },
            ReleaseAsset {
                name: "Glyph-v3.0.0-linux-x64.AppImage".into(),
                download_url: "https://example.invalid/Glyph-v3.0.0-linux-x64.AppImage".into(),
                size: 950,
            },
            ReleaseAsset {
                name: "Glyph-v3.0.0-linux-x64.tar.gz".into(),
                download_url: "https://example.invalid/Glyph-v3.0.0-linux-x64.tar.gz".into(),
                size: 920,
            },
        ]
    }

    #[test]
    fn semver_comparison_handles_prerelease_and_v_prefix() {
        assert!(is_newer_version("3.0.0-alpha.1", "v3.0.0"));
        assert!(is_newer_version("3.0.0-alpha.1", "v3.0.0-alpha.2"));
        assert!(is_newer_version("v2.7.6", "3.0.0"));
        assert!(!is_newer_version("3.0.0", "v3.0.0-alpha.9"));
        assert!(!is_newer_version("v2.7.6", "2.7.6"));
    }

    #[test]
    fn semver_prerelease_orders_numerically_and_build_metadata_is_ignored() {
        // The precedence chain from semver.org item 11.
        let chain = [
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
        ];
        for (i, older) in chain.iter().enumerate() {
            for (j, newer) in chain.iter().enumerate() {
                assert_eq!(
                    is_newer_version(older, newer),
                    j > i,
                    "is_newer_version({older}, {newer})"
                );
            }
        }
        assert!(is_newer_version("3.1.0-alpha.9", "v3.1.0-alpha.10"));
        assert!(!is_newer_version("3.1.0-alpha.10", "3.1.0-alpha.9"));
        assert!(is_newer_version("3.1.0-rc.9", "3.1.0-rc.10"));
        assert!(is_newer_version(
            "3.1.0-alpha.99999999999999999999998",
            "3.1.0-alpha.99999999999999999999999"
        ));

        // Build metadata parses and never changes precedence.
        assert!(is_newer_version("3.0.3+1", "3.0.4"));
        assert!(is_newer_version("3.0.3", "v3.0.4+build.7"));
        assert!(is_newer_version("3.0.3-rc.1+abc", "3.0.3+def-ghi"));
        assert!(!is_newer_version("3.0.3+1", "3.0.3+2"));
        assert!(!is_newer_version("3.0.3", "3.0.3+2"));
        assert!(!is_newer_version("3.0.3+2", "3.0.3"));

        assert!(!is_newer_version("3.0.3", "garbage"));
        assert!(!is_newer_version("3.0.3", "3.0.4-"));
        assert!(!is_newer_version("3.0.3", "3.0.4-rc..1"));
    }

    fn sample_downloaded(file_path: PathBuf, payload: &[u8]) -> DownloadedUpdate {
        DownloadedUpdate {
            version: "v3.0.0".into(),
            tag_name: "v3.0.0".into(),
            asset_name: "Glyph-v3.0.0-windows-x64.exe".into(),
            file_path,
            sha256_hex: bytes_to_hex(Sha256::digest(payload).as_slice()),
            sha256_verified: true,
            install_kind: UpdateInstallKind::WindowsStandalone,
        }
    }

    #[test]
    fn install_refuses_a_file_that_changed_after_it_was_verified() {
        let dir = std::env::temp_dir().join(format!("glyph-upd-verify-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("Glyph-v3.0.0-windows-x64.exe");
        std::fs::write(&file, b"release payload").unwrap();
        let dl = sample_downloaded(file.clone(), b"release payload");
        verify_downloaded_update(&dl).unwrap();

        // Same length, different bytes: only a hash of the file on disk can notice.
        std::fs::write(&file, b"RELEASE PAYLOAD").unwrap();
        let err = verify_downloaded_update(&dl).unwrap_err().to_string();
        assert!(err.contains("changed on disk"), "{err}");
        // The installer entry point performs the same check before it starts anything.
        let err = launch_update_installer(&dl).unwrap_err().to_string();
        assert!(err.contains("changed on disk"), "{err}");

        let mut unverified = sample_downloaded(file.clone(), b"RELEASE PAYLOAD");
        unverified.sha256_verified = false;
        assert!(verify_downloaded_update(&unverified).is_err());
        assert!(launch_update_installer(&unverified).is_err());

        std::fs::remove_file(&file).unwrap();
        assert!(verify_downloaded_update(&dl).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn private_staging_dirs_are_new_empty_and_unique() {
        let a = create_private_staging_dir().unwrap();
        let b = create_private_staging_dir().unwrap();
        assert_ne!(a, b);
        for dir in [&a, &b] {
            assert!(dir.is_dir());
            assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(dir).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o700);
            }
        }
        let _ = std::fs::remove_dir(&a);
        let _ = std::fs::remove_dir(&b);
    }

    #[test]
    fn stale_update_downloads_are_pruned_only_inside_an_updates_folder() {
        let root = std::env::temp_dir().join(format!("glyph-upd-prune-{}", uuid::Uuid::new_v4()));
        let updates = root.join("updates");
        let old = updates.join("v3.0.1");
        let current = updates.join("v3.0.2");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&current).unwrap();
        std::fs::write(old.join("Glyph-Setup-3.0.1.exe"), b"old").unwrap();
        std::fs::write(current.join("keep.part"), b"cur").unwrap();
        prune_sibling_update_dirs(&current);
        assert!(!old.exists());
        assert!(current.join("keep.part").exists());

        let other = root.join("elsewhere");
        let sibling = other.join("sibling");
        let dest = other.join("dest");
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        prune_sibling_update_dirs(&dest);
        assert!(sibling.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parses_sha256_entries_with_spaces_or_binary_star() {
        let h1 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let h2 = "FEDCBA9876543210FEDCBA9876543210FEDCBA9876543210FEDCBA9876543210";
        let txt = format!(
            "# comment\n{h1}  Glyph-Setup-3.0.0.exe\n{h2} *dist/Glyph-v3.0.0-windows-x64.zip\n"
        );
        assert_eq!(
            parse_sha256_for_asset(&txt, "Glyph-Setup-3.0.0.exe").as_deref(),
            Some(h1)
        );
        assert_eq!(
            parse_sha256_for_asset(&txt, "Glyph-v3.0.0-windows-x64.zip").as_deref(),
            Some(&h2.to_ascii_lowercase()[..])
        );
        assert_eq!(parse_sha256_for_asset(&txt, "missing.exe"), None);
    }

    #[test]
    fn asset_selection_covers_all_platforms_and_modes() {
        let assets = sample_release_assets();
        assert_eq!(
            select_desktop_update_asset_for(&assets, "windows", true, true, false, false)
                .map(|(a, k)| (a.name, k)),
            Some((
                "Glyph-Setup-3.0.0.exe".into(),
                UpdateInstallKind::WindowsInstaller
            ))
        );
        assert_eq!(
            select_desktop_update_asset_for(&assets, "windows", false, true, false, false)
                .map(|(a, k)| (a.name, k)),
            Some((
                "Glyph-v3.0.0-windows-x64.zip".into(),
                UpdateInstallKind::WindowsZipBundle
            ))
        );
        assert_eq!(
            select_desktop_update_asset_for(&assets, "windows", false, false, false, false)
                .map(|(a, k)| (a.name, k)),
            Some((
                "Glyph-v3.0.0-windows-x64.exe".into(),
                UpdateInstallKind::WindowsStandalone
            ))
        );
        assert_eq!(
            select_desktop_update_asset_for(&assets, "macos", false, false, false, true)
                .map(|(a, k)| (a.name, k)),
            Some((
                "Glyph-v3.0.0-macos-universal.zip".into(),
                UpdateInstallKind::MacOsAppZip
            ))
        );
        assert_eq!(
            select_desktop_update_asset_for(&assets, "macos", false, false, false, false)
                .map(|(a, k)| (a.name, k)),
            Some((
                "Glyph-v3.0.0-macos-universal.dmg".into(),
                UpdateInstallKind::MacOsDmgOpen
            ))
        );
        assert_eq!(
            select_desktop_update_asset_for(&assets, "linux", false, false, true, false)
                .map(|(a, k)| (a.name, k)),
            Some((
                "Glyph-v3.0.0-linux-x64.AppImage".into(),
                UpdateInstallKind::LinuxAppImage
            ))
        );
        assert_eq!(
            select_desktop_update_asset_for(&assets, "linux", false, false, false, false)
                .map(|(a, k)| (a.name, k)),
            Some((
                "Glyph-v3.0.0-linux-x64.tar.gz".into(),
                UpdateInstallKind::LinuxTarball
            ))
        );
    }

    #[test]
    fn cli_asset_selection_prefers_cli_tarballs_without_desktop_collision() {
        let mut assets = sample_release_assets();
        assets.push(ReleaseAsset {
            name: "Glyph-v3.0.3-linux-x64-cli.tar.gz".into(),
            download_url: "https://example.invalid/Glyph-v3.0.3-linux-x64-cli.tar.gz".into(),
            size: 300,
        });
        assets.push(ReleaseAsset {
            name: "Glyph-v3.0.3-macos-universal-cli.tar.gz".into(),
            download_url: "https://example.invalid/Glyph-v3.0.3-macos-universal-cli.tar.gz".into(),
            size: 350,
        });
        assets.push(ReleaseAsset {
            name: "Glyph-v3.0.3-windows-x64-cli.exe".into(),
            download_url: "https://example.invalid/Glyph-v3.0.3-windows-x64-cli.exe".into(),
            size: 280,
        });

        assert_eq!(
            select_cli_update_asset_for(&assets, "linux").map(|a| a.name),
            Some("Glyph-v3.0.3-linux-x64-cli.tar.gz".into())
        );
        assert_eq!(
            select_cli_update_asset_for(&assets, "macos").map(|a| a.name),
            Some("Glyph-v3.0.3-macos-universal-cli.tar.gz".into())
        );
        assert_eq!(
            select_cli_update_asset_for(&assets, "windows").map(|a| a.name),
            Some("Glyph-v3.0.3-windows-x64-cli.exe".into())
        );
        // Desktop selector must still pick the full GUI standalone exe on Windows, never `-cli.exe`.
        assert_eq!(
            select_desktop_update_asset_for(&assets, "windows", false, false, false, false)
                .map(|(a, k)| (a.name, k)),
            Some((
                "Glyph-v3.0.0-windows-x64.exe".into(),
                UpdateInstallKind::WindowsStandalone
            ))
        );
        // Desktop selector must still pick the full GUI tarball on Linux, never `-cli.tar.gz`.
        assert_eq!(
            select_desktop_update_asset_for(&assets, "linux", false, false, false, false)
                .map(|(a, k)| (a.name, k)),
            Some((
                "Glyph-v3.0.0-linux-x64.tar.gz".into(),
                UpdateInstallKind::LinuxTarball
            ))
        );
    }

    async fn spawn_mock_release_server(
        payload: Vec<u8>,
        checksums_override: Option<String>,
        slow_chunks: bool,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let sha_hex = checksums_override.unwrap_or_else(|| {
            let d = bytes_to_hex(Sha256::digest(&payload).as_slice());
            [
                format!("{d}  Glyph-Setup-3.0.0.exe"),
                format!("{d}  Glyph-v3.0.0-windows-x64.exe"),
                format!("{d}  Glyph-v3.0.0-windows-x64.zip"),
                format!("{d}  Glyph-v3.0.0-macos-universal.dmg"),
                format!("{d}  Glyph-v3.0.0-macos-universal.zip"),
                format!("{d}  Glyph-v3.0.0-linux-x64.AppImage"),
                format!("{d}  Glyph-v3.0.0-linux-x64.tar.gz"),
            ]
            .join("\n")
        });
        let base_copy = base_url.clone();
        tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let payload_c = payload.clone();
                let sha_c = sha_hex.clone();
                let base_i = base_copy.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    if path == "/repos/TheLunatic1/Glyph/releases/latest" {
                        let json_body = serde_json::json!({
                            "tag_name": "v3.0.0",
                            "html_url": format!("{base_i}/releases/v3.0.0"),
                            "body": "## v3.0.0\n- Pure Rust auto-updater",
                            "published_at": "2026-11-22T00:00:00Z",
                            "assets": [
                                {"name": "SHA256SUMS.txt", "browser_download_url": format!("{base_i}/dl/SHA256SUMS.txt"), "size": sha_c.len()},
                                {"name": "Glyph-Setup-3.0.0.exe", "browser_download_url": format!("{base_i}/dl/Glyph-Setup-3.0.0.exe"), "size": payload_c.len()},
                                {"name": "Glyph-v3.0.0-windows-x64.exe", "browser_download_url": format!("{base_i}/dl/Glyph-v3.0.0-windows-x64.exe"), "size": payload_c.len()},
                                {"name": "Glyph-v3.0.0-windows-x64.zip", "browser_download_url": format!("{base_i}/dl/Glyph-v3.0.0-windows-x64.zip"), "size": payload_c.len()},
                                {"name": "Glyph-v3.0.0-macos-universal.dmg", "browser_download_url": format!("{base_i}/dl/Glyph-v3.0.0-macos-universal.dmg"), "size": payload_c.len()},
                                {"name": "Glyph-v3.0.0-macos-universal.zip", "browser_download_url": format!("{base_i}/dl/Glyph-v3.0.0-macos-universal.zip"), "size": payload_c.len()},
                                {"name": "Glyph-v3.0.0-linux-x64.AppImage", "browser_download_url": format!("{base_i}/dl/Glyph-v3.0.0-linux-x64.AppImage"), "size": payload_c.len()},
                                {"name": "Glyph-v3.0.0-linux-x64.tar.gz", "browser_download_url": format!("{base_i}/dl/Glyph-v3.0.0-linux-x64.tar.gz"), "size": payload_c.len()},
                            ]
                        })
                        .to_string();
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            json_body.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(json_body.as_bytes()).await;
                    } else if path == "/dl/SHA256SUMS.txt" {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            sha_c.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(sha_c.as_bytes()).await;
                    } else if path.starts_with("/dl/") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload_c.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        if slow_chunks {
                            for chunk in payload_c.chunks(8192) {
                                if sock.write_all(chunk).await.is_err() {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(25)).await;
                            }
                        } else {
                            let _ = sock.write_all(&payload_c).await;
                        }
                    }
                });
            }
        });
        base_url
    }

    /// Stands in for both GitHub hosts. The API refuses every request. The pages offer
    /// v3.0.0 unless `pages_work` is false, with a checksum file if `sums` is given.
    async fn spawn_limited_github(pages_work: bool, sums: Option<String>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let path = req.split_whitespace().nth(1).unwrap_or("/");
                let files = "/TheLunatic1/Glyph/releases/download/v3.0.0/";
                let (head, body) = if path.starts_with("/repos/") {
                    let limit = "403 Forbidden\r\nx-ratelimit-remaining: 0\r\nx-ratelimit-reset: 1797759453";
                    (limit, String::new())
                } else if !pages_work {
                    ("503 Service Unavailable", String::new())
                } else if path.ends_with("/releases/latest") {
                    let to = "302 Found\r\nLocation: /TheLunatic1/Glyph/releases/tag/v3.0.0";
                    (to, String::new())
                } else if path.ends_with("/releases/tag/v3.0.0") {
                    ("200 OK", String::new())
                } else if let Some(name) = path.strip_prefix(files) {
                    match (&sums, name) {
                        (Some(s), "SHA256SUMS.txt") => ("200 OK", s.clone()),
                        (Some(_), _) => ("200 OK", "the update".to_string()),
                        (None, _) => ("404 Not Found", String::new()),
                    }
                } else {
                    ("404 Not Found", String::new())
                };
                let reply = format!(
                    "HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
            }
        });
        base
    }

    #[tokio::test]
    async fn a_used_up_api_limit_falls_back_to_the_release_pages() {
        let good = bytes_to_hex(Sha256::digest(b"the update").as_slice());
        let sums = |hash: &str| {
            [
                "Glyph-Setup-3.0.0.exe",
                "Glyph-v3.0.0-windows-x64.exe",
                "*Glyph-v3.0.0-windows-x64.zip",
                "Glyph-v3.0.0-macos-universal.dmg",
                "Glyph-v3.0.0-macos-universal.zip",
                "Glyph-v3.0.0-linux-x64.AppImage",
                "Glyph-v3.0.0-linux-x64.tar.gz",
                "../../evil",
            ]
            .map(|name| format!("{hash}  {name}"))
            .join("\n")
        };
        let base = spawn_limited_github(true, Some(sums(&good))).await;
        let rel = fetch_latest_release_with_fallback(&base, &base, "TheLunatic1/Glyph", None)
            .await
            .unwrap();
        assert_eq!((&*rel.tag_name, &*rel.version), ("v3.0.0", "v3.0.0"));
        assert_eq!(rel.assets.len(), 7, "a path is not a file name");
        assert!(rel.assets.iter().any(|a| a.name.ends_with("x64.zip")));
        assert!(rel.release_notes.contains("/releases/tag/v3.0.0"));

        let tmp = std::env::temp_dir().join(format!("glyph-upd-pages-{}", uuid::Uuid::new_v4()));
        let done = download_update_asset(&rel, &tmp, CancellationToken::new(), |_| {})
            .await
            .unwrap();
        assert_eq!(std::fs::read(&done.file_path).unwrap(), b"the update");
        assert!(done.sha256_verified);

        // The checksum still decides.
        let base = spawn_limited_github(true, Some(sums(&"f".repeat(64)))).await;
        let rel = fetch_latest_release_with_fallback(&base, &base, "TheLunatic1/Glyph", None)
            .await
            .unwrap();
        let err = download_update_asset(&rel, &tmp, CancellationToken::new(), |_| {})
            .await
            .unwrap_err();
        assert!(err.to_string().contains("SHA-256 verification failed"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn release_pages_without_checksums_offer_nothing_to_download() {
        let base = spawn_limited_github(true, None).await;
        let rel =
            fetch_latest_release_with_fallback(&base, &base, "TheLunatic1/Glyph", Some(".apk"))
                .await
                .unwrap();
        assert_eq!(rel.version, "v3.0.0");
        assert!(rel.assets.is_empty() && rel.download_url.is_none());
        assert!(rel.checksums_url.is_none());
    }

    #[tokio::test]
    async fn when_both_ways_fail_the_message_says_when_to_try_again() {
        let base = spawn_limited_github(false, None).await;
        let err = fetch_latest_release_with_fallback(&base, &base, "TheLunatic1/Glyph", None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("too many requests"), "{err}");
        assert!(err.contains("Try again after "), "{err}");

        let plain = api_error_text(reqwest::StatusCode::FORBIDDEN, &Default::default());
        assert_eq!(plain, "GitHub API returned HTTP 403 Forbidden");
    }

    #[tokio::test]
    async fn streaming_download_verifies_sha256_rejects_mismatch_and_cleans_up_cancel() {
        let payload = vec![0x5A_u8; 65_536];
        let base_ok = spawn_mock_release_server(payload.clone(), None, false).await;
        let rel = fetch_latest_release_from_base(&base_ok, "TheLunatic1/Glyph", None)
            .await
            .unwrap();
        assert_eq!(rel.tag_name, "v3.0.0");
        assert!(rel.release_notes.contains("Pure Rust auto-updater"));
        assert!(rel.checksums_url.is_some());

        let tmp = std::env::temp_dir().join(format!("glyph-upd-test-{}", uuid::Uuid::new_v4()));
        let cancel_ok = CancellationToken::new();
        let seen_100 = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen_100_c = std::sync::Arc::clone(&seen_100);
        let dl = download_update_asset(&rel, &tmp, cancel_ok, move |p| {
            if p.percent == 100 {
                seen_100_c.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        })
        .await
        .unwrap();
        assert!(dl.sha256_verified);
        assert!(dl.file_path.exists());
        assert!(seen_100.load(std::sync::atomic::Ordering::Relaxed));

        // Mismatch rejection test
        let bad_hex = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";
        let bad_sums = [
            format!("{bad_hex}  Glyph-Setup-3.0.0.exe"),
            format!("{bad_hex}  Glyph-v3.0.0-windows-x64.exe"),
            format!("{bad_hex}  Glyph-v3.0.0-windows-x64.zip"),
            format!("{bad_hex}  Glyph-v3.0.0-macos-universal.dmg"),
            format!("{bad_hex}  Glyph-v3.0.0-macos-universal.zip"),
            format!("{bad_hex}  Glyph-v3.0.0-linux-x64.AppImage"),
            format!("{bad_hex}  Glyph-v3.0.0-linux-x64.tar.gz"),
        ]
        .join("\n");
        let base_bad = spawn_mock_release_server(payload.clone(), Some(bad_sums), false).await;
        let rel_bad = fetch_latest_release_from_base(&base_bad, "TheLunatic1/Glyph", None)
            .await
            .unwrap();
        let tmp_bad = tmp.join("bad");
        let err_bad = download_update_asset(&rel_bad, &tmp_bad, CancellationToken::new(), |_| {})
            .await
            .unwrap_err();
        assert!(err_bad.to_string().contains("SHA-256 verification failed"));
        assert!(!tmp_bad.join(format!("{}.part", dl.asset_name)).exists());

        // Cancel cleanup test
        let base_slow = spawn_mock_release_server(payload, None, true).await;
        let rel_slow = fetch_latest_release_from_base(&base_slow, "TheLunatic1/Glyph", None)
            .await
            .unwrap();
        let cancel_abort = CancellationToken::new();
        let cancel_trigger = cancel_abort.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            cancel_trigger.cancel();
        });
        let tmp_cancel = tmp.join("cancel");
        let err_cancel = download_update_asset(&rel_slow, &tmp_cancel, cancel_abort, |_| {})
            .await
            .unwrap_err();
        assert!(err_cancel.to_string().contains("cancelled"));
        assert!(!tmp_cancel.join(format!("{}.part", dl.asset_name)).exists());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn download_fails_closed_without_a_usable_checksum_manifest() {
        let payload = vec![0x42_u8; 4096];
        let tmp = std::env::temp_dir().join(format!("glyph-upd-closed-{}", uuid::Uuid::new_v4()));

        // 1. The release lists no SHA256SUMS.txt: refused before any request is made.
        let asset = ReleaseAsset {
            name: "Glyph-v3.0.0-windows-x64.exe".into(),
            download_url: "http://127.0.0.1:9/never-fetched.exe".into(),
            size: 4096,
        };
        let no_manifest = ReleaseInfo {
            tag_name: "v3.0.0".into(),
            version: "v3.0.0".into(),
            html_url: String::new(),
            asset_name: Some(asset.name.clone()),
            download_url: Some(asset.download_url.clone()),
            asset_size: Some(asset.size),
            published_at: None,
            release_notes: String::new(),
            checksums_url: None,
            assets: vec![asset.clone()],
        };
        let dir1 = tmp.join("none");
        let err = download_named_release_asset(
            &no_manifest,
            &asset,
            UpdateInstallKind::WindowsStandalone,
            &dir1,
            CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("no SHA256SUMS.txt"), "{err}");
        assert!(err.contains("will not install"), "{err}");
        assert!(
            !dir1.exists(),
            "nothing may be downloaded without a checksum"
        );

        // 2. The manifest exists but has no line for the asset.
        let other = format!("{}  some-other-file.bin", "ab".repeat(32));
        let base = spawn_mock_release_server(payload.clone(), Some(other), false).await;
        let rel = fetch_latest_release_from_base(&base, "TheLunatic1/Glyph", None)
            .await
            .unwrap();
        let dir2 = tmp.join("no-entry");
        let err = download_update_asset(&rel, &dir2, CancellationToken::new(), |_| {})
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("has no entry for"), "{err}");
        assert!(err.contains("will not install"), "{err}");
        assert!(!dir2.exists());

        // 3. The manifest cannot be fetched.
        let base = spawn_mock_release_server(payload, None, false).await;
        let mut rel = fetch_latest_release_from_base(&base, "TheLunatic1/Glyph", None)
            .await
            .unwrap();
        rel.checksums_url = Some(format!("{base}/gone/SHA256SUMS.txt"));
        let dir3 = tmp.join("unreachable");
        let err = download_update_asset(&rel, &dir3, CancellationToken::new(), |_| {})
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("will not install"), "{err}");
        assert!(!dir3.exists());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(target_os = "windows")]
    fn run_windows_helper(
        dir: &Path,
        src: &Path,
        target: &Path,
        err_file: &Path,
    ) -> (bool, PathBuf) {
        use std::os::windows::process::CommandExt;
        let script = dir.join(format!("helper-{}.ps1", uuid::Uuid::new_v4().simple()));
        std::fs::write(&script, WINDOWS_UPDATE_HELPER_PS1).unwrap();
        let status = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&script)
            .args([
                "-OldPid",
                "2147483646",
                "-Mode",
                "standalone",
                "-NoRelaunch",
            ])
            .arg("-SourcePath")
            .arg(src)
            .arg("-TargetExe")
            .arg(target)
            .arg("-ErrorFile")
            .arg(err_file)
            // Keep the helper's log out of the real profile.
            .env("USERPROFILE", dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(WIN_CREATE_NO_WINDOW_NEW_GROUP)
            .status()
            .unwrap();
        (status.success(), script)
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_helper_replaces_the_binary_or_reports_why_it_could_not() {
        let dir = std::env::temp_dir().join(format!("glyph-ps-apply-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("download.exe");
        let target = dir.join("Glyph.exe");
        let err_file = dir.join("notes").join("last-update-error.txt");

        std::fs::write(&src, b"NEW").unwrap();
        std::fs::write(&target, b"OLD").unwrap();
        let (ok, script) = run_windows_helper(&dir, &src, &target, &err_file);
        assert!(ok);
        assert_eq!(std::fs::read(&target).unwrap(), b"NEW");
        assert!(!src.exists());
        assert!(!err_file.exists());
        assert!(!script.exists(), "the helper should delete itself");

        // The download vanished: the old binary must survive and the reason must be recorded.
        std::fs::write(&target, b"OLD").unwrap();
        let (ok, script) = run_windows_helper(&dir, &src, &target, &err_file);
        assert!(!ok);
        assert_eq!(std::fs::read(&target).unwrap(), b"OLD");
        let note = std::fs::read_to_string(&err_file).unwrap();
        assert!(note.contains("could not be installed"), "{note}");
        assert!(note.contains("previous version"), "{note}");
        assert!(!script.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn run_unix_helper(script: &str, args: &[&PathBuf]) -> bool {
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(script)
            .arg("glyph-updater")
            .arg("2147483646");
        for a in args {
            cmd.arg(a);
        }
        cmd.env("GLYPH_UPDATER_NO_RELAUNCH", "1")
            .status()
            .unwrap()
            .success()
    }

    #[cfg(unix)]
    #[test]
    fn appimage_helper_replaces_the_file_or_reports_why_it_could_not() {
        let dir = std::env::temp_dir().join(format!("glyph-sh-appimage-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("download.AppImage");
        let target = dir.join("Glyph.AppImage");
        let err_file = dir.join("notes").join("last-update-error.txt");

        std::fs::write(&src, b"NEW").unwrap();
        std::fs::write(&target, b"OLD").unwrap();
        assert!(run_unix_helper(
            LINUX_APPIMAGE_UPDATE_SCRIPT,
            &[&src, &target, &err_file]
        ));
        assert_eq!(std::fs::read(&target).unwrap(), b"NEW");
        assert!(!src.exists());
        assert!(!err_file.exists());

        std::fs::write(&target, b"OLD").unwrap();
        assert!(!run_unix_helper(
            LINUX_APPIMAGE_UPDATE_SCRIPT,
            &[&src, &target, &err_file]
        ));
        assert_eq!(std::fs::read(&target).unwrap(), b"OLD");
        let note = std::fs::read_to_string(&err_file).unwrap();
        assert!(note.contains("could not be installed"), "{note}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn tarball_helper_replaces_binaries_or_keeps_the_old_ones_and_the_download() {
        let dir = std::env::temp_dir().join(format!("glyph-sh-tarball-{}", uuid::Uuid::new_v4()));
        let pkg = dir.join("pkg");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(pkg.join("glyph-desktop"), b"NEW").unwrap();
        std::fs::write(pkg.join("glyph-cli"), b"NEWCLI").unwrap();
        let tarball = dir.join("update.tar.gz");
        let packed = std::process::Command::new("tar")
            .arg("-czf")
            .arg(&tarball)
            .arg("-C")
            .arg(&pkg)
            .arg(".")
            .status()
            .unwrap();
        assert!(packed.success());

        let target = bin.join("glyph-desktop");
        let err_file = dir.join("last-update-error.txt");
        std::fs::write(&target, b"OLD").unwrap();
        assert!(run_unix_helper(
            LINUX_TARBALL_UPDATE_SCRIPT,
            &[&tarball, &target, &err_file]
        ));
        assert_eq!(std::fs::read(&target).unwrap(), b"NEW");
        assert_eq!(std::fs::read(bin.join("glyph-cli")).unwrap(), b"NEWCLI");
        assert!(!tarball.exists());
        assert!(!err_file.exists());

        // A package that cannot be unpacked must not cost the user the old binary or the file.
        std::fs::write(&tarball, b"this is not a tarball").unwrap();
        std::fs::write(&target, b"OLD").unwrap();
        assert!(!run_unix_helper(
            LINUX_TARBALL_UPDATE_SCRIPT,
            &[&tarball, &target, &err_file]
        ));
        assert_eq!(std::fs::read(&target).unwrap(), b"OLD");
        assert!(tarball.exists());
        let note = std::fs::read_to_string(&err_file).unwrap();
        assert!(note.contains("could not be unpacked"), "{note}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_powershell_helper_executes_under_create_no_window_new_group() {
        use std::os::windows::process::CommandExt;

        let dir = std::env::temp_dir().join(format!("glyph-ps-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("check.ps1");
        let marker = dir.join("marker.txt");

        std::fs::write(
            &script,
            "param([string]$OutFile)\nSet-Content -LiteralPath $OutFile -Value 'EXECUTED_OK' -NoNewline\n",
        )
        .unwrap();

        let status = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&script)
            .arg("-OutFile")
            .arg(&marker)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(WIN_CREATE_NO_WINDOW_NEW_GROUP)
            .status()
            .unwrap();

        assert!(status.success());
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "EXECUTED_OK");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Runs the helper's own `Replace-Sibling` function (cut out of the script text) and returns
    /// whether it succeeded.
    #[cfg(target_os = "windows")]
    fn run_replace_sibling(dir: &Path, src: &Path, dst: &Path) -> bool {
        use std::os::windows::process::CommandExt;
        let start = WINDOWS_UPDATE_HELPER_PS1
            .find("function Replace-Sibling")
            .expect("Replace-Sibling is defined");
        let len = WINDOWS_UPDATE_HELPER_PS1[start..]
            .find("\n}\n")
            .expect("Replace-Sibling ends")
            + 3;
        let func = &WINDOWS_UPDATE_HELPER_PS1[start..start + len];
        let script = dir.join(format!("sibling-{}.ps1", uuid::Uuid::new_v4().simple()));
        std::fs::write(
            &script,
            format!(
                "param([string]$Src, [string]$Dst)\n$ErrorActionPreference = 'Stop'\n{func}\
                 try {{ Replace-Sibling -Src $Src -Dst $Dst; exit 0 }} catch {{ exit 3 }}\n"
            ),
        )
        .unwrap();
        let status = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"])
            .arg(&script)
            .arg("-Src")
            .arg(src)
            .arg("-Dst")
            .arg(dst)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(WIN_CREATE_NO_WINDOW_NEW_GROUP)
            .status()
            .unwrap();
        status.success()
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_helper_sibling_replace_keeps_the_old_file_when_the_copy_fails() {
        let dir = std::env::temp_dir().join(format!("glyph-ps-sibling-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("new-glyph-mcp.exe");
        let dst = dir.join("glyph-mcp.exe");
        let old = dir.join("glyph-mcp.exe.old");

        std::fs::write(&src, b"NEW").unwrap();
        std::fs::write(&dst, b"OLD").unwrap();
        assert!(run_replace_sibling(&dir, &src, &dst));
        assert_eq!(std::fs::read(&dst).unwrap(), b"NEW");

        // The copy fails (here: the source is gone). The previous file must be put back, as the
        // update note says it is still there.
        std::fs::remove_file(&src).unwrap();
        std::fs::write(&dst, b"OLD").unwrap();
        let _ = std::fs::remove_file(&old);
        assert!(!run_replace_sibling(&dir, &src, &dst));
        assert_eq!(std::fs::read(&dst).unwrap(), b"OLD");
        assert!(!old.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
