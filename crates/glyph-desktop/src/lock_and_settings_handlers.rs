//! The app lock (lock screen and passcode) and the Settings dialog's own
//! messages: app lock, highlight rules, network preferences and vault sync.
//! Also keeps the cached groups, identities, snippet packages, highlight rules
//! and lock settings in step with the vault.

use crate::app::{GlyphApp, Message};
use crate::ui::lock_screen::{LockScreenMsg, LockScreenState};
use crate::ui::modals::{ManagerModal, ModalMsg, SettingsModalState, SettingsTab};
use glyph_core::models::HighlightRule;
use glyph_core::sync::run_e2ee_sync_locked;
use glyph_terminal::compile_highlight_rules;
use std::sync::Arc;
use std::time::Instant;
use uuid::Uuid;

impl GlyphApp {
    /// Reloads the cached host groups, identities, snippet packages, highlight
    /// rules and app-lock settings from the vault, then rebuilds the palette.
    /// Servers, keys and known hosts are reloaded by `refresh_vault_cache`.
    pub(crate) fn reload_groups_identities_and_rules(&mut self) {
        let (groups, identities, packages, hl_rules, lock_cfg) = self.with_vault(|v| {
            (
                v.list_groups().to_vec(),
                v.list_identities(),
                v.list_snippet_packages().to_vec(),
                v.list_highlight_rules().to_vec(),
                v.app_lock_config().clone(),
            )
        });
        self.compiled_highlights = compile_highlight_rules(
            hl_rules
                .iter()
                .map(|r| (r.pattern.as_str(), r.color_hex.as_str(), r.enabled)),
        );
        self.groups = groups;
        self.identities = identities;
        self.snippet_packages = packages;
        self.highlight_rules = hl_rules;
        self.app_lock_cfg = lock_cfg;
        self.rebuild_palette();
    }

    pub(crate) fn populate_settings_from_vault(&self, st: &mut SettingsModalState) {
        self.with_vault(|v| {
            let lock = v.app_lock_config();
            st.lock_enabled = lock.enabled;
            st.lock_idle_mins = lock.idle_timeout_mins.to_string();
            st.highlight_rules = v.list_highlight_rules().to_vec();
            let sc = v.sync_config();
            st.sync_backend = sc.backend;
            st.sync_folder_path = sc.folder_path.clone();
            st.sync_webdav_url = sc.webdav_url.clone();
            st.sync_webdav_user = sc.webdav_username.clone();
            st.sync_last_at = sc.last_sync_at.clone();
            st.sync_allow_insecure_http = sc.allow_insecure_http;
            st.key_storage_label = key_source_label(v.key_source()).to_string();
        });
        st.check_updates_on_startup = self.prefs.check_updates_on_startup;
        st.fetch_os_icons = self.prefs.fetch_os_icons;
    }

    pub(crate) fn open_settings_modal_tab(&mut self, tab: SettingsTab) {
        let (enc, dir) = self.with_vault(|v| {
            (
                v.is_encryption_available(),
                v.data_dir().display().to_string(),
            )
        });
        let mut st = SettingsModalState::new(enc, dir);
        st.active_tab = tab;
        st.agent_access = self.api_access.settings();
        st.agent_access_error = self.api_access.settings_error();
        st.api_state = match &self.api_start_error {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        };
        self.populate_settings_from_vault(&mut st);
        self.modal = Some(ManagerModal::Settings(Box::new(st)));
    }

