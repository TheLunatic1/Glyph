use anyhow::{anyhow, bail, Context, Result};
use directories::{BaseDirs, ProjectDirs};
use flate2::read::GzDecoder;
use glyph_core::mcp_config::{
    auto_install_mcp_client, build_config_snippet, client_format, resolve_mcp_binary_path,
    scan_mcp_clients, McpClientId, McpClientStatus,
};
use glyph_core::ui_prefs::{
    default_install_bin_dir, read_ui_launch_mode, resolve_desktop_binary_path, spawn_desktop_gui,
    write_ui_launch_mode, UiLaunchMode,
};
use glyph_core::updater::{
    create_private_staging_dir, download_named_release_asset, fetch_latest_release,
    is_newer_version, select_cli_update_asset, select_desktop_update_asset_for,
    system_package_update_command, verify_downloaded_update, ReleaseAsset, ReleaseInfo,
    UpdateInstallKind,
};
use glyph_core::zerotier;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use tar::Archive;
use tokio_util::sync::CancellationToken;

pub const GLYPH_REPO: &str = "TheLunatic1/Glyph";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn default_bin_dir() -> PathBuf {
    default_install_bin_dir()
}

fn find_installed_desktop_path() -> Option<PathBuf> {
    resolve_desktop_binary_path()
}

/// A new directory with a random name that only this user can enter. A predictable name under
/// a shared `/tmp` could be created in advance by another local user.
fn temp_update_dir() -> Result<PathBuf> {
    create_private_staging_dir()
}

fn print_progress(label: &str, pct: u8, bytes: u64, total: u64, bps: f64) {
    let mb = bytes as f64 / (1024.0 * 1024.0);
    let tot_mb = total as f64 / (1024.0 * 1024.0);
    let speed = bps / (1024.0 * 1024.0);
    if total > 0 {
        eprint!("\r{label}: {pct:3}% ({mb:.1}/{tot_mb:.1} MB, {speed:.2} MB/s)   ");
    } else {
        eprint!("\r{label}: {mb:.1} MB ({speed:.2} MB/s)   ");
    }
    let _ = io::stderr().flush();
}

async fn download_asset_with_tty_progress(
    release: &ReleaseInfo,
    asset: &ReleaseAsset,
    install_kind: UpdateInstallKind,
    dest_dir: &Path,
) -> Result<glyph_core::updater::DownloadedUpdate> {
    let label = asset.name.clone();
    let dl = download_named_release_asset(
        release,
        asset,
        install_kind,
        dest_dir,
        CancellationToken::new(),
        move |p| {
            print_progress(
                &label,
                p.percent,
                p.downloaded_bytes,
                p.total_bytes,
                p.bytes_per_sec,
            )
        },
    )
    .await?;
    eprintln!();
    if !dl.sha256_verified {
        bail!(
            "{} was not checked against the release's SHA256SUMS.txt; refusing to install it.",
            dl.asset_name
        );
    }
    println!(
        "SHA-256 of {} matches the release checksum file: {}",
        dl.asset_name, dl.sha256_hex
    );
    Ok(dl)
}

/// Re-hashes the downloaded file where it lies on disk, right before its contents are unpacked
/// or copied into place.
fn verify_before_install(dl: &glyph_core::updater::DownloadedUpdate) -> Result<()> {
    verify_downloaded_update(dl).with_context(|| format!("Not installing {}", dl.asset_name))
}

fn confirm_yes(prompt: &str) -> Result<bool> {
    eprint!("{prompt} [y/N]: ");
    io::stderr().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let ans = line.trim().to_ascii_lowercase();
    Ok(ans == "y" || ans == "yes")
}

fn extract_tar_gz_matching<F>(
    archive_path: &Path,
    stage_dir: &Path,
    mut want: F,
) -> Result<Vec<PathBuf>>
where
    F: FnMut(&str) -> bool,
{
    fs::create_dir_all(stage_dir)?;
    let file = fs::File::open(archive_path)
        .with_context(|| format!("Failed opening {}", archive_path.display()))?;
    let gz = GzDecoder::new(file);
    let mut archive = Archive::new(gz);
    let mut extracted = Vec::new();

    for entry in archive.entries()? {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path()?.into_owned();
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !want(fname) {
            continue;
        }
        let out_path = stage_dir.join(fname);
        // The stage directory is new and private; `create_new` also refuses to write through
        // anything already there (a symlink, or a second archive entry with the same name).
        let mut out_file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&out_path)
            .with_context(|| format!("Failed creating {}", out_path.display()))?;
        io::copy(&mut entry, &mut out_file)?;
        out_file.sync_all()?;
        extracted.push(out_path);
    }
    Ok(extracted)
}

