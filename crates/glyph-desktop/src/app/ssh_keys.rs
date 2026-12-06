//! The SSH key vault dialog: generating, importing, deploying and deleting
//! keys, and the results of that work.

use super::*;

impl GlyphApp {
    pub(super) fn submit_ssh_key_generate(&mut self) -> Task<Message> {
        let (name, algo, pass_str) = match &self.modal {
            Some(ManagerModal::SshKeys(st)) => (
                st.gen_name.trim().to_string(),
                st.gen_algo,
                st.gen_passphrase.clone(),
            ),
            _ => return Task::none(),
        };
        if name.is_empty() {
            if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
                st.error = Some("Enter a label for the new SSH key.".into());
            }
            return Task::none();
        }
        if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
            if st.busy {
                return Task::none();
            }
            st.busy = true;
            st.error = None;
            st.status = Some("Generating the key. RSA keys can take a while...".into());
        }
        // Generating an RSA-4096 key takes seconds. It runs on a worker thread,
        // without the vault lock, which is only taken to store the result.
        let vault = Arc::clone(&self.vault);
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || {
                    let pass = (!pass_str.is_empty()).then_some(pass_str.as_str());
                    let key = VaultManager::generate_ssh_key_material(&name, algo, pass)
                        .map_err(|e| format!("{e:#}"))?;
                    let mut guard = vault.lock().unwrap_or_else(|p| p.into_inner());
                    guard
                        .store_generated_ssh_key(key)
                        .map_err(|e| format!("{e:#}"))
                })
                .await
                .map_err(|e| format!("Background task failed: {e}"))?
            },
            Message::SshKeyStored,
        )
    }

    pub(super) fn submit_ssh_key_import(&mut self) -> Task<Message> {
        let (name, pem_opt, pass_str) = match &self.modal {
            Some(ManagerModal::SshKeys(st)) => (
                st.imp_name.trim().to_string(),
                st.imp_pem.clone(),
                st.imp_passphrase.clone(),
            ),
            _ => return Task::none(),
        };
        if name.is_empty() {
            if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
                st.error = Some("Enter a label for the imported SSH key.".into());
            }
            return Task::none();
        }
        let Some(pem) = pem_opt else {
            if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
                st.error = Some("Choose an OpenSSH private key file first.".into());
            }
            return Task::none();
        };
        if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
            if st.busy {
                return Task::none();
            }
            st.busy = true;
            st.error = None;
            st.status = Some("Importing the key...".into());
        }
        // Unlocking a passphrase-protected key runs its KDF; keep it off the UI thread.
        Task::perform(
            vault_job(&self.vault, move |v| {
                let pass = (!pass_str.is_empty()).then_some(pass_str.as_str());
                v.import_ssh_key(&name, &pem, pass)
            }),
            Message::SshKeyStored,
        )
    }

    /// Connects to the chosen server and appends the key to its
    /// `authorized_keys`. The answer comes back as `BusEvent::SshKeyDeployed`.
    pub(super) fn submit_ssh_key_deploy(&mut self) -> Task<Message> {
        let (key_id, server_id) = match &self.modal {
            Some(ManagerModal::SshKeys(st)) => match (&st.deploy_key_id, &st.deploy_server_id) {
                (Some(k), Some(s)) => (k.clone(), s.clone()),
                _ => return Task::none(),
            },
            _ => return Task::none(),
        };

        let deploy_data = self.with_vault(|v| {
            let pub_key = v
                .get_ssh_key_public(&key_id)
                .ok_or_else(|| "SSH key not found.".to_string())?;
            let cfg = v
                .get_connection_config(&server_id)
                .map_err(|e| e.to_string())?;
            let known_hosts = v.known_hosts_map();
            let label = v
                .get_server(&server_id)
                .map(|s| display_server_name(&s))
                .unwrap_or_else(|| format!("{}:{}", cfg.host, cfg.port));
            Ok::<_, String>((pub_key, cfg, known_hosts, label))
        });

        let (pub_key, cfg, known_hosts, server_label) = match deploy_data {
            Ok(d) => d,
            Err(e) => {
                if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
                    st.error = Some(e);
                }
                return Task::none();
            }
        };

        let host_port = format!("{}:{}", cfg.host, cfg.port);
        if !known_hosts.contains_key(&host_port) {
            if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
                st.error = Some(format!(
                    "Host key for {host_port} is not trusted yet. Connect to this server once first to verify TOFU host identity, then deploy."
                ));
            }
            return Task::none();
        }

        if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
            st.busy = true;
            st.error = None;
            st.status = Some(format!("Connecting to {server_label} to authorize key..."));
        }

        let bus = app_bus_sender();
        tokio::spawn(async move {
            let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
            let (hk_tx, mut hk_rx) = mpsc::unbounded_channel::<HostKeyPrompt>();
            tokio::spawn(async move {
                while let Some(p) = hk_rx.recv().await {
                    let _ = p.responder.send(false);
                }
            });
            tokio::spawn(async move { while ev_rx.recv().await.is_some() {} });

            let res = match SshSession::connect(cfg, known_hosts, ev_tx, hk_tx).await {
                Ok(outcome) => {
                    let dep = outcome.session.deploy_public_key(&pub_key).await;
                    outcome.session.disconnect().await;
                    dep.map(|()| {
                        format!(
                            "Authorized SSH key on {server_label} (~/.ssh/authorized_keys) and enabled Vault Key auth."
                        )
                    })
                    .map_err(|e| e.to_string())
                }
                Err(e) => Err(e.to_string()),
            };

            let _ = bus.send(BusEvent::SshKeyDeployed {
                key_id,
                server_id,
                result: res,
            });
        });
        Task::none()
    }

    pub(super) fn ask_delete_ssh_key(&mut self, kid: String) -> Task<Message> {
        // The question names what still signs in with the key.
        let deps = crate::ui::inherit::key_dependants(&kid, &self.servers, &self.identities);
        let name = crate::ui::inherit::key_name(&self.ssh_keys, &kid).to_string();
        let question = match deps.describe() {
            Some(d) => format!(
                "Delete \"{name}\"? {d} sign in with it and will not be able to afterwards. The private key cannot be recovered."
            ),
            None => format!(
                "Delete \"{name}\"? Nothing in the vault uses it. The private key cannot be recovered."
            ),
        };
        if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
            st.confirm_delete = Some((kid, question));
            st.status = None;
            st.error = None;
        }
        Task::none()
    }

    pub(super) fn delete_ssh_key(&mut self, kid: String) -> Task<Message> {
        // Only the question's own button deletes.
        let asked = match &mut self.modal {
            Some(ManagerModal::SshKeys(st)) => {
                let ok = matches!(&st.confirm_delete, Some((id, _)) if *id == kid);
                if ok {
                    st.confirm_delete = None;
                }
                ok
            }
            _ => false,
        };
        if !asked {
            return Task::none();
        }
        let res = self.vault_write("delete the SSH key", |v| v.delete_ssh_key(&kid));
        self.refresh_vault_cache();
        if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
            match res {
                Ok(_) => {
                    if st.deploy_key_id.as_deref() == Some(kid.as_str()) {
                        st.deploy_key_id = None;
                    }
                    st.error = None;
                    st.status = Some("SSH key deleted from Vault.".into());
                }
                Err(e) => {
                    st.status = None;
                    st.error = Some(e);
                }
            }
        }
        Task::none()
    }

    pub(super) fn on_ssh_key_stored(
        &mut self,
        res: Result<SshKeySummary, String>,
    ) -> Task<Message> {
        self.refresh_vault_cache();
        if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
            st.busy = false;
            match res {
                Ok(k) => {
                    st.error = None;
                    st.status = Some(format!("SSH key '{}' saved to the vault.", k.name));
                    st.gen_name.clear();
                    st.gen_passphrase.clear();
                    st.imp_name.clear();
                    st.imp_passphrase.clear();
                    st.imp_pem = None;
                    st.imp_path = None;
                    st.show_generate = false;
                    st.show_import = false;
                }
                Err(e) => {
                    st.status = None;
                    st.error = Some(e);
                }
            }
        } else if let Err(e) = res {
            self.logger.push(LogLevel::Error, "SSH Key", e);
        }
        Task::none()
    }

    pub(super) fn on_ssh_key_file_loaded(
        &mut self,
        res: Result<Option<(String, String)>, String>,
    ) -> Task<Message> {
        if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
            match res {
                Ok(Some((path, pem))) => {
                    if st.imp_name.trim().is_empty() {
                        if let Some(stem) = Path::new(&path).file_name().and_then(|s| s.to_str()) {
                            st.imp_name = stem.to_string();
                        }
                    }
                    st.imp_path = Some(path);
                    st.imp_pem = Some(pem);
                    st.error = None;
                }
                Ok(None) => {}
                Err(e) => st.error = Some(e),
            }
        }
        Task::none()
    }

    pub(super) fn on_ssh_key_deployed(
        &mut self,
        key_id: String,
        server_id: String,
        result: Result<String, String>,
    ) -> Task<Message> {
        match result {
            Ok(ok_msg) => {
                self.logger
                    .push(LogLevel::Success, "SSH Key", ok_msg.clone());
                let linked = self.vault_write("switch the server to the vault key", |v| {
                    v.set_server_vault_key(&server_id, &key_id)
                });
                self.refresh_vault_cache();
                if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
                    st.busy = false;
                    st.deploy_key_id = None;
                    match linked {
                        Ok(_) => {
                            st.error = None;
                            st.status = Some(ok_msg);
                        }
                        // The key is on the server, but Glyph still uses the
                        // old login method for it.
                        Err(e) => {
                            st.status = None;
                            st.error = Some(format!(
                                "The key was authorized on the server, but the server entry was not switched to it. {e}"
                            ));
                        }
                    }
                }
            }
            Err(err_msg) => {
                self.logger
                    .push(LogLevel::Error, "SSH Key", err_msg.clone());
                if let Some(ManagerModal::SshKeys(st)) = &mut self.modal {
                    st.busy = false;
                    st.status = None;
                    st.error = Some(err_msg);
                }
            }
        }
        Task::none()
    }
}