    pub(crate) fn handle_lock_screen_msg(&mut self, msg: LockScreenMsg) -> iced::Task<Message> {
        match msg {
            LockScreenMsg::InputChanged(s) => {
                self.lock_screen.input = s;
                self.lock_screen.error = None;
            }
            LockScreenMsg::Submit => {
                if self.lock_screen.busy || self.lock_screen.input.is_empty() {
                    return iced::Task::none();
                }
                // The check derives a key, which is slow on purpose, and counts
                // wrong attempts so that guessing is delayed. Both happen in the
                // core on a worker thread; the window stays responsive.
                self.lock_screen.busy = true;
                self.lock_screen.error = None;
                let passcode = std::mem::take(&mut self.lock_screen.input);
                let vault = std::sync::Arc::clone(&self.vault);
                return iced::Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            let mut guard = vault.lock().unwrap_or_else(|p| p.into_inner());
                            guard
                                .try_unlock_app_lock(&passcode)
                                .map_err(|e| format!("{e:#}"))
                        })
                        .await
                        .map_err(|e| format!("Background task failed: {e}"))?
                    },
                    Message::AppLockChecked,
                );
            }
        }
        iced::Task::none()
    }

    pub(crate) fn handle_app_lock_checked(
        &mut self,
        res: Result<glyph_core::models::AppLockAttempt, String>,
    ) -> iced::Task<Message> {
        self.lock_screen.busy = false;
        match res {
            Ok(attempt) => match crate::app::lock_attempt_message(&attempt) {
                None => {
                    self.locked = false;
                    self.lock_screen = LockScreenState::default();
                    self.last_activity = Instant::now();
                    // Catch up with what other programs changed while locked.
                    self.refresh_vault_cache();
                }
                Some(msg) => self.lock_screen.error = Some(msg),
            },
            Err(e) => {
                self.lock_screen.error = Some(format!("The passcode could not be checked: {e}"));
            }
        }
        iced::Task::none()
    }

    /// Handles the Settings dialog's app-lock, highlight-rule, network
    /// preference and sync messages. `handle_modal_msg` names the messages it
    /// sends here; this returns `None` for any other message.
    pub(crate) fn handle_settings_dialog_msg(
        &mut self,
        msg: ModalMsg,
    ) -> Option<iced::Task<Message>> {
        match msg {
            ModalMsg::LockPasscodeInput(v) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.lock_new_passcode = v;
                }
                Some(iced::Task::none())
            }
            ModalMsg::LockConfirmInput(v) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.lock_confirm_passcode = v;
                }
                Some(iced::Task::none())
            }
            ModalMsg::LockTimeoutInput(v) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.lock_idle_mins = v;
                }
                Some(iced::Task::none())
            }
            ModalMsg::SaveAppLock => {
                let (pass, confirm, mins) = {
                    let Some(ManagerModal::Settings(st)) = &mut self.modal else {
                        return Some(iced::Task::none());
                    };
                    // A typo in the minutes is reported, not saved as 15.
                    let mins = match crate::ui::modals::parse_idle_minutes(&st.lock_idle_mins) {
                        Ok(m) => m,
                        Err(e) => {
                            st.lock_status = None;
                            st.lock_error = Some(e);
                            return Some(iced::Task::none());
                        }
                    };
                    (
                        st.lock_new_passcode.clone(),
                        st.lock_confirm_passcode.clone(),
                        mins,
                    )
                };
                if pass != confirm {
                    if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                        st.lock_error = Some("Passcodes do not match.".to_string());
                    }
                    return Some(iced::Task::none());
                }
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.lock_error = None;
                    st.lock_status = Some("Saving the passcode...".to_string());
                }
                // Hashing the passcode is slow on purpose; it runs on a worker thread.
                let vault = Arc::clone(&self.vault);
                Some(iced::Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            let mut guard = vault.lock().unwrap_or_else(|p| p.into_inner());
                            guard
                                .set_app_lock_passcode(&pass, mins)
                                .map_err(|e| format!("{e:#}"))
                        })
                        .await
                        .map_err(|e| format!("Background task failed: {e}"))?
                    },
                    Message::AppLockSaved,
                ))
            }
            ModalMsg::UpdateLockTimeout => {
                let Some(ManagerModal::Settings(st)) = &mut self.modal else {
                    return Some(iced::Task::none());
                };
                let mins = match crate::ui::modals::parse_idle_minutes(&st.lock_idle_mins) {
                    Ok(m) => m,
                    Err(e) => {
                        st.lock_status = None;
                        st.lock_error = Some(e);
                        return Some(iced::Task::none());
                    }
                };
                let res = self.with_vault(|v| v.set_app_lock_timeout(mins));
                self.reload_groups_identities_and_rules();
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    match res {
                        Ok(()) => {
                            st.lock_error = None;
                            st.lock_status = Some(format!("Idle lock timeout set to {mins} min."));
                        }
                        Err(e) => st.lock_error = Some(e.to_string()),
                    }
                }
                Some(iced::Task::none())
            }
            ModalMsg::AskDisableAppLock => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.confirm_disable_lock = st.lock_enabled;
                    st.lock_status = None;
                    st.lock_error = None;
                }
                Some(iced::Task::none())
            }
            ModalMsg::DisableAppLock => {
                // Only the question's own button turns the lock off.
                let asked = match &mut self.modal {
                    Some(ManagerModal::Settings(st)) => {
                        std::mem::take(&mut st.confirm_disable_lock)
                    }
                    _ => false,
                };
                if !asked {
                    return Some(iced::Task::none());
                }
                let res = self.with_vault(|v| v.disable_app_lock());
                self.reload_groups_identities_and_rules();
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    match res {
                        Ok(()) => {
                            st.lock_enabled = false;
                            st.lock_error = None;
                            st.lock_status = Some("App lock disabled.".to_string());
                        }
                        Err(e) => st.lock_error = Some(e.to_string()),
                    }
                }
                Some(iced::Task::none())
            }
            ModalMsg::LockNow => {
                self.modal = None;
                self.locked = true;
                self.lock_screen = LockScreenState::default();
                Some(iced::Task::none())
            }
            ModalMsg::ToggleHighlightRule(id) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    if let Some(r) = st.highlight_rules.iter_mut().find(|r| r.id == id) {
                        r.enabled = !r.enabled;
                    }
                }
                self.save_highlight_rules_from_modal();
                Some(iced::Task::none())
            }
            ModalMsg::NewHlName(v) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.new_hl_name = v;
                }
                Some(iced::Task::none())
            }
            ModalMsg::NewHlPattern(v) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.new_hl_pattern = v;
                }
                Some(iced::Task::none())
            }
            ModalMsg::NewHlColor(v) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.new_hl_color = v;
                }
                Some(iced::Task::none())
            }
            ModalMsg::AddHighlightRule => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    let pat = st.new_hl_pattern.trim();
                    let name = st.new_hl_name.trim();
                    if name.is_empty() || pat.is_empty() {
                        st.hl_error = Some("Name and regex pattern are required.".to_string());
                        return Some(iced::Task::none());
                    }
                    // A rule that cannot compile, or a colour that is not one,
                    // would be saved and then silently never highlight.
                    let color_hex = match crate::ui::modals::parse_hex_colour(&st.new_hl_color) {
                        Ok(c) => c,
                        Err(e) => {
                            st.hl_error = Some(e);
                            return Some(iced::Task::none());
                        }
                    };
                    // The terminal's own compiler decides: with a valid colour,
                    // nothing comes back only when the pattern does not compile.
                    if compile_highlight_rules([(pat, color_hex.as_str(), true)]).is_empty() {
                        st.hl_error = Some(format!(
                            "\"{pat}\" is not a valid regular expression. Check brackets and escapes."
                        ));
                        return Some(iced::Task::none());
                    }
                    st.highlight_rules.push(HighlightRule {
                        id: Uuid::new_v4().to_string(),
                        name: name.to_string(),
                        pattern: pat.to_string(),
                        color_hex,
                        enabled: true,
                    });
                    st.new_hl_name.clear();
                    st.new_hl_pattern.clear();
                    st.hl_error = None;
                }
                self.save_highlight_rules_from_modal();
                Some(iced::Task::none())
            }
            ModalMsg::DeleteHighlightRule(id) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.highlight_rules.retain(|r| r.id != id);
                }
                self.save_highlight_rules_from_modal();
                Some(iced::Task::none())
            }
            ModalMsg::CheckUpdatesOnStartupToggled(on) => {
                self.prefs.check_updates_on_startup = on;
                self.save_prefs_from_modal();
                Some(iced::Task::none())
            }
            ModalMsg::FetchOsIconsToggled(on) => {
                self.prefs.fetch_os_icons = on;
                self.save_prefs_from_modal();
                if on {
                    self.trigger_os_icon_fetches(
                        self.servers.iter().map(|s| s.os.as_deref()).collect(),
                    );
                }
                Some(iced::Task::none())
            }
            ModalMsg::SyncAllowInsecureHttpToggled(on) => {
                let res = self.vault_write("save the sync setting", |v| {
                    v.set_sync_allow_insecure_http(on)
                });
                let now = self.with_vault(|v| v.sync_config().allow_insecure_http);
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.sync_allow_insecure_http = now;
                    if let Err(e) = res {
                        st.sync_error = Some(e);
                    }
                }
                Some(iced::Task::none())
            }

            // ── Sync Tab ──────────────────────────────────────────────────────
            ModalMsg::SyncSelectBackend(b) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.sync_backend = b;
                }
                Some(iced::Task::none())
            }
            ModalMsg::SyncFolderInput(v) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.sync_folder_path = v;
                }
                Some(iced::Task::none())
            }
            ModalMsg::SyncBrowseFolder => Some(iced::Task::perform(
                async {
                    rfd::AsyncFileDialog::new()
                        .set_title("Choose Encrypted Sync Folder")
                        .pick_folder()
                        .await
                        .map(|h| h.path().display().to_string())
                },
                Message::SyncFolderPicked,
            )),
            ModalMsg::SyncWebdavUrl(v) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.sync_webdav_url = v;
                }
                Some(iced::Task::none())
            }
            ModalMsg::SyncWebdavUser(v) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.sync_webdav_user = v;
                }
                Some(iced::Task::none())
            }
            ModalMsg::SyncWebdavPass(v) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.sync_webdav_pass = v;
                }
                Some(iced::Task::none())
            }
            ModalMsg::SyncPassphrase(v) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.sync_passphrase = v;
                }
                Some(iced::Task::none())
            }
            ModalMsg::SyncSaveConfig => {
                self.save_sync_from_modal();
                Some(iced::Task::none())
            }
            ModalMsg::SyncRunNow => {
                self.save_sync_from_modal();
                let Some(ManagerModal::Settings(st)) = &mut self.modal else {
                    return Some(iced::Task::none());
                };
                if st.sync_passphrase.trim().is_empty() {
                    st.sync_error = Some("Enter your sync encryption passphrase.".to_string());
                    return Some(iced::Task::none());
                }
                let pass = st.sync_passphrase.clone();
                let webdav_pw =
                    (!st.sync_webdav_pass.is_empty()).then(|| st.sync_webdav_pass.clone());
                st.sync_busy = true;
                st.sync_error = None;
                st.sync_status = None;
                let vault = Arc::clone(&self.vault);
                Some(iced::Task::perform(
                    async move {
                        run_e2ee_sync_locked(&vault, &pass, webdav_pw.as_deref())
                            .await
                            .map(|o| {
                                format!(
                                    "Synced to {} (+{} servers, +{} groups, +{} identities, +{} keys, +{} secrets; {} updated, {} deleted)",
                                    o.destination,
                                    o.stats.servers_added,
                                    o.stats.groups_added,
                                    o.stats.identities_added,
                                    o.stats.keys_added,
                                    o.stats.secrets_added,
                                    o.stats.records_updated,
                                    o.stats.records_deleted
                                )
                            })
                            .map_err(|e| format!("{e:#}"))
                    },
                    Message::SyncFinished,
                ))
            }
            _ => None,
        }
    }

    /// Stores the highlight rules shown in the settings dialog. When the vault
    /// refuses, the dialog says so and goes back to what is really stored.
    fn save_highlight_rules_from_modal(&mut self) {
        let Some(ManagerModal::Settings(st)) = &self.modal else {
            return;
        };
        let rules = st.highlight_rules.clone();
        let res = self.vault_write("save the highlight rules", |v| {
            v.save_highlight_rules(rules)
        });
        self.reload_groups_identities_and_rules();
        if let Err(e) = res {
            let stored = self.highlight_rules.clone();
            if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                st.highlight_rules = stored;
                st.hl_error = Some(e);
            }
        }
    }

    fn save_prefs_from_modal(&mut self) {
        let res = self.prefs.save(&self.data_dir);
        if let Err(e) = &res {
            self.logger.push(
                crate::ui::logger_panel::LogLevel::Error,
                "Settings",
                e.clone(),
            );
        }
        let prefs = self.prefs;
        if let Some(ManagerModal::Settings(st)) = &mut self.modal {
            st.check_updates_on_startup = prefs.check_updates_on_startup;
            st.fetch_os_icons = prefs.fetch_os_icons;
            st.network_prefs_error = res.err();
        }
    }

    pub(crate) fn handle_app_lock_saved(&mut self, res: Result<(), String>) -> iced::Task<Message> {
        self.reload_groups_identities_and_rules();
        if let Some(ManagerModal::Settings(st)) = &mut self.modal {
            match res {
                Ok(()) => {
                    st.lock_enabled = true;
                    st.lock_new_passcode.clear();
                    st.lock_confirm_passcode.clear();
                    st.lock_error = None;
                    st.lock_status = Some("App lock passcode set.".to_string());
                }
                Err(e) => {
                    st.lock_status = None;
                    st.lock_error = Some(e);
                }
            }
        }
        iced::Task::none()
    }

    fn save_sync_from_modal(&mut self) {
        let (backend, folder, url, user, pass) = match &self.modal {
            Some(ManagerModal::Settings(st)) => (
                st.sync_backend,
                st.sync_folder_path.clone(),
                st.sync_webdav_url.clone(),
                st.sync_webdav_user.clone(),
                (!st.sync_webdav_pass.is_empty()).then(|| st.sync_webdav_pass.clone()),
            ),
            _ => return,
        };
        let res = self.with_vault(|v| v.save_sync_config(backend, folder, url, user, pass));
        if let Some(ManagerModal::Settings(st)) = &mut self.modal {
            match res {
                Ok(()) => {
                    st.sync_error = None;
                    st.sync_status = Some("Sync configuration saved.".to_string());
                }
                Err(e) => st.sync_error = Some(e.to_string()),
            }
        }
    }
}

/// Human-readable name of where the vault's encryption key is kept.
pub(crate) fn key_source_label(source: glyph_core::crypto::VaultKeySource) -> &'static str {
    use glyph_core::crypto::VaultKeySource;
    match source {
        VaultKeySource::OsKeychain => "the operating system keychain",
        VaultKeySource::KeyFile => "a key file in the Glyph data folder (no keychain available)",
        VaultKeySource::PassphraseKeyFile => {
            "a key file protected by the GLYPH_VAULT_PASSPHRASE passphrase"
        }
        VaultKeySource::Provided => "a key supplied by the program that started Glyph",
    }
}
