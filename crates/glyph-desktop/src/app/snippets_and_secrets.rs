//! A server window's snippet list and its secrets page. Running snippets and
//! snippet packages are in `host_and_snippet_handlers.rs`.

use super::*;

impl GlyphApp {
    pub(super) fn handle_commands_msg(
        &mut self,
        wid: window::Id,
        msg: CommandsPageMsg,
    ) -> Task<Message> {
        let Some(srv) = self.server_windows.get_mut(&wid) else {
            return Task::none();
        };
        let sid = srv.server.id.clone();

        match msg {
            msg @ (CommandsPageMsg::AskDelete(_)
            | CommandsPageMsg::CancelDelete
            | CommandsPageMsg::SwitchSubView(_)
            | CommandsPageMsg::Run(..)
            | CommandsPageMsg::RunPackageSnippet(..)
            | CommandsPageMsg::RunOnGroup(..)
            | CommandsPageMsg::SelectPackage(_)
            | CommandsPageMsg::ToggleNewPackageForm
            | CommandsPageMsg::NewPackageNameInput(_)
            | CommandsPageMsg::NewPackageDescInput(_)
            | CommandsPageMsg::AddPackageSubmit
            | CommandsPageMsg::DeletePackage(_)
            | CommandsPageMsg::AddPackageSnippetSubmit
            | CommandsPageMsg::DeletePackageSnippet(..)) => {
                self.handle_snippet_runs_and_packages_msg(wid, msg);
            }
            CommandsPageMsg::NameInput(v) => srv.commands.new_name = v,
            CommandsPageMsg::CmdInput(v) => srv.commands.new_cmd = v,
            CommandsPageMsg::AddSubmit => {
                let name = srv.commands.new_name.trim().to_string();
                let cmd = srv.commands.new_cmd.trim().to_string();
                if name.is_empty() || cmd.is_empty() {
                    srv.commands.error =
                        Some("Enter both a Snippet Name and Shell Command.".into());
                    return Task::none();
                }
                let res = self
                    .vault
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Vault busy"))
                    .and_then(|mut v| {
                        v.add_command(&sid, &name, &cmd)?;
                        Ok(v.list_commands(&sid))
                    });
                match res {
                    Ok(list) => {
                        srv.cached_commands = list;
                        srv.commands.new_name.clear();
                        srv.commands.new_cmd.clear();
                        srv.commands.error = None;
                    }
                    Err(e) => srv.commands.error = Some(e.to_string()),
                }
            }
            CommandsPageMsg::Delete(id) => {
                // A delete acts only for the snippet whose "Delete?" question is
                // on screen; the first click on a bin only shows that question.
                if !srv
                    .commands
                    .confirm_delete
                    .confirm(&crate::ui::commands_page::snippet_key(id))
                {
                    return Task::none();
                }
                let res = self
                    .vault
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Vault busy"))
                    .and_then(|mut v| {
                        let r = v.remove_command(&sid, id);
                        srv.cached_commands = v.list_commands(&sid);
                        r.map(|_| ())
                    });
                srv.commands.error = res
                    .err()
                    .map(|e| format!("The snippet could not be deleted: {e:#}"));
            }
        }
        Task::none()
    }