fn install_binary_atomic(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let parent = dst.parent().unwrap_or_else(|| Path::new("."));
        let name = dst.file_name().and_then(|s| s.to_str()).unwrap_or("glyph");
        let tmp = parent.join(format!(".{name}.new.{}", std::process::id()));
        fs::copy(src, &tmp)?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
        fs::rename(&tmp, dst)?;
        Ok(())
    }

    #[cfg(windows)]
    {
        if dst.exists() {
            let backup = dst.with_extension(format!("exe.old.{}", std::process::id()));
            let _ = fs::remove_file(&backup);
            fs::rename(dst, &backup).with_context(|| {
                format!(
                    "Cannot move running executable {} aside for upgrade",
                    dst.display()
                )
            })?;
        }
        fs::copy(src, dst)
            .with_context(|| format!("Failed copying binary to {}", dst.display()))?;
        Ok(())
    }
}

#[cfg(windows)]
fn extract_windows_zip_bins(zip_path: &Path, stage_dir: &Path) -> Result<Vec<PathBuf>> {
    fs::create_dir_all(stage_dir)?;
    let status = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-Command"])
        .arg(format!(
            "Expand-Archive -LiteralPath '{}' -DestinationPath '{}' -Force",
            zip_path.display().to_string().replace('\'', "''"),
            stage_dir.display().to_string().replace('\'', "''")
        ))
        .status()
        .context("Failed launching PowerShell Expand-Archive")?;
    if !status.success() {
        bail!("PowerShell Expand-Archive exited with {}", status);
    }
    let mut found = Vec::new();
    for name in ["glyph-cli.exe", "Glyph.exe", "glyph-mcp.exe"] {
        let cand = stage_dir.join(name);
        if cand.is_file() {
            found.push(cand);
        }
    }
    Ok(found)
}

fn extract_archive_binaries(
    archive_path: &Path,
    stage_dir: &Path,
    wanted: &[&str],
) -> Result<Vec<PathBuf>> {
    let fname = archive_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if fname.ends_with(".tar.gz") {
        return extract_tar_gz_matching(archive_path, stage_dir, |n| wanted.contains(&n));
    }
    #[cfg(windows)]
    if fname.ends_with(".zip") {
        return extract_windows_zip_bins(archive_path, stage_dir);
    }
    #[cfg(not(windows))]
    if fname.ends_with(".zip") {
        fs::create_dir_all(stage_dir)?;
        let status = std::process::Command::new("unzip")
            .arg("-oq")
            .arg(archive_path)
            .arg("-d")
            .arg(stage_dir)
            .status()
            .context("Failed executing `unzip` to extract archive")?;
        if !status.success() {
            bail!("`unzip` exited with {status}");
        }
        let mut found = Vec::new();
        for w in wanted {
            let direct = stage_dir.join(w);
            if direct.is_file() {
                found.push(direct);
            }
        }
        return Ok(found);
    }
    bail!("Unsupported archive format: {fname}");
}

