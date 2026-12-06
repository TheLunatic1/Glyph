#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod host_and_snippet_handlers;
mod lock_and_settings_handlers;
mod palette_and_quick_terminal_handlers;
mod sftp_and_tunnel_handlers;
mod theme;
mod tray;
mod ui;

use single_instance::SingleInstance;
use std::io::Write;
use std::path::PathBuf;

fn crash_log_path() -> PathBuf {
    if let Some(base) = directories::BaseDirs::new() {
        let dir = base.home_dir().join(".glyph");
        let _ = std::fs::create_dir_all(&dir);
        return dir.join("crash.log");
    }
    std::env::temp_dir().join("glyph-crash.log")
}

fn append_crash_log(msg: &str) {
    let path = crash_log_path();
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let ts = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S UTC");
        let _ = writeln!(f, "[{ts}] {msg}");
    }
}

fn single_instance_id() -> String {
    #[cfg(target_os = "macos")]
    {
        let dir = directories::ProjectDirs::from("com", "glyph", "Glyph")
            .map(|p| p.data_local_dir().to_path_buf())
            .unwrap_or_else(std::env::temp_dir);
        let _ = std::fs::create_dir_all(&dir);
        dir.join("com.glyph.app.v3.lock")
            .to_string_lossy()
            .into_owned()
    }
    #[cfg(not(target_os = "macos"))]
    {
        "com.glyph.app.v3".to_string()
    }
}

fn started_by_agent() -> bool {
    std::env::var("GLYPH_MCP_AUTOLAUNCH").as_deref() == Ok("1")
}

/// Shows a blocking error box. A release build on Windows has no console, so
/// without this a failed start looks like nothing happened at all.
fn show_startup_error(title: &str, msg: &str) {
    // A silent MCP auto-launch has nobody in front of it to dismiss a dialog.
    if started_by_agent() {
        return;
    }
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title(title)
        .set_description(msg)
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
}

/// Asks a question with one action button and "Quit". True when the action was chosen.
fn ask_startup_action(title: &str, msg: &str, action: &str) -> bool {
    if started_by_agent() {
        return false;
    }
    let answer = rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title(title)
        .set_description(msg)
        .set_buttons(rfd::MessageButtons::OkCancelCustom(
            action.to_string(),
            "Quit".to_string(),
        ))
        .show();
    match answer {
        rfd::MessageDialogResult::Ok | rfd::MessageDialogResult::Yes => true,
        rfd::MessageDialogResult::Custom(label) => label == action,
        _ => false,
    }
}

/// What the user can be offered when the vault does not open.
#[derive(Debug, PartialEq, Eq)]
enum VaultRecovery {
    /// The file is damaged and a backup of the last good vault exists.
    RestoreBackup,
    /// The encryption key is gone; a new one keeps hosts but loses saved secrets.
    NewKey,
    None,
}

fn vault_recovery_for(err: &anyhow::Error) -> VaultRecovery {
    use glyph_core::vault::VaultOpenError;
    match err.downcast_ref::<VaultOpenError>() {
        Some(VaultOpenError::Corrupt {
            backup_file: Some(_),
            ..
        }) => VaultRecovery::RestoreBackup,
        Some(_) => VaultRecovery::None,
        // The key error has no type of its own in the core crate.
        None if format!("{err:#}").contains("cannot find the encryption key") => {
            VaultRecovery::NewKey
        }
        None => VaultRecovery::None,
    }
}

/// Opens the vault, offering the recovery that fits when it fails. Every
/// recovery is the user's explicit choice in a dialog; none happens silently.
fn open_vault_with_recovery() -> anyhow::Result<()> {
    let first = match app::preopen_vault(false) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    let msg = format!("{first:#}");
    append_crash_log(&format!("Vault could not be opened: {msg}"));
    match vault_recovery_for(&first) {
        VaultRecovery::RestoreBackup => {
            let question = format!(
                "{msg}\n\nGlyph can put the last good backup in place of the damaged file. \
                 The damaged file is kept next to it."
            );
            if ask_startup_action(
                "Glyph cannot open its vault",
                &question,
                "Restore last good backup",
            ) {
                let dir = glyph_core::vault::VaultManager::default_data_dir()?;
                match glyph_core::vault::VaultManager::restore_backup(&dir) {
                    Ok(Some(_)) => match app::preopen_vault(false) {
                        Ok(()) => return Ok(()),
                        Err(e) => {
                            let m = format!("The restored backup could not be opened: {e:#}");
                            append_crash_log(&m);
                            show_startup_error("Glyph cannot open its vault", &m);
                            anyhow::bail!("{m}");
                        }
                    },
                    Ok(None) => {
                        let m = "No backup of the vault was found.".to_string();
                        show_startup_error("Glyph cannot open its vault", &m);
                        anyhow::bail!("{m}");
                    }
                    Err(e) => {
                        let m = format!("The backup could not be restored: {e:#}");
                        append_crash_log(&m);
                        show_startup_error("Glyph cannot open its vault", &m);
                        anyhow::bail!("{m}");
                    }
                }
            }
        }
        VaultRecovery::NewKey => {
            let question = format!(
                "{msg}\n\nIf the key is gone for good you can continue with a new key. Hosts \
                 and settings are kept. Saved passwords, passphrases, secrets and vault SSH \
                 keys can no longer be read and have to be entered again."
            );
            if ask_startup_action(
                "Glyph cannot find its encryption key",
                &question,
                "Continue with a new key",
            ) {
                return app::preopen_vault(true).map_err(|e| {
                    let m = format!("{e:#}");
                    append_crash_log(&format!("Vault could not be opened with a new key: {m}"));
                    show_startup_error("Glyph cannot open its vault", &m);
                    e
                });
            }
        }
        VaultRecovery::None => show_startup_error("Glyph cannot open its vault", &msg),
    }
    anyhow::bail!("{msg}")
}