    pub(super) fn handle_secrets_msg(
        &mut self,
        wid: window::Id,
        msg: SecretsPageMsg,
    ) -> Task<Message> {
        let Some(srv) = self.server_windows.get_mut(&wid) else {
            return Task::none();
        };
        let sid = srv.server.id.clone();

        match msg {
            SecretsPageMsg::NameInput(v) => srv.secrets.new_name = v,
            SecretsPageMsg::ValueInput(v) => srv.secrets.new_value = v,
            SecretsPageMsg::ToggleShowValue => srv.secrets.show_value = !srv.secrets.show_value,
            SecretsPageMsg::AddSubmit => {
                let name = srv.secrets.new_name.trim().to_string();
                let val = srv.secrets.new_value.clone();
                if name.is_empty() || val.is_empty() {
                    srv.secrets.error =
                        Some("Both Secret Alias and Secret Value are required.".into());
                    return Task::none();
                }
                let res = self
                    .vault
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Vault busy"))
                    .and_then(|mut v| {
                        v.add_secret(&sid, &name, &val)?;
                        Ok(v.list_secrets(&sid))
                    });
                match res {
                    Ok(list) => {
                        srv.cached_secrets = list;
                        srv.secrets.new_name.clear();
                        srv.secrets.new_value.clear();
                        srv.secrets.error = None;
                        srv.secrets.status = Some(format!("Stored encrypted secret \"{name}\"."));
                    }
                    Err(e) => srv.secrets.error = Some(e.to_string()),
                }
            }
            SecretsPageMsg::CopyValue(secret_id) => return self.copy_secret_value(wid, secret_id),
            SecretsPageMsg::AskDelete(secret_id) => srv.secrets.confirm_delete.ask(secret_id),
            SecretsPageMsg::CancelDelete => {
                srv.secrets.confirm_delete.cancel();
            }
            SecretsPageMsg::Delete(secret_id) => {
                // Only the item the question was shown for is deleted.
                if !srv.secrets.confirm_delete.confirm(&secret_id) {
                    return Task::none();
                }
                let res = self
                    .vault
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Vault busy"))
                    .and_then(|mut v| {
                        let r = v.delete_secret(&secret_id);
                        srv.cached_secrets = v.list_secrets(&sid);
                        r.map(|_| ())
                    });
                match res {
                    Ok(()) => {
                        srv.secrets.error = None;
                        srv.secrets.status = Some("Secret deleted.".to_string());
                    }
                    Err(e) => {
                        srv.secrets.status = None;
                        srv.secrets.error = Some(format!("The secret could not be deleted: {e:#}"));
                    }
                }
            }
            SecretsPageMsg::OpenExportModal => {
                srv.secrets.bundle_modal = Some(SecretsBundleMode::Export);
                srv.secrets.clear_bundle_passwords();
                srv.secrets.error = None;
                return focus_input(crate::ui::focus::SECRETS_BUNDLE_INPUT);
            }
            SecretsPageMsg::OpenImportModal => {
                srv.secrets.bundle_modal = Some(SecretsBundleMode::Import);
                srv.secrets.clear_bundle_passwords();
                srv.secrets.error = None;
                return focus_input(crate::ui::focus::SECRETS_BUNDLE_INPUT);
            }
            SecretsPageMsg::CloseBundleModal => {
                srv.secrets.bundle_modal = None;
                srv.secrets.clear_bundle_passwords();
            }
            SecretsPageMsg::BundlePasswordInput(pw) => srv.secrets.bundle_password = pw,
            SecretsPageMsg::ToggleBundlePassword => {
                srv.secrets.show_bundle_password = !srv.secrets.show_bundle_password;
            }
            SecretsPageMsg::BundleSubmit => return self.submit_secrets_bundle(wid),
        }
        Task::none()
    }

    /// Copies a secret's value and schedules clearing the clipboard.
    fn copy_secret_value(&mut self, wid: window::Id, secret_id: String) -> Task<Message> {
        let value = self
            .vault
            .lock()
            .map_err(|_| anyhow::anyhow!("Vault busy"))
            .and_then(|v| v.get_secret_value(&secret_id));
        let Some(srv) = self.server_windows.get_mut(&wid) else {
            return Task::none();
        };
        match value {
            Ok(Some(plain)) => {
                let hash = clipboard_fingerprint(&plain);
                if clipboard_set_secret(plain) {
                    let generation = self.clipboard_secret.map(|(g, _)| g + 1).unwrap_or(1);
                    self.clipboard_secret = Some((generation, hash));
                    srv.secrets.error = None;
                    srv.secrets.copied_id = Some(secret_id);
                    srv.secrets.status = Some(format!(
                        "Secret copied. The clipboard is cleared in {CLIPBOARD_SECRET_SECS} seconds if it still holds it."
                    ));
                    return Task::perform(
                        tokio::time::sleep(Duration::from_secs(CLIPBOARD_SECRET_SECS)),
                        move |()| Message::ClipboardClearDue(generation),
                    );
                }
                srv.secrets.error = Some("The clipboard is not available.".into());
            }
            Ok(None) => srv.secrets.error = Some("This secret no longer exists.".into()),
            Err(e) => {
                srv.secrets.error = Some(format!("The secret could not be decrypted: {e:#}"));
            }
        }
        Task::none()
    }

