//! The manager window's dialogs: delete, export, import, SSH keys, the
//! connecting dialog, Settings and the mobile app QR code. App lock,
//! highlight rules and sync live in `lock_and_settings_handlers.rs`.

use super::*;

impl GlyphApp {
    pub(super) fn handle_modal_msg(&mut self, msg: ModalMsg) -> Task<Message> {
        match msg {
            msg @ (ModalMsg::LockPasscodeInput(_)
            | ModalMsg::LockConfirmInput(_)
            | ModalMsg::LockTimeoutInput(_)
            | ModalMsg::SaveAppLock
            | ModalMsg::UpdateLockTimeout
            | ModalMsg::AskDisableAppLock
            | ModalMsg::DisableAppLock
            | ModalMsg::LockNow
            | ModalMsg::ToggleHighlightRule(_)
            | ModalMsg::NewHlName(_)
            | ModalMsg::NewHlPattern(_)
            | ModalMsg::NewHlColor(_)
            | ModalMsg::AddHighlightRule
            | ModalMsg::DeleteHighlightRule(_)
            | ModalMsg::CheckUpdatesOnStartupToggled(_)
            | ModalMsg::FetchOsIconsToggled(_)
            | ModalMsg::SyncAllowInsecureHttpToggled(_)
            | ModalMsg::SyncSelectBackend(_)
            | ModalMsg::SyncFolderInput(_)
            | ModalMsg::SyncBrowseFolder
            | ModalMsg::SyncWebdavUrl(_)
            | ModalMsg::SyncWebdavUser(_)
            | ModalMsg::SyncWebdavPass(_)
            | ModalMsg::SyncPassphrase(_)
            | ModalMsg::SyncSaveConfig
            | ModalMsg::SyncRunNow) => self
                .handle_settings_dialog_msg(msg)
                .unwrap_or_else(Task::none),

            ModalMsg::Noop => Task::none(),

            ModalMsg::Close => {
                self.modal = None;
                self.connect_started_at = None;
                Task::none()
            }

            ModalMsg::ConfirmDelete(server_id) => self.confirm_delete_server(server_id),

            ModalMsg::ExportToggleServer(id, checked) => {
                if let Some(ManagerModal::Export(st)) = &mut self.modal {
                    if checked {
                        st.selected_ids.insert(id);
                    } else {
                        st.selected_ids.remove(&id);
                    }
                }
                Task::none()
            }
            ModalMsg::ExportSelectAll => {
                if let Some(ManagerModal::Export(st)) = &mut self.modal {
                    st.selected_ids = self.servers.iter().map(|s| s.id.clone()).collect();
                }
                Task::none()
            }
            ModalMsg::ExportDeselectAll => {
                if let Some(ManagerModal::Export(st)) = &mut self.modal {
                    st.selected_ids.clear();
                }
                Task::none()
            }
            ModalMsg::ExportPasswordChanged(pw) => {
                if let Some(ManagerModal::Export(st)) = &mut self.modal {
                    st.password = pw;
                    st.error = None;
                }
                Task::none()
            }
            ModalMsg::ExportToggleShowPassword => {
                if let Some(ManagerModal::Export(st)) = &mut self.modal {
                    st.show_password = !st.show_password;
                }
                Task::none()
            }
            ModalMsg::ExportSubmit => self.submit_export(),

            ModalMsg::ImportBrowseFile => Task::perform(
                async {
                    let Some(handle) = rfd::AsyncFileDialog::new()
                        .set_title("Open Glyph Encrypted Backup (.glyph)")
                        .add_filter("Glyph Backup", &["glyph"])
                        .pick_file()
                        .await
                    else {
                        return Ok(None);
                    };
                    let path = handle.path().to_path_buf();
                    let content = tokio::fs::read_to_string(&path)
                        .await
                        .map_err(|e| format!("Failed to read .glyph file: {e}"))?;
                    Ok(Some((path.display().to_string(), content)))
                },
                Message::ImportFileLoaded,
            ),
            ModalMsg::ImportPasswordChanged(pw) => {
                if let Some(ManagerModal::Import(st)) = &mut self.modal {
                    st.password = pw;
                    st.error = None;
                }
                Task::none()
            }
            ModalMsg::ImportToggleShowPassword => {
                if let Some(ManagerModal::Import(st)) = &mut self.modal {
                    st.show_password = !st.show_password;
                }
                Task::none()
            }
            ModalMsg::ImportDecryptSubmit => {
                let Some(ManagerModal::Import(st)) = &mut self.modal else {
                    return Task::none();
                };
                let Some(content) = st.encrypted_content.clone() else {
                    st.error = Some("Choose a .glyph file first.".into());
                    return Task::none();
                };
                if st.busy {
                    return Task::none();
                }
                let pw = st.password.clone();
                st.busy = true;
                // The dialog shows its own progress line while `busy` is set.
                st.error = None;
                Task::perform(
                    vault_job(&self.vault, move |v| v.decode_import_servers(&content, &pw)),
                    Message::ImportDecoded,
                )
            }
            ModalMsg::ImportBackToUnlock => {
                if let Some(ManagerModal::Import(st)) = &mut self.modal {
                    st.step = ImportStep::UnlockFile;
                    st.selected_indices.clear();
                    st.error = None;
                }
                Task::none()
            }
            ModalMsg::ImportToggleServer(idx, checked) => {
                if let Some(ManagerModal::Import(st)) = &mut self.modal {
                    if checked {
                        st.selected_indices.insert(idx);
                    } else {
                        st.selected_indices.remove(&idx);
                    }
                }
                Task::none()
            }
            ModalMsg::ImportSelectAll => {
                if let Some(ManagerModal::Import(st)) = &mut self.modal {
                    if let ImportStep::SelectServers(list) = &st.step {
                        st.selected_indices = (0..list.len()).collect();
                    }
                }
                Task::none()
            }
            ModalMsg::ImportDeselectAll => {
                if let Some(ManagerModal::Import(st)) = &mut self.modal {
                    st.selected_indices.clear();
                }
                Task::none()
            }
            ModalMsg::ImportConfirmSubmit => self.confirm_import(),

            // SSH Key Vault
            ModalMsg::SshKeyToggleGenerate => {
                if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
                    st.show_generate = !st.show_generate;
                    if st.show_generate {
                        st.show_import = false;
                    }
                    st.error = None;
                    st.status = None;
                }
                Task::none()
            }
            ModalMsg::SshKeyToggleImport => {
                if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
                    st.show_import = !st.show_import;
                    if st.show_import {
                        st.show_generate = false;
                    }
                    st.error = None;
                    st.status = None;
                }
                Task::none()
            }
            ModalMsg::SshKeyGenName(v) => {
                if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
                    st.gen_name = v;
                }
                Task::none()
            }
            ModalMsg::SshKeyGenAlgo(a) => {
                if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
                    st.gen_algo = a;
                }
                Task::none()
            }
            ModalMsg::SshKeyGenPass(v) => {
                if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
                    st.gen_passphrase = v;
                }
                Task::none()
            }
            ModalMsg::SshKeyGenToggleShowPass => {
                if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
                    st.show_gen_pass = !st.show_gen_pass;
                }
                Task::none()
            }
            ModalMsg::SshKeyGenSubmit => self.submit_ssh_key_generate(),
            ModalMsg::SshKeyImpName(v) => {
                if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
                    st.imp_name = v;
                }
                Task::none()
            }
            ModalMsg::SshKeyImpBrowseFile => Task::perform(
                async {
                    let Some(handle) = rfd::AsyncFileDialog::new()
                        .set_title("Import OpenSSH Private Key")
                        .pick_file()
                        .await
                    else {
                        return Ok(None);
                    };
                    let path = handle.path().to_path_buf();
                    let pem = tokio::fs::read_to_string(&path)
                        .await
                        .map_err(|e| format!("Failed to read SSH key file: {e}"))?;
                    Ok(Some((path.display().to_string(), pem)))
                },
                Message::SshKeyFileLoaded,
            ),
            ModalMsg::SshKeyImpPass(v) => {
                if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
                    st.imp_passphrase = v;
                }
                Task::none()
            }
            ModalMsg::SshKeyImpToggleShowPass => {
                if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
                    st.show_imp_pass = !st.show_imp_pass;
                }
                Task::none()
            }
            ModalMsg::SshKeyImpSubmit => self.submit_ssh_key_import(),
            ModalMsg::SshKeyCopyPublic(kid) => {
                if let Some(pub_key) = self.with_vault(|v| v.get_ssh_key_public(&kid)) {
                    clipboard_set(pub_key);
                    if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
                        st.copied_key_id = Some(kid);
                        st.error = None;
                        st.status = Some("Public key copied to clipboard.".into());
                    }
                }
                Task::none()
            }
            ModalMsg::SshKeyToggleDeploy(kid) => {
                if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
                    if st.deploy_key_id.as_deref() == Some(kid.as_str()) {
                        st.deploy_key_id = None;
                    } else {
                        st.deploy_key_id = Some(kid);
                        if st.deploy_server_id.is_none() {
                            st.deploy_server_id = self.servers.first().map(|s| s.id.clone());
                        }
                    }
                    st.error = None;
                }
                Task::none()
            }
            ModalMsg::SshKeySelectDeployServer(opt) => {
                if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
                    st.deploy_server_id = Some(opt.id);
                }
                Task::none()
            }
            ModalMsg::SshKeyDeploySubmit => self.submit_ssh_key_deploy(),
            ModalMsg::CancelConfirm => {
                if let Some(modal) = &mut self.modal {
                    modal.cancel_pending_confirm();
                }
                Task::none()
            }
            ModalMsg::SshKeyAskDelete(kid) => self.ask_delete_ssh_key(kid),
            ModalMsg::AskRemoveKnownHost(host_port) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.confirm_remove_host.ask(host_port);
                    st.known_hosts_error = None;
                }
                Task::none()
            }
            ModalMsg::SshKeyDelete(kid) => self.delete_ssh_key(kid),

            ModalMsg::RespondHostKey(pid, accept) => self.respond_host_key(pid, accept),

            ModalMsg::AuthPromptInput(idx, value) => {
                if let Some(ManagerModal::Connecting(st)) = &mut self.modal {
                    if let Some(answer) =
                        st.auth_prompt.as_mut().and_then(|p| p.answers.get_mut(idx))
                    {
                        *answer = value;
                    }
                }
                Task::none()
            }

            ModalMsg::RespondAuthPrompt(pid, submit) => self.respond_auth_prompt(pid, submit),

            ModalMsg::ConnectingRetry => self.retry_connecting(),

            ModalMsg::SelectSettingsTab(tab) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.active_tab = tab;
                    st.mcp_status = None;
                    st.mcp_error = None;
                    st.ui_mode_status = None;
                    st.ui_mode_error = None;
                }
                Task::none()
            }
            ModalMsg::SetUiLaunchMode(mode) => self.set_ui_launch_mode(mode),
            ModalMsg::LaunchTerminalTuiNow => self.launch_terminal_tui_now(),
            ModalMsg::RemoveKnownHost(host_port) => self.remove_known_host(host_port),
            ModalMsg::RefreshMcpClients => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.clients = scan_mcp_clients();
                    st.mcp_error = None;
                }
                Task::none()
            }
            ModalMsg::AutoInstallMcp(client_id) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    let bin = PathBuf::from(&st.mcp_bin_path);
                    match auto_install_mcp_client(client_id, &bin) {
                        Ok(written) => {
                            st.clients = scan_mcp_clients();
                            st.mcp_error = None;
                            st.mcp_status = Some(format!(
                                "Configured {} ({})",
                                client_id.display_name(),
                                written.display()
                            ));
                        }
                        Err(e) => {
                            st.mcp_status = None;
                            st.mcp_error = Some(e.to_string());
                        }
                    }
                }
                Task::none()
            }
            ModalMsg::ToggleMcpSnippet(cid) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.expanded_snippet = if st.expanded_snippet == Some(cid) {
                        None
                    } else {
                        Some(cid)
                    };
                }
                Task::none()
            }
            ModalMsg::CopyMcpSnippet(cid) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    if let Some(info) = st.clients.iter().find(|c| c.id == cid) {
                        let snippet =
                            build_config_snippet(info.format, None, Path::new(&st.mcp_bin_path));
                        clipboard_set(snippet);
                        st.copied_snippet = Some(cid);
                    }
                }
                Task::none()
            }
            ModalMsg::ToggleCustomMcp => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.show_custom = !st.show_custom;
                }
                Task::none()
            }
            ModalMsg::CustomMcpPathChanged(p) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.custom_path = p;
                }
                Task::none()
            }
            ModalMsg::BrowseCustomMcpPath => Task::perform(
                async {
                    rfd::AsyncFileDialog::new()
                        .set_title("Select AI Client JSON Config")
                        .add_filter("JSON Config", &["json"])
                        .pick_file()
                        .await
                        .map(|h| h.path().display().to_string())
                },
                Message::CustomMcpPathPicked,
            ),
            ModalMsg::CustomMcpFormatChanged(fmt) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.custom_format = fmt;
                }
                Task::none()
            }
            ModalMsg::CustomMcpKeyChanged(k) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.custom_key = k;
                }
                Task::none()
            }
            ModalMsg::WriteCustomMcp => self.write_custom_mcp(),
            ModalMsg::AgentAccessModeChanged(mode) => {
                self.change_agent_access(|s| s.mode = mode);
                Task::none()
            }
            ModalMsg::AgentAutoTrustHostKeysToggled(on) => {
                self.change_agent_access(|s| s.auto_trust_new_host_keys = on);
                Task::none()
            }
            ModalMsg::AgentWideRemoteTunnelsToggled(on) => {
                self.change_agent_access(|s| s.allow_non_loopback_remote_tunnels = on);
                Task::none()
            }
            ModalMsg::OpenMobileFromSettings => self.open_mobile_modal(),
            ModalMsg::CheckUpdates => self.trigger_manual_update_check(),
            ModalMsg::OpenUpdateModal => {
                self.modal = None;
                self.updater.modal_open = true;
                Task::none()
            }
            ModalMsg::StartUpdateDownload => {
                self.modal = None;
                self.start_update_download()
            }
            ModalMsg::InstallDownloadedUpdate => {
                self.modal = None;
                self.install_downloaded_update()
            }
            ModalMsg::OpenUpdateReleaseUrl(url) => {
                titlebar::open_url_in_browser(&url);
                Task::none()
            }

            // Mobile APK QR Modal
            ModalMsg::SelectMobileQrMode(mode) => {
                if let Some(ManagerModal::Mobile(st)) = &mut self.modal {
                    st.qr_mode = mode;
                    st.copied = false;
                    st.refresh_qr();
                }
                Task::none()
            }
            ModalMsg::CopyMobileUrl => {
                if let Some(ManagerModal::Mobile(st)) = &mut self.modal {
                    clipboard_set(st.active_url().to_string());
                    st.copied = true;
                }
                Task::none()
            }
            ModalMsg::OpenMobileUrl => {
                if let Some(ManagerModal::Mobile(st)) = &self.modal {
                    titlebar::open_url_in_browser(st.active_url());
                }
                Task::none()
            }
        }
    }

    fn confirm_delete_server(&mut self, server_id: String) -> Task<Message> {
        if let Err(e) = self.vault_write("delete the server", |v| v.delete_server(&server_id)) {
            // Still listed, so say so instead of closing as if it were gone.
            self.disconnect_banner = Some(e);
            self.modal = None;
            self.refresh_vault_cache();
            return Task::none();
        }
        self.logger.push(
            LogLevel::Warning,
            "Vault",
            format!("Deleted server {server_id} from vault"),
        );
        if matches!(&self.form, Some(f) if f.editing_id.as_deref() == Some(server_id.as_str())) {
            self.form = None;
        }
        self.modal = None;
        self.refresh_vault_cache();
        Task::none()
    }

    fn submit_export(&mut self) -> Task<Message> {
        let Some(ManagerModal::Export(st)) = &mut self.modal else {
            return Task::none();
        };
        if st.selected_ids.is_empty() {
            st.error = Some("Select at least one server to export.".into());
            return Task::none();
        }
        if let Some(problem) = crate::ui::modals::export_password_error(&st.password) {
            st.error = Some(problem.into());
            return Task::none();
        }
        if st.busy {
            return Task::none();
        }
        let ids: Vec<String> = st.selected_ids.iter().cloned().collect();
        let pw = st.password.clone();
        st.busy = true;
        st.error = None;
        st.status = Some("Encrypting the server export...".into());
        // Key derivation takes a while by design; it runs off the UI thread.
        let encrypt = vault_job(&self.vault, move |v| {
            v.export_servers_encrypted(&pw, Some(&ids))
        });
        Task::perform(
            async move {
                let encrypted_payload = encrypt.await?;
                let Some(handle) = rfd::AsyncFileDialog::new()
                    .set_title("Export Glyph Encrypted Backup")
                    .add_filter("Glyph Encrypted Backup", &["glyph"])
                    .set_file_name("glyph-servers.glyph")
                    .save_file()
                    .await
                else {
                    return Ok(None);
                };
                let path = handle.path().to_path_buf();
                tokio::fs::write(&path, encrypted_payload.as_bytes())
                    .await
                    .map_err(|e| format!("Failed to write export file: {e}"))?;
                Ok(Some(path.display().to_string()))
            },
            Message::ExportFinished,
        )
    }

    fn confirm_import(&mut self) -> Task<Message> {
        let chosen_opt = match &self.modal {
            Some(ManagerModal::Import(st)) => match &st.step {
                ImportStep::SelectServers(list) => Some(
                    list.iter()
                        .enumerate()
                        .filter(|(i, _)| st.selected_indices.contains(i))
                        .map(|(_, s)| s.clone())
                        .collect::<Vec<ServerEntry>>(),
                ),
                _ => None,
            },
            _ => return Task::none(),
        };
        if let Some(chosen) = chosen_opt {
            let res = self.with_vault(|v| v.import_servers(chosen));
            match res {
                Ok(report) => {
                    self.logger.push(
                        LogLevel::Success,
                        "Vault",
                        format!("Imported {} server(s) from a .glyph file", report.added),
                    );
                    if report.missing.is_empty() {
                        self.modal = None;
                    } else if let Some(ManagerModal::Import(st)) = &mut self.modal {
                        st.password.clear();
                        st.error = None;
                        st.step = ImportStep::Finished(report);
                    }
                    self.refresh_vault_cache();
                }
                Err(e) => {
                    if let Some(ManagerModal::Import(st)) = &mut self.modal {
                        st.error = Some(e.to_string());
                    }
                }
            }
        }
        Task::none()
    }

    fn set_ui_launch_mode(&mut self, mode: glyph_core::ui_prefs::UiLaunchMode) -> Task<Message> {
        match glyph_core::ui_prefs::write_ui_launch_mode(mode) {
            Ok(_) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.ui_launch_mode = mode;
                    st.ui_mode_error = None;
                    st.ui_mode_status =
                        Some(format!("Default launch interface set to: {}", mode.label()));
                }
                self.logger.push(
                    LogLevel::Success,
                    "UI",
                    format!("Default launch interface set to {}", mode.label()),
                );
            }
            Err(e) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.ui_mode_status = None;
                    st.ui_mode_error = Some(e.to_string());
                }
                self.logger.push(
                    LogLevel::Error,
                    "UI",
                    format!("Failed saving default launch mode: {e}"),
                );
            }
        }
        Task::none()
    }

    fn launch_terminal_tui_now(&mut self) -> Task<Message> {
        match glyph_core::ui_prefs::spawn_terminal_tui() {
            Ok(path) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.ui_mode_error = None;
                    st.ui_mode_status =
                        Some(format!("Opened Terminal TUI window ({})", path.display()));
                }
                self.logger.push(
                    LogLevel::Success,
                    "UI",
                    format!("Launched Terminal UI (TUI): {}", path.display()),
                );
            }
            Err(e) => {
                if let Some(ManagerModal::Settings(st)) = &mut self.modal {
                    st.ui_mode_status = None;
                    st.ui_mode_error = Some(e.to_string());
                }
                self.logger.push(
                    LogLevel::Error,
                    "UI",
                    format!("Failed launching Terminal UI (TUI): {e}"),
                );
            }
        }
        Task::none()
    }

    fn remove_known_host(&mut self, host_port: String) -> Task<Message> {
        let asked = match &mut self.modal {
            Some(ManagerModal::Settings(st)) => st.confirm_remove_host.confirm(&host_port),
            _ => false,
        };
        if !asked {
            return Task::none();
        }
        // If this fails the host is still trusted; the user has to know.
        let res = self.vault_write("remove the trusted host key", |v| {
            v.remove_known_host(&host_port)
        });
        self.refresh_vault_cache();
        if let Some(ManagerModal::Settings(st)) = &mut self.modal {
            st.known_hosts_error = res.err();
        }
        Task::none()
    }

    fn write_custom_mcp(&mut self) -> Task<Message> {
        if let Some(ManagerModal::Settings(st)) = &mut self.modal {
            let target = st.custom_path.trim().to_string();
            if target.is_empty() {
                st.mcp_error = Some("Enter or browse a JSON config file path first.".into());
                return Task::none();
            }
            let bin = PathBuf::from(&st.mcp_bin_path);
            match write_mcp_config_at(
                Path::new(&target),
                st.custom_format,
                Some(&st.custom_key),
                &bin,
            ) {
                Ok(()) => {
                    st.clients = scan_mcp_clients();
                    st.mcp_error = None;
                    st.mcp_status = Some(format!("Wrote glyph_mcp entry into {target}"));
                }
                Err(e) => {
                    st.mcp_status = None;
                    st.mcp_error = Some(e.to_string());
                }
            }
        }
        Task::none()
    }

    pub(super) fn open_mobile_modal(&mut self) -> Task<Message> {
        self.modal = Some(ManagerModal::Mobile(MobileModalState::default()));
        Task::perform(
            async {
                fetch_latest_release("TheLunatic1/glyph-app", Some(".apk"))
                    .await
                    .map_err(|e| e.to_string())
            },
            Message::MobileReleaseFetched,
        )
    }

    pub(super) fn on_import_decoded(
        &mut self,
        res: Result<Vec<ServerEntry>, String>,
    ) -> Task<Message> {
        if let Some(ManagerModal::Import(st)) = &mut self.modal {
            st.busy = false;
            match res {
                Ok(list) => {
                    st.selected_indices = (0..list.len()).collect();
                    st.step = ImportStep::SelectServers(list);
                    st.error = None;
                }
                Err(e) => st.error = Some(e),
            }
        }
        Task::none()
    }

    pub(super) fn on_export_finished(
        &mut self,
        res: Result<Option<String>, String>,
    ) -> Task<Message> {
        if let Some(ManagerModal::Export(st)) = &mut self.modal {
            st.busy = false;
            match res {
                Ok(Some(path)) => {
                    st.error = None;
                    st.status = Some(format!("Servers exported to {path}"));
                }
                Ok(None) => {}
                Err(e) => {
                    st.status = None;
                    st.error = Some(e);
                }
            }
        }
        Task::none()
    }

    pub(super) fn on_import_file_loaded(
        &mut self,
        res: Result<Option<(String, String)>, String>,
    ) -> Task<Message> {
        if let Some(ManagerModal::Import(st)) = &mut self.modal {
            match res {
                Ok(Some((path, content))) => {
                    st.file_path = Some(path);
                    st.encrypted_content = Some(content);
                    st.error = None;
                }
                Ok(None) => {}
                Err(e) => st.error = Some(e),
            }
        }
        Task::none()
    }

    pub(super) fn on_mobile_release_fetched(
        &mut self,
        res: Result<ReleaseInfo, String>,
    ) -> Task<Message> {
        if let Some(ManagerModal::Mobile(st)) = &mut self.modal {
            st.loading = false;
            match res {
                Ok(rel) => {
                    st.latest_version = Some(rel.tag_name);
                    st.direct_apk_url = rel.download_url;
                    st.page_url = rel.html_url;
                    st.error = None;
                    st.refresh_qr();
                }
                Err(e) => {
                    st.error = Some(format!(
                        "Offline / rate-limited ({e}); showing Releases page URL."
                    ));
                    st.refresh_qr();
                }
            }
        }
        Task::none()
    }

    pub(super) fn on_local_api_started(&mut self, res: Result<u16, String>) -> Task<Message> {
        self.api_start_error = res.as_ref().err().cloned();
        if let Some(ManagerModal::Settings(st)) = &mut self.modal {
            st.api_state = res.as_ref().map(|_| ()).map_err(Clone::clone);
        }
        match res {
            Ok(port) => {
                self.logger.push(
                    LogLevel::Success,
                    "API",
                    format!("Local MCP control API listening on 127.0.0.1:{port}"),
                );
            }
            Err(e) => {
                log::warn!("Glyph Local API failed to start: {e}");
                self.logger.push(
                    LogLevel::Error,
                    "API",
                    format!("Local API failed to start: {e}"),
                );
            }
        }
        Task::none()
    }
}