fn main() -> anyhow::Result<()> {
    env_logger::init();

    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        append_crash_log(&format!("PANIC: {info}"));
        prev_hook(info);
    }));

    let args: Vec<String> = std::env::args().skip(1).collect();
    let force_gui = args.iter().any(|a| a == "--gui") || started_by_agent();
    let force_tui = args.iter().any(|a| a == "--tui");

    if force_tui {
        if let Err(e) = glyph_core::ui_prefs::spawn_terminal_tui() {
            let msg = format!("The terminal interface could not be started: {e:#}");
            append_crash_log(&msg);
            show_startup_error("Glyph could not start", &msg);
            anyhow::bail!("{msg}");
        }
        return Ok(());
    }

    if !force_gui
        && glyph_core::ui_prefs::read_ui_launch_mode()
            == glyph_core::ui_prefs::UiLaunchMode::TerminalTui
        && glyph_core::ui_prefs::spawn_terminal_tui().is_ok()
    {
        return Ok(());
    }

    let lock_id = single_instance_id();
    let _instance = match SingleInstance::new(&lock_id) {
        Ok(inst) => {
            if !inst.is_single() {
                // Glyph is already running, possibly hidden in the tray. Ask it to
                // come to the front instead of exiting without a sign. An agent
                // starting Glyph in the background must not pop a window up.
                if !started_by_agent() {
                    if let Err(e) = app::request_show_from_running_instance() {
                        let msg = format!(
                            "Glyph is already running, but it could not be asked to show \
                             its window: {e}. Use the Glyph icon in the system tray."
                        );
                        append_crash_log(&msg);
                        show_startup_error("Glyph is already running", &msg);
                    }
                }
                return Ok(());
            }
            Some(inst)
        }
        Err(e) => {
            let msg = format!("SingleInstance lock warning ({lock_id}): {e}");
            log::warn!("{msg}");
            append_crash_log(&msg);
            None
        }
    };

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            let msg = format!("The background runtime could not be started: {e}");
            append_crash_log(&msg);
            show_startup_error("Glyph could not start", &msg);
            anyhow::bail!("{msg}");
        }
    };
    let _rt_guard = rt.enter();

    open_vault_with_recovery()?;

    if let Err(e) = app::run() {
        let msg = format!("Glyph UI terminated with error: {e}");
        append_crash_log(&msg);
        show_startup_error("Glyph stopped with an error", &msg);
        anyhow::bail!("{msg}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_offer_matches_the_failure() {
        use glyph_core::vault::VaultOpenError;
        let corrupt = |backup: Option<PathBuf>| {
            anyhow::Error::new(VaultOpenError::Corrupt {
                vault_file: PathBuf::from("vault.json"),
                preserved_copy: None,
                backup_file: backup,
                detail: "bad json".to_string(),
            })
        };
        assert_eq!(
            vault_recovery_for(&corrupt(Some(PathBuf::from("vault.json.bak")))),
            VaultRecovery::RestoreBackup
        );
        // No backup: nothing to offer, and never a new key for a damaged file.
        assert_eq!(vault_recovery_for(&corrupt(None)), VaultRecovery::None);
        let newer = anyhow::Error::new(VaultOpenError::NewerSchema {
            vault_file: PathBuf::from("vault.json"),
            found: 99,
            supported: 1,
        });
        assert_eq!(vault_recovery_for(&newer), VaultRecovery::None);
        let key = anyhow::anyhow!("Glyph cannot find the encryption key for the vault in X: y");
        assert_eq!(vault_recovery_for(&key), VaultRecovery::NewKey);
        assert_eq!(
            vault_recovery_for(&anyhow::anyhow!("disk full")),
            VaultRecovery::None
        );
    }

    #[test]
    fn single_instance_id_is_valid() {
        let id = single_instance_id();
        assert!(!id.trim().is_empty());
        #[cfg(target_os = "macos")]
        {
            let p = std::path::Path::new(&id);
            assert!(p.is_absolute());
            assert!(p.parent().is_some_and(std::path::Path::exists));
        }
    }
}