    /// Export or import of the encrypted secrets bundle, after the password check.
    fn submit_secrets_bundle(&mut self, wid: window::Id) -> Task<Message> {
        let Some(srv) = self.server_windows.get_mut(&wid) else {
            return Task::none();
        };
        let sid = srv.server.id.clone();
        let Some(mode) = srv.secrets.bundle_modal else {
            return Task::none();
        };
        let pw = srv.secrets.bundle_password.clone();
        if let Some(problem) = secrets_page::bundle_password_error(&pw) {
            srv.secrets.status = None;
            srv.secrets.error = Some(problem.to_string());
            return Task::none();
        }
        match mode {
            SecretsBundleMode::Export => {
                srv.secrets.error = None;
                srv.secrets.status = Some("Encrypting secrets...".into());
                // The key derivation runs on a worker thread.
                let encrypt =
                    vault_job(&self.vault, move |v| v.export_secrets_encrypted(&sid, &pw));
                Task::perform(
                    async move {
                        let payload = encrypt.await?;
                        let Some(h) = rfd::AsyncFileDialog::new()
                            .set_title("Export Encrypted Secrets")
                            .add_filter("Glyph Secrets", &["glyph"])
                            .set_file_name("glyph-secrets.glyph")
                            .save_file()
                            .await
                        else {
                            return Ok(None);
                        };
                        let p = h.path().to_path_buf();
                        tokio::fs::write(&p, payload.as_bytes())
                            .await
                            .map_err(|e| format!("Write failed: {e}"))?;
                        Ok(Some(p.display().to_string()))
                    },
                    move |r| Message::SecretsExportDone(wid, r),
                )
            }
            SecretsBundleMode::Import => Task::perform(
                async move {
                    let Some(h) = rfd::AsyncFileDialog::new()
                        .set_title("Import Encrypted Secrets (.glyph)")
                        .add_filter("Glyph Secrets", &["glyph"])
                        .pick_file()
                        .await
                    else {
                        return Ok(None);
                    };
                    let txt = tokio::fs::read_to_string(h.path())
                        .await
                        .map_err(|e| format!("Read failed: {e}"))?;
                    Ok(Some(txt))
                },
                move |r| Message::SecretsImportLoaded(wid, r),
            ),
        }
    }

    pub(super) fn on_secrets_export_done(
        &mut self,
        wid: window::Id,
        res: Result<Option<String>, String>,
    ) -> Task<Message> {
        if let Some(srv) = self.server_windows.get_mut(&wid) {
            srv.secrets.bundle_modal = None;
            srv.secrets.bundle_password.clear();
            match res {
                Ok(Some(path)) => {
                    srv.secrets.error = None;
                    srv.secrets.status = Some(format!("Secrets exported to {path}"));
                }
                Ok(None) => {}
                Err(e) => srv.secrets.error = Some(e),
            }
        }
        Task::none()
    }

    pub(super) fn on_secrets_import_loaded(
        &mut self,
        wid: window::Id,
        res: Result<Option<String>, String>,
    ) -> Task<Message> {
        let Some(srv) = self.server_windows.get_mut(&wid) else {
            return Task::none();
        };
        match res {
            Ok(Some(content)) => {
                let pw = srv.secrets.bundle_password.clone();
                let sid = srv.server.id.clone();
                srv.secrets.error = None;
                srv.secrets.status = Some("Decrypting secrets...".into());
                return Task::perform(
                    vault_job(&self.vault, move |v| {
                        let n = v.import_secrets_encrypted(&sid, &content, &pw)?;
                        Ok((n, v.list_secrets(&sid)))
                    }),
                    move |r| Message::SecretsImported(wid, r),
                );
            }
            Ok(None) => {}
            Err(e) => srv.secrets.error = Some(e),
        }
        Task::none()
    }

    pub(super) fn on_secrets_imported(
        &mut self,
        wid: window::Id,
        res: Result<(usize, Vec<SecretSummary>), String>,
    ) -> Task<Message> {
        if let Some(srv) = self.server_windows.get_mut(&wid) {
            srv.secrets.bundle_modal = None;
            srv.secrets.bundle_password.clear();
            match res {
                Ok((count, list)) => {
                    srv.cached_secrets = list;
                    srv.secrets.error = None;
                    srv.secrets.status = Some(format!("Imported {count} secrets into Vault."));
                }
                Err(e) => srv.secrets.error = Some(e),
            }
        }
        Task::none()
    }
}