pub fn cmd_version() -> Result<()> {
    println!(
        "glyph-cli {APP_VERSION} ({}/{})",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    if let Ok(exe) = std::env::current_exe() {
        println!("  CLI binary:     {}", exe.display());
    }
    match find_installed_desktop_path() {
        Some(p) => println!("  Desktop binary: {}", p.display()),
        None => {
            println!("  Desktop binary: Not installed (run `glyph-cli desktop install` to add GUI)")
        }
    }
    println!("  Default launch: {}", read_ui_launch_mode().label());
    if let Some(nid) = zerotier::local_node_id_if_known() {
        println!("  ZeroTier Node:  {nid}");
    }
    if let Some(proj) = ProjectDirs::from("com", "glyph", "Glyph") {
        println!("  Data directory: {}", proj.data_local_dir().display());
    }
    Ok(())
}

pub async fn cmd_update(
    check_only: bool,
    install_desktop: bool,
    cli_only: bool,
    yes: bool,
) -> Result<()> {
    println!("Checking for Glyph updates (current: v{APP_VERSION})...");
    let release = fetch_latest_release(GLYPH_REPO, None).await?;
    let newer = is_newer_version(APP_VERSION, &release.version);

    if check_only {
        if newer {
            println!(
                "Update available: {} (current: v{APP_VERSION})",
                release.version
            );
            if !release.release_notes.is_empty() {
                println!("\n{}", release.release_notes);
            }
            match system_package_update_command() {
                Some(command) => println!("\nUpdate with: {command}"),
                None => {
                    println!("\nRun `glyph update` to download, check the SHA-256, and install.")
                }
            }
        } else {
            println!(
                "Glyph v{APP_VERSION} is already up to date (latest: {}).",
                release.version
            );
        }
        return Ok(());
    }

    if let Some(command) = system_package_update_command() {
        if newer {
            println!(
                "Glyph {} is available. This copy was installed as a system package. Update it with:\n  {command}",
                release.version
            );
        } else {
            println!("Glyph v{APP_VERSION} is already up to date.");
        }
        return Ok(());
    }

    let existing_desktop = find_installed_desktop_path();
    let should_update_desktop = !cli_only && (install_desktop || existing_desktop.is_some());

    if !newer && !install_desktop {
        println!(
            "Glyph v{APP_VERSION} is already up to date (latest: {}).",
            release.version
        );
        return Ok(());
    }

    if !yes {
        let scope = if should_update_desktop {
            "CLI + Desktop"
        } else {
            "CLI (`glyph`)"
        };
        if !confirm_yes(&format!(
            "Install Glyph {} ({scope})? The download is checked against the release's SHA-256 file; releases are not signed.",
            release.version
        ))? {
            println!("Update cancelled.");
            return Ok(());
        }
    }

    let tmp_dir = temp_update_dir()?;
    let stage_dir = tmp_dir.join("stage");

    let res: Result<()> = async {
        let cli_asset = select_cli_update_asset(&release).ok_or_else(|| {
            anyhow!(
                "No CLI release artifact found in {} for {}",
                release.tag_name,
                std::env::consts::OS
            )
        })?;
        let cli_kind = if cli_asset.name.ends_with(".exe") {
            UpdateInstallKind::WindowsStandalone
        } else if cli_asset.name.ends_with(".zip") {
            UpdateInstallKind::WindowsZipBundle
        } else {
            UpdateInstallKind::LinuxTarball
        };
        let dl = download_asset_with_tty_progress(&release, &cli_asset, cli_kind, &tmp_dir).await?;
        let cli_bin_name = if cfg!(windows) {
            "glyph-cli.exe"
        } else {
            "glyph-cli"
        };
        verify_before_install(&dl)?;
        let new_cli = if cli_asset.name.ends_with(".exe") {
            dl.file_path.clone()
        } else {
            let files =
                extract_archive_binaries(&dl.file_path, &stage_dir, &[cli_bin_name, "glyph"])?;
            files
                .iter()
                .find(|p| {
                    p.file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(|n| n == cli_bin_name || n == "glyph")
                })
                .cloned()
                .ok_or_else(|| {
                    anyhow!("Archive {} did not contain `{cli_bin_name}`", dl.asset_name)
                })?
        };

        let target_cli =
            std::env::current_exe().unwrap_or_else(|_| default_bin_dir().join(cli_bin_name));
        install_binary_atomic(&new_cli, &target_cli)?;
        println!("Updated `{cli_bin_name}` at {}", target_cli.display());

        if should_update_desktop {
            let prefer_appimage = existing_desktop
                .as_ref()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.ends_with(".AppImage"));
            install_desktop_from_release(&release, prefer_appimage, &tmp_dir).await?;
        }
        Ok(())
    }
    .await;

    let _ = fs::remove_dir_all(&tmp_dir);
    res
}

