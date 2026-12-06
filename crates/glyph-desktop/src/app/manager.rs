//! The main (manager) window: host list, filters, the host form and the
//! buttons that open dialogs, terminals and connections.

use super::*;

impl GlyphApp {
    pub(crate) fn handle_manager_msg(&mut self, msg: ManagerMsg) -> Task<Message> {
        match msg {
            ManagerMsg::DismissDisconnectBanner => {
                self.disconnect_banner = None;
                Task::none()
            }
            ManagerMsg::SearchChanged(q) => {
                self.manager_search = q;
                Task::none()
            }
            ManagerMsg::OpenPalette => {
                self.palette.open = true;
                self.palette.query.clear();
                self.palette.selected_idx = 0;
                self.rebuild_palette();
                Task::none()
            }
            ManagerMsg::LockVaultNow => {
                self.locked = true;
                self.lock_screen = crate::ui::lock_screen::LockScreenState::default();
                Task::none()
            }
            ManagerMsg::OpenMobileModal => self.open_mobile_modal(),
            ManagerMsg::OpenSshKeysModal => {
                self.modal = Some(ManagerModal::SshKeys(SshKeysModalState::default()));
                Task::none()
            }
            ManagerMsg::OpenIdentitiesModal => {
                self.host_modal_window = self.manager_window;
                self.host_modal = Some(crate::ui::host_modals::HostModal::Identities(
                    crate::ui::host_modals::IdentitiesModalState::default(),
                ));
                Task::none()
            }
            ManagerMsg::OpenImportHostsModal => {
                self.host_modal_window = self.manager_window;
                self.host_modal = Some(crate::ui::host_modals::HostModal::ImportHosts(
                    crate::ui::host_modals::HostImportModalState::default(),
                ));
                Task::none()
            }
            ManagerMsg::SelectGroupFilter(gid) => {
                self.selected_group_filter = gid;
                Task::none()
            }
            ManagerMsg::SelectTagFilter(tag) => {
                self.selected_tag_filter = tag;
                Task::none()
            }
            ManagerMsg::FocusActiveServer(server_id) => {
                if let Some((&wid, _)) = self
                    .server_windows
                    .iter()
                    .find(|(_, s)| s.server.id == server_id)
                {
                    return self.reveal_server_window(wid);
                }
                Task::none()
            }
            ManagerMsg::OpenNewGroupModal => {
                self.host_modal_window = self.manager_window;
                self.host_modal = Some(crate::ui::host_modals::HostModal::Group(
                    crate::ui::host_modals::GroupModalState {
                        parent_id: self.selected_group_filter.clone(),
                        ..Default::default()
                    },
                ));
                Task::none()
            }
            ManagerMsg::OpenEditGroupModal(gid) => {
                self.open_edit_group_modal(&gid);
                Task::none()
            }
            ManagerMsg::OpenLocalTerminal => {
                self.open_quick_terminal(crate::ui::quick_terminal::QuickProtocol::LocalShell)
            }
            ManagerMsg::OpenTerminalTui => {
                match glyph_core::ui_prefs::spawn_terminal_tui() {
                    Ok(path) => {
                        self.logger.push(
                            LogLevel::Success,
                            "UI",
                            format!("Launched Terminal UI (TUI): {}", path.display()),
                        );
                    }
                    Err(e) => {
                        self.logger.push(
                            LogLevel::Error,
                            "UI",
                            format!("Failed launching Terminal UI (TUI): {e}"),
                        );
                    }
                }
                Task::none()
            }
            ManagerMsg::OpenSerialConsole => {
                self.open_quick_terminal(crate::ui::quick_terminal::QuickProtocol::Serial)
            }
            ManagerMsg::OpenTelnetConsole => {
                self.open_quick_terminal(crate::ui::quick_terminal::QuickProtocol::Telnet)
            }
            ManagerMsg::OpenImportModal => {
                self.modal = Some(ManagerModal::Import(ImportModalState::default()));
                Task::none()
            }
            ManagerMsg::OpenExportModal => {
                self.modal = Some(ManagerModal::Export(ExportModalState::new(&self.servers)));
                Task::none()
            }
            ManagerMsg::OpenSettingsModal => {
                self.open_settings_modal_tab(crate::ui::modals::SettingsTab::Interface);
                Task::none()
            }
            ManagerMsg::ToggleAddForm => {
                if matches!(&self.form, Some(f) if f.editing_id.is_none()) {
                    self.form = None;
                } else {
                    self.form = Some(ServerFormState {
                        group_id: self.selected_group_filter.clone(),
                        ..Default::default()
                    });
                }
                Task::none()
            }
            ManagerMsg::StartEditServer(id) => {
                if let Some(srv) = self.servers.iter().find(|s| s.id == id) {
                    self.form = Some(ServerFormState::from_summary(srv));
                }
                Task::none()
            }
            ManagerMsg::RequestDeleteServer(id) => {
                if let Some(srv) = self.servers.iter().find(|s| s.id == id) {
                    self.modal = Some(ManagerModal::DeleteConfirm(DeleteConfirmState {
                        server_id: srv.id.clone(),
                        server_name: display_server_name(srv),
                        host: srv.host.clone(),
                        // Named before the delete, not discovered after it.
                        dependants: crate::ui::inherit::jump_dependants(
                            &srv.id,
                            &self.servers,
                            &self.groups,
                        )
                        .describe(),
                    }));
                }
                Task::none()
            }
            ManagerMsg::ConnectServer(id) => {
                self.disconnect_banner = None;
                self.start_connect(id)
            }
            ManagerMsg::CancelForm => {
                self.form = None;
                Task::none()
            }
            ManagerMsg::FormNameChanged(v) => {
                if let Some(f) = &mut self.form {
                    f.name = v;
                }
                Task::none()
            }
            ManagerMsg::FormHostChanged(v) => {
                if let Some(f) = &mut self.form {
                    f.host = v;
                }
                Task::none()
            }
            ManagerMsg::FormPortChanged(v) => {
                if let Some(f) = &mut self.form {
                    f.port = v;
                }
                Task::none()
            }
            ManagerMsg::FormUsernameChanged(v) => {
                if let Some(f) = &mut self.form {
                    f.username = v;
                }
                Task::none()
            }
            ManagerMsg::FormPasswordChanged(v) => {
                if let Some(f) = &mut self.form {
                    f.password = v;
                }
                Task::none()
            }
            ManagerMsg::FormToggleShowPassword => {
                if let Some(f) = &mut self.form {
                    f.show_password = !f.show_password;
                }
                Task::none()
            }
            ManagerMsg::FormAuthMethodChanged(am) => {
                if let Some(f) = &mut self.form {
                    f.auth_method = am;
                    if am == AuthMethod::VaultKey || am == AuthMethod::KeyFile {
                        f.show_advanced = true;
                    }
                }
                Task::none()
            }
            ManagerMsg::FormToggleAdvanced => {
                if let Some(f) = &mut self.form {
                    f.show_advanced = !f.show_advanced;
                }
                Task::none()
            }
            ManagerMsg::FormSelectVaultKey(pick) => {
                if let Some(f) = &mut self.form {
                    f.ssh_key_id = pick.id.clone();
                    if f.ssh_key_id.is_some() {
                        f.auth_method = AuthMethod::VaultKey;
                    }
                }
                Task::none()
            }
            ManagerMsg::FormPrivateKeyPathChanged(v) => {
                if let Some(f) = &mut self.form {
                    f.private_key_path = v;
                }
                Task::none()
            }
            ManagerMsg::FormBrowsePrivateKey => Task::perform(
                async {
                    rfd::AsyncFileDialog::new()
                        .set_title("Select SSH Private Key")
                        .pick_file()
                        .await
                        .map(|h| h.path().display().to_string())
                },
                Message::FormPrivateKeyPicked,
            ),
            ManagerMsg::FormPassphraseChanged(v) => {
                if let Some(f) = &mut self.form {
                    f.passphrase = v;
                }
                Task::none()
            }
            ManagerMsg::FormToggleShowPassphrase => {
                if let Some(f) = &mut self.form {
                    f.show_passphrase = !f.show_passphrase;
                }
                Task::none()
            }
            ManagerMsg::FormZerotierChanged(v) => {
                if let Some(f) = &mut self.form {
                    f.zerotier = v;
                }
                Task::none()
            }
            ManagerMsg::FormSelectProxyJump(pick) => {
                if let Some(f) = &mut self.form {
                    f.proxy_jump_id = pick.id;
                }
                Task::none()
            }
            ManagerMsg::FormSelectGroup(pick) => {
                if let Some(f) = &mut self.form {
                    f.group_id = pick.id;
                }
                Task::none()
            }
            ManagerMsg::FormSelectIdentity(pick) => {
                if let Some(f) = &mut self.form {
                    f.identity_id = pick.id;
                }
                Task::none()
            }
            ManagerMsg::FormTagsChanged(v) => {
                if let Some(f) = &mut self.form {
                    f.tags = v;
                }
                Task::none()
            }
            ManagerMsg::FormForwardAgentToggled(v) => {
                if let Some(f) = &mut self.form {
                    f.forward_agent = v;
                }
                Task::none()
            }
            ManagerMsg::FormAutoLogToggled(v) => {
                if let Some(f) = &mut self.form {
                    f.auto_log = v;
                }
                Task::none()
            }
            ManagerMsg::FormKeepaliveChanged(v) => {
                if let Some(f) = &mut self.form {
                    f.keepalive_secs = v;
                }
                Task::none()
            }
            ManagerMsg::FormStartupCommandChanged(v) => {
                if let Some(f) = &mut self.form {
                    f.startup_command = v;
                }
                Task::none()
            }
            ManagerMsg::FormEnvVarsChanged(v) => {
                if let Some(f) = &mut self.form {
                    f.env_vars = v;
                }
                Task::none()
            }
            ManagerMsg::FormPortKnockChanged(v) => {
                if let Some(f) = &mut self.form {
                    f.port_knock = v;
                }
                Task::none()
            }
            ManagerMsg::SubmitForm => {
                self.submit_server_form();
                Task::none()
            }
        }
    }