async fn install_desktop_from_release(
    release: &ReleaseInfo,
    prefer_appimage: bool,
    tmp_dir: &Path,
) -> Result<()> {
    let os = std::env::consts::OS;
    let (asset, kind) =
        select_desktop_update_asset_for(&release.assets, os, false, true, prefer_appimage, false)
            .ok_or_else(|| anyhow!("No desktop package found in {} for {os}", release.tag_name))?;

    let dl = download_asset_with_tty_progress(release, &asset, kind, tmp_dir).await?;
    let bin_dir = default_bin_dir();
    fs::create_dir_all(&bin_dir)?;
    verify_before_install(&dl)?;

    match os {
        "linux" => {
            if kind == UpdateInstallKind::LinuxAppImage {
                let target_appimage = bin_dir.join("Glyph.AppImage");
                install_binary_atomic(&dl.file_path, &target_appimage)?;
                install_linux_desktop_entry(&target_appimage, None)?;
                println!(
                    "Installed Glyph Desktop AppImage to {}",
                    target_appimage.display()
                );
            } else {
                let desktop_stage = tmp_dir.join("desktop_stage");
                let extracted = extract_archive_binaries(
                    &dl.file_path,
                    &desktop_stage,
                    &["glyph-desktop", "glyph-mcp", "glyph-cli", "logo.png"],
                )?;
                let desktop_bin = extracted
                    .iter()
                    .find(|p| p.file_name().and_then(|s| s.to_str()) == Some("glyph-desktop"))
                    .ok_or_else(|| anyhow!("Missing `glyph-desktop` inside {}", dl.asset_name))?;
                let target_desktop = bin_dir.join("glyph-desktop");
                install_binary_atomic(desktop_bin, &target_desktop)?;

                if let Some(mcp_bin) = extracted
                    .iter()
                    .find(|p| p.file_name().and_then(|s| s.to_str()) == Some("glyph-mcp"))
                {
                    let target_mcp = bin_dir.join("glyph-mcp");
                    install_binary_atomic(mcp_bin, &target_mcp)?;
                    println!("Installed `glyph-mcp` to {}", target_mcp.display());
                }

                let logo_src = extracted
                    .iter()
                    .find(|p| p.file_name().and_then(|s| s.to_str()) == Some("logo.png"))
                    .map(PathBuf::as_path);
                install_linux_desktop_entry(&target_desktop, logo_src)?;
                println!("Installed `glyph-desktop` to {}", target_desktop.display());
            }
        }
        "windows" => {
            let desktop_stage = tmp_dir.join("desktop_stage");
            let extracted = extract_archive_binaries(
                &dl.file_path,
                &desktop_stage,
                &["Glyph.exe", "glyph-mcp.exe", "glyph-cli.exe"],
            )?;
            for item in extracted {
                if let Some(name) = item.file_name().and_then(|s| s.to_str()) {
                    let dst = bin_dir.join(name);
                    install_binary_atomic(&item, &dst)?;
                    println!("Installed `{name}` to {}", dst.display());
                }
            }
        }
        "macos" => {
            // The staging directory is deleted when this command returns, so hand the package
            // over somewhere that lasts.
            let keep_dir = directories::UserDirs::new()
                .and_then(|u| u.download_dir().map(Path::to_path_buf))
                .unwrap_or_else(|| bin_dir.clone());
            fs::create_dir_all(&keep_dir)?;
            let kept = keep_dir.join(&dl.asset_name);
            fs::copy(&dl.file_path, &kept)
                .with_context(|| format!("Failed saving package to {}", kept.display()))?;
            println!("Downloaded macOS package to {}", kept.display());
            println!(
                "Open it or copy Glyph.app to /Applications (`open \"{}\"`).",
                kept.display()
            );
        }
        _ => bail!("Desktop install from CLI is not supported on {os}"),
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn install_linux_desktop_entry(exec_bin: &Path, icon_src: Option<&Path>) -> Result<()> {
    let Some(base) = BaseDirs::new() else {
        return Ok(());
    };
    let data_dir = base.data_local_dir();
    let apps_dir = data_dir.join("applications");
    fs::create_dir_all(&apps_dir)?;

    let icon_line = if let Some(src) = icon_src {
        let icon_dir = data_dir.join("icons/hicolor/256x256/apps");
        fs::create_dir_all(&icon_dir)?;
        let icon_dst = icon_dir.join("glyph.png");
        let _ = fs::copy(src, &icon_dst);
        "Icon=glyph".to_string()
    } else {
        "Icon=utilities-terminal".to_string()
    };

    let desktop_file = apps_dir.join("glyph.desktop");
    let content = format!(
        "[Desktop Entry]\nType=Application\nName=Glyph\nComment=SSH, SFTP, ZeroTier & Server Suite\nExec=\"{}\"\n{}\nCategories=Utility;Development;Network;\nTerminal=false\n",
        exec_bin.display(),
        icon_line
    );
    fs::write(&desktop_file, content)?;
    println!("Registered desktop launcher at {}", desktop_file.display());
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn install_linux_desktop_entry(_exec_bin: &Path, _icon_src: Option<&Path>) -> Result<()> {
    Ok(())
}

pub async fn cmd_desktop_install(appimage: bool) -> Result<()> {
    if let Some(command) = system_package_update_command() {
        bail!("The desktop app is part of the installed system package. Update it with: {command}");
    }
    let release = fetch_latest_release(GLYPH_REPO, None).await?;
    println!("Installing Glyph Desktop {}...", release.version);
    let tmp_dir = temp_update_dir()?;
    let res = install_desktop_from_release(&release, appimage, &tmp_dir).await;
    let _ = fs::remove_dir_all(&tmp_dir);
    res
}

pub fn cmd_desktop_launch() -> Result<()> {
    let path = spawn_desktop_gui()?;
    println!("Launched Glyph Desktop GUI: {}", path.display());
    Ok(())
}

pub fn cmd_mode(target: Option<String>) -> Result<()> {
    let Some(raw) = target else {
        let cur = read_ui_launch_mode();
        println!("Current default Glyph launch mode: {}", cur.label());
        println!("  Set Desktop GUI as default: glyph-cli mode gui");
        println!("  Set Terminal TUI as default: glyph-cli mode tui");
        println!("  Open Desktop GUI right now:  glyph-cli gui");
        return Ok(());
    };

    let mode = match raw.trim().to_ascii_lowercase().as_str() {
        "gui" | "desktop" | "ui" => UiLaunchMode::DesktopGui,
        "tui" | "cli" | "terminal" => UiLaunchMode::TerminalTui,
        other => {
            bail!("Unknown mode \"{other}\". Choose `gui` (Desktop GUI) or `tui` (Terminal TUI).")
        }
    };

    let path = write_ui_launch_mode(mode)?;
    println!(
        "Saved default Glyph launch mode: {} ({})",
        mode.label(),
        path.display()
    );
    Ok(())
}

pub fn cmd_uninstall(desktop: bool, all: bool, yes: bool, purge_data: bool) -> Result<()> {
    let remove_cli = all || !desktop;
    let remove_desktop = all || desktop;

    if !yes {
        let target_label = if remove_cli && remove_desktop {
            "Glyph CLI, Desktop, and MCP binaries"
        } else if remove_desktop {
            "Glyph Desktop and MCP binaries"
        } else {
            "Glyph CLI binary"
        };
        if !confirm_yes(&format!("Uninstall {target_label}?"))? {
            println!("Uninstall cancelled.");
            return Ok(());
        }
    }

    let bin_dir = default_bin_dir();
    let mut removed_any = false;

    if remove_desktop {
        for name in [
            "glyph-desktop",
            "Glyph.AppImage",
            "glyph-mcp",
            "Glyph.exe",
            "glyph-mcp.exe",
        ] {
            let p = bin_dir.join(name);
            if p.is_file() && fs::remove_file(&p).is_ok() {
                println!("Removed {}", p.display());
                removed_any = true;
            }
        }
        if let Some(base) = BaseDirs::new() {
            let desktop_entry = base.data_local_dir().join("applications/glyph.desktop");
            if desktop_entry.is_file() && fs::remove_file(&desktop_entry).is_ok() {
                println!("Removed {}", desktop_entry.display());
                removed_any = true;
            }
            let icon = base
                .data_local_dir()
                .join("icons/hicolor/256x256/apps/glyph.png");
            if icon.is_file() && fs::remove_file(&icon).is_ok() {
                println!("Removed {}", icon.display());
                removed_any = true;
            }
        }
    }

    if remove_cli {
        let mut cli_targets = if cfg!(windows) {
            vec![bin_dir.join("glyph-cli.exe")]
        } else {
            vec![bin_dir.join("glyph-cli"), bin_dir.join("glyph")]
        };
        if system_package_update_command().is_some() {
            println!(
                "This copy of Glyph is a system package: remove `glyph-ssh` with your package manager."
            );
        } else if let Ok(exe) = std::env::current_exe() {
            if !cli_targets.contains(&exe) {
                cli_targets.push(exe);
            }
        }
        for p in cli_targets {
            if p.is_file() {
                #[cfg(windows)]
                {
                    let backup = p.with_extension("exe.uninstalled");
                    let _ = fs::remove_file(&backup);
                    if fs::rename(&p, &backup).is_ok() {
                        println!("Scheduled removal of {}", p.display());
                        removed_any = true;
                    }
                }
                #[cfg(not(windows))]
                {
                    if fs::remove_file(&p).is_ok() {
                        println!("Removed {}", p.display());
                        removed_any = true;
                    }
                }
            }
        }
    }

    if purge_data {
        if let Some(proj) = ProjectDirs::from("com", "glyph", "Glyph") {
            let data_dir = proj.data_local_dir();
            if data_dir.exists() {
                if yes
                    || confirm_yes(&format!(
                        "PERMANENTLY delete all Vault & ZeroTier data at {}?",
                        data_dir.display()
                    ))?
                {
                    fs::remove_dir_all(data_dir)?;
                    println!("Purged Vault data directory {}", data_dir.display());
                } else {
                    println!("Kept Vault data directory {}.", data_dir.display());
                }
            }
        }
    } else if let Some(proj) = ProjectDirs::from("com", "glyph", "Glyph") {
        if proj.data_local_dir().exists() {
            println!(
                "Preserved your encrypted Vault & ZeroTier node at {} (pass --purge-data to remove).",
                proj.data_local_dir().display()
            );
        }
    }

    if !removed_any {
        println!("No Glyph binaries found in {}.", bin_dir.display());
    }
    Ok(())
}

fn find_mcp_binary() -> PathBuf {
    let sibling = resolve_mcp_binary_path();
    if sibling.is_file() {
        return sibling;
    }
    let bin_name = if cfg!(windows) {
        "glyph-mcp.exe"
    } else {
        "glyph-mcp"
    };
    let in_default = default_bin_dir().join(bin_name);
    if in_default.is_file() {
        return in_default;
    }
    sibling
}

pub fn cmd_mcp_status() -> Result<()> {
    let mcp_bin = find_mcp_binary();
    println!(
        "MCP Server Binary: {} ({})",
        mcp_bin.display(),
        if mcp_bin.is_file() {
            "found"
        } else {
            "not found — install Desktop or run `glyph desktop install`"
        }
    );
    println!("\nAI Agent Configurations:");
    for c in scan_mcp_clients() {
        let status = match c.status {
            McpClientStatus::Configured => "Configured",
            McpClientStatus::LegacyOutdated => "Outdated (Electron v2)",
            McpClientStatus::OldLocation => "In an old location",
            McpClientStatus::NotConfigured => "Not configured",
            McpClientStatus::NotInstalled => "Client directory absent",
        };
        println!(
            "  {:<20} {:<24} {}",
            c.name,
            status,
            c.config_path.display()
        );
    }
    Ok(())
}

pub fn cmd_mcp_install(client_query: &str) -> Result<()> {
    let q = client_query.trim().to_ascii_lowercase();
    let targets: Vec<McpClientId> = if q == "all" {
        scan_mcp_clients()
            .into_iter()
            .filter(|c| c.status != McpClientStatus::NotInstalled)
            .map(|c| c.id)
            .collect()
    } else {
        let matched = McpClientId::ALL
            .iter()
            .copied()
            .find(|id| id.id_str() == q || id.display_name().to_ascii_lowercase().contains(&q))
            .ok_or_else(|| {
                anyhow!(
                    "Unknown MCP client \"{client_query}\". Choose: antigravity, claude, claudecode, cursor, vscode, or all"
                )
            })?;
        vec![matched]
    };

    if targets.is_empty() {
        println!("No supported AI agent config directories detected yet. Pass an explicit client name (e.g. `glyph mcp install claudecode`).");
        return Ok(());
    }

    let mcp_bin = find_mcp_binary();
    let mut failed = Vec::new();
    for id in targets {
        match auto_install_mcp_client(id, &mcp_bin) {
            Ok(cfg_path) => {
                println!("Configured {} at {}", id.display_name(), cfg_path.display());
            }
            Err(e) => {
                eprintln!("{}: {e:#}", id.display_name());
                eprintln!(
                    "Entry to add by hand:\n{}",
                    build_config_snippet(client_format(id), None, &mcp_bin)
                );
                failed.push(id.display_name());
            }
        }
    }
    if !failed.is_empty() {
        bail!(
            "Not fully configured: {}. See the messages above.",
            failed.join(", ")
        );
    }
    Ok(())
}