    fn open_edit_group_modal(&mut self, gid: &str) {
        if let Some(grp) = self.groups.iter().find(|g| g.id == gid).cloned() {
            self.host_modal_window = self.manager_window;
            self.host_modal = Some(crate::ui::host_modals::HostModal::Group(
                crate::ui::host_modals::GroupModalState {
                    editing_id: Some(grp.id),
                    name: grp.name,
                    parent_id: grp.parent_id,
                    identity_id: grp.identity_id,
                    proxy_jump_id: grp.proxy_jump_id,
                    // Empty when the group sets no port; showing 22
                    // here would write 22 back on the next save.
                    default_port: grp.default_port.map(|p| p.to_string()).unwrap_or_default(),
                    tags: grp.tags.join(", "),
                    error: None,
                    confirm_delete: false,
                },
            ));
        }
    }

    /// Saves the host form: a new host, or the changes to the one being edited.
    fn submit_server_form(&mut self) {
        if let Some(f) = &mut self.form {
            match f.to_input(&self.groups) {
                Ok(input) => {
                    let saved_host = input.host.clone();
                    let res = self
                        .vault
                        .lock()
                        .map_err(|_| anyhow::anyhow!("Vault busy"))
                        .and_then(|mut v| {
                            if let Some(id) = input.id.clone() {
                                v.edit_server(&id, input)
                            } else {
                                v.add_server(input).map(|_| ())
                            }
                        });
                    match res {
                        Ok(()) => {
                            self.logger.push(
                                LogLevel::Success,
                                "Vault",
                                format!("Saved host configuration: {saved_host}"),
                            );
                            self.form = None;
                            self.refresh_vault_cache();
                        }
                        Err(e) => {
                            self.logger.push(LogLevel::Error, "Vault", e.to_string());
                            f.error = Some(e.to_string());
                        }
                    }
                }
                Err(err) => f.error = Some(err),
            }
        }
    }
}
