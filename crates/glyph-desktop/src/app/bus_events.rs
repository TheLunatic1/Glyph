//! Results and notifications that background tasks send over the app bus.
//! Each arm either applies a small result in place or hands it to the method
//! of the feature it belongs to.

use super::*;

impl GlyphApp {
    pub(super) fn handle_bus_event(&mut self, ev: BusEvent) -> Task<Message> {
        match ev {
            BusEvent::ConnectLog { attempt, line } => {
                if self.is_current_attempt(attempt) {
                    if let Some(ManagerModal::Connecting(st)) = &mut self.modal {
                        st.logs.push(line);
                    }
                }
                Task::none()
            }

            BusEvent::HostKeyPrompt {
                attempt,
                prompt_id,
                host,
                port,
                algorithm,
                fingerprint_sha256,
                mismatch_expected,
            } => {
                self.on_host_key_prompt(
                    attempt,
                    HostKeyPromptUi {
                        prompt_id,
                        host,
                        port,
                        algorithm,
                        fingerprint_sha256,
                        mismatch_expected,
                    },
                );
                Task::none()
            }

            BusEvent::AuthPrompt {
                attempt,
                prompt_id,
                name,
                instructions,
                prompts: items,
            } => {
                self.on_auth_prompt(
                    attempt,
                    crate::ui::modals::AuthPromptUi {
                        prompt_id,
                        name,
                        instructions,
                        answers: vec![String::new(); items.len()],
                        prompts: items,
                    },
                );
                Task::none()
            }

            BusEvent::LocalDirListed(wid, res) => {
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    srv.sftp.local_loading = false;
                    match res {
                        Ok((path, entries)) => {
                            srv.sftp.local_path = path;
                            srv.sftp.local_entries = entries;
                            srv.sftp.local_error = None;
                        }
                        Err(e) => srv.sftp.local_error = Some(e),
                    }
                }
                Task::none()
            }

            BusEvent::DownloadTargetChecked {
                window_id,
                remote_path,
                local_path,
                exists,
            } => {
                // Asked for before the app was locked: nothing starts while locked.
                if self.locked {
                    return Task::none();
                }
                if exists {
                    if let Some(srv) = self.server_windows.get_mut(&window_id) {
                        srv.confirm = Some(WindowConfirm::OverwriteLocal {
                            remote_path,
                            local_path,
                        });
                    }
                } else {
                    self.enqueue_download_file(window_id, remote_path, local_path);
                }
                Task::none()
            }

            BusEvent::ShowRequested => {
                self.logger.push(
                    LogLevel::Info,
                    "App",
                    "Glyph was started again; showing the running window",
                );
                self.show_manager_window()
            }

            BusEvent::VaultChangedOnDisk => {
                if !self.locked {
                    self.reload_after_vault_changed_on_disk();
                }
                Task::none()
            }

            BusEvent::ConnectSucceeded {
                attempt,
                server_id,
                session,
                detected_os,
                newly_trusted,
                event_tx,
                window_slot,
            } => {
                // A cancelled or replaced attempt that still got through: its
                // session is closed again and nothing it reported is stored.
                if !self.is_current_attempt(attempt) || self.locked {
                    tokio::spawn(async move {
                        session.disconnect().await;
                    });
                    return Task::none();
                }
                let target_window = self.pending_connect.take().and_then(|p| p.target_window);

                self.store_connect_findings(&server_id, newly_trusted, detected_os);
                self.refresh_vault_cache();

                if matches!(&self.modal, Some(ManagerModal::Connecting(_))) {
                    self.modal = None;
                }
                self.connect_started_at = None;

                let Some(server) = self.with_vault(|v| v.get_server(&server_id)) else {
                    tokio::spawn(async move {
                        session.disconnect().await;
                    });
                    return Task::none();
                };

                let api_sessions = Arc::clone(&self.api_sessions);
                let sid_api = server.id.clone();
                let sess_api = session.clone();
                tokio::spawn(async move {
                    api_sessions.lock().await.insert(sid_api, sess_api);
                });

                if let Some(wid) = target_window.filter(|w| self.server_windows.contains_key(w)) {
                    return self.reattach_session(wid, server, session, event_tx, window_slot);
                }
                self.open_server_window(server, session, event_tx, window_slot)
            }

            BusEvent::ConnectFailed {
                attempt,
                server_id,
                error,
            } => self.on_connect_failed(attempt, server_id, error),

            BusEvent::ShellOpened {
                window_id,
                tab_id,
                handle,
            } => {
                let mut auto_cmd: Option<String> = None;
                if let Some(srv) = self.server_windows.get_mut(&window_id) {
                    srv.terminal.set_shell(&tab_id, handle);
                    if tab_id == MAIN_TAB_ID && !srv.terminal.startup_sent {
                        srv.terminal.startup_sent = true;
                        let cmd = srv.server.startup_command.trim();
                        if !cmd.is_empty() {
                            auto_cmd = Some(cmd.to_string());
                        }
                    }
                }
                if let Some(cmd) = auto_cmd {
                    let mut payload = cmd.into_bytes();
                    payload.push(b'\r');
                    if let Some(srv) = self.server_windows.get(&window_id) {
                        srv.terminal.send_input(&tab_id, payload);
                    }
                }
                Task::none()
            }

            BusEvent::Session(wid, sev) => {
                self.on_session_event(wid, sev);
                Task::none()
            }

            BusEvent::SshKeyDeployed {
                key_id,
                server_id,
                result,
            } => self.on_ssh_key_deployed(key_id, server_id, result),

            BusEvent::Api(ev) => self.handle_api_ui_event(ev),

            BusEvent::SftpListed(wid, path, res) => {
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    srv.sftp.loading = false;
                    srv.sftp.opened = true;
                    match res {
                        Ok(entries) => {
                            srv.sftp.current_path = path;
                            srv.sftp.entries = entries;
                            srv.sftp.error = None;
                        }
                        Err(e) => srv.sftp.error = Some(e),
                    }
                }
                Task::none()
            }
            BusEvent::SftpFileRead(wid, path, res) => {
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    match res {
                        // A file that finished loading after the user started
                        // editing another one must not take its place.
                        Ok(_) if srv.editor_guard() != EditorGuard::Proceed => {
                            srv.sftp.status = Some(format!(
                                "{path} was not opened: the open file has unsaved changes."
                            ));
                        }
                        Ok(txt) => {
                            srv.sftp.error = None;
                            srv.sftp.editor = Some(SftpEditorState {
                                path,
                                content: text_editor::Content::with_text(&txt),
                                dirty: false,
                                saving: false,
                            });
                        }
                        Err(e) => srv.sftp.error = Some(e),
                    }
                }
                Task::none()
            }
            BusEvent::SftpFileSaved(wid, path, res) => self.on_sftp_file_saved(wid, path, res),
            BusEvent::SftpActionDone(wid, res) => {
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    srv.sftp.transfer = None;
                    match res {
                        Ok(msg) => {
                            srv.sftp.error = None;
                            srv.sftp.status = Some(msg);
                            spawn_sftp_readdir(
                                wid,
                                srv.session.clone(),
                                srv.sftp.current_path.clone(),
                            );
                        }
                        Err(e) => srv.sftp.error = Some(e),
                    }
                }
                Task::none()
            }
            BusEvent::SftpProgress(wid, p) => {
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    if let Some(q) = srv
                        .sftp
                        .transfer_queue
                        .iter_mut()
                        .find(|q| q.id == p.transfer_id)
                    {
                        q.transferred = p.transferred;
                        q.total = p.total;
                    }
                    srv.sftp.transfer = Some(p);
                }
                Task::none()
            }
            BusEvent::SftpPeerListed(wid, path, res) => {
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    srv.sftp.remote_peer_loading = false;
                    match res {
                        Ok(entries) => {
                            srv.sftp.remote_peer_path = path;
                            srv.sftp.remote_peer_entries = entries;
                        }
                        Err(e) => srv.sftp.error = Some(e),
                    }
                }
                Task::none()
            }
            BusEvent::SftpTransferStarted(wid, tid) => {
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    if let Some(q) = srv.sftp.transfer_queue.iter_mut().find(|q| q.id == tid) {
                        // A transfer cancelled while it waited stays cancelled.
                        if q.status == crate::ui::sftp_page::TransferStatus::Pending {
                            q.status = crate::ui::sftp_page::TransferStatus::Active;
                        }
                    }
                }
                Task::none()
            }
            BusEvent::SftpTransferFinished(wid, tid, res) => {
                self.on_sftp_transfer_finished(wid, tid, res);
                Task::none()
            }
            BusEvent::QuickTerminalData(wid, bytes) => {
                if let Some(qt) = self.quick_windows.get_mut(&wid) {
                    // The emulator answers terminal queries (cursor position, device
                    // attributes, colours) for every transport, not only local shells.
                    qt.emulator.set_theme(qt.theme);
                    let replies = qt.emulator.feed_remote(&bytes);
                    if !replies.is_empty() {
                        qt.transport.write(replies);
                    }
                    if let Some(rec) = &mut qt.recorder {
                        rec.record_output(&bytes);
                    }
                }
                Task::none()
            }
            BusEvent::QuickTerminalClosed(wid, reason) => {
                if let Some(qt) = self.quick_windows.get_mut(&wid) {
                    qt.transport = QuickTransport::Disconnected;
                    if let Some(r) = reason {
                        qt.emulator
                            .feed_bytes(format!("\r\n\x1b[33m[{r}]\x1b[0m\r\n").as_bytes());
                        qt.status = Some(r);
                    }
                }
                Task::none()
            }
            BusEvent::QuickTelnetConnected(wid, res) => {
                if let Some(qt) = self.quick_windows.get_mut(&wid) {
                    match res {
                        Ok(handle) => {
                            qt.transport = QuickTransport::Telnet(handle);
                            qt.error = None;
                            qt.status = Some("Telnet connected".to_string());
                        }
                        Err(e) => {
                            qt.transport = QuickTransport::Disconnected;
                            qt.error = Some(e);
                        }
                    }
                }
                Task::none()
            }
            BusEvent::GroupRunHostDone { server_id, result } => {
                if let Some(crate::ui::host_modals::HostModal::GroupRun(st)) = &mut self.host_modal
                {
                    if let Some(row) = st.results.iter_mut().find(|r| r.server_id == server_id) {
                        match result {
                            Ok(out) => {
                                row.status = "Success".to_string();
                                row.output = if out.trim().is_empty() {
                                    "(no output)".to_string()
                                } else {
                                    out
                                };
                            }
                            Err(err) => {
                                row.status = "Failed".to_string();
                                row.output = err;
                            }
                        }
                    }
                    st.running = st.results.iter().any(|r| r.status == "Running");
                }
                Task::none()
            }

            BusEvent::TunnelsListed(wid, list) => {
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    srv.tunnels.busy = false;
                    srv.tunnels.tunnels = list;
                }
                Task::none()
            }
            BusEvent::TunnelOpDone(wid, res) => {
                match &res {
                    Ok(list) => self.logger.push(
                        LogLevel::Success,
                        "Tunnel",
                        format!("Active SSH tunnels updated ({} active)", list.len()),
                    ),
                    Err(e) => self.logger.push(LogLevel::Error, "Tunnel", e.clone()),
                }
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    srv.tunnels.busy = false;
                    match res {
                        Ok(list) => {
                            srv.tunnels.tunnels = list;
                            srv.tunnels.bind_port.clear();
                            srv.tunnels.target_port.clear();
                            srv.tunnels.error = None;
                        }
                        Err(e) => srv.tunnels.error = Some(e),
                    }
                }
                Task::none()
            }

            BusEvent::ContainersListed(wid, res) => {
                if let Err(e) = &res {
                    self.logger.push(LogLevel::Error, "Docker", e.clone());
                }
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    srv.containers.loading = false;
                    srv.containers.loaded_once = true;
                    match res {
                        Ok(list) => {
                            srv.containers.error = None;
                            for c in &list {
                                if let Some(det) = srv.containers.details.get_mut(&c.id) {
                                    det.summary = c.clone();
                                }
                            }
                            srv.containers.containers = list;
                        }
                        Err(e) => srv.containers.error = Some(e),
                    }
                }
                Task::none()
            }
            BusEvent::ContainerActionDone(wid, res) => {
                match &res {
                    Ok(()) => {
                        self.logger
                            .push(LogLevel::Success, "Docker", "Container action completed")
                    }
                    Err(e) => self.logger.push(LogLevel::Error, "Docker", e.clone()),
                }
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    match res {
                        Ok(()) => {
                            srv.containers.error = None;
                            spawn_list_containers(wid, srv.session.clone());
                        }
                        Err(e) => srv.containers.error = Some(e),
                    }
                }
                Task::none()
            }
            BusEvent::ContainerDetailLoaded {
                window_id,
                id,
                logs,
                inspect,
            } => {
                self.on_container_detail_loaded(window_id, id, logs, inspect);
                Task::none()
            }
            BusEvent::ContainerUpdateDone(wid, id, res) => {
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    if let Some(det) = srv.containers.details.get_mut(&id) {
                        match res {
                            Ok(msg) => {
                                det.update_status = Some(if msg.trim().is_empty() {
                                    "Container settings updated.".to_string()
                                } else {
                                    msg
                                });
                            }
                            Err(e) => srv.containers.error = Some(e),
                        }
                    }
                }
                Task::none()
            }
            BusEvent::ComposeDone(wid, res) => {
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    srv.containers.compose_busy = false;
                    match res {
                        Ok(out) => {
                            srv.containers.compose_output = Some(out);
                            srv.containers.error = None;
                            spawn_list_containers(wid, srv.session.clone());
                        }
                        Err(e) => srv.containers.error = Some(e),
                    }
                }
                Task::none()
            }

            BusEvent::VncConnected(wid, res) => {
                match &res {
                    Ok(_) => self.logger.push(
                        LogLevel::Success,
                        "VNC",
                        "Remote desktop VNC stream connected",
                    ),
                    Err(e) => self.logger.push(LogLevel::Error, "VNC", e.clone()),
                }
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    srv.vnc.connecting = false;
                    match res {
                        Ok(handle) => {
                            srv.vnc.handle = Some(handle);
                            srv.vnc.connected = true;
                            srv.vnc.error = None;
                        }
                        Err(e) => {
                            srv.vnc.connected = false;
                            srv.vnc.error = Some(e);
                        }
                    }
                }
                Task::none()
            }
            BusEvent::VncEvent(wid, vev) => {
                self.on_vnc_event(wid, vev);
                Task::none()
            }
            BusEvent::VncSetup(wid, msg) => self.handle_vnc_msg(wid, msg),
            BusEvent::OsIconFetched(slug, bytes) => {
                os_logo::register_fetched_svg(&slug, bytes);
                Task::none()
            }
            BusEvent::UpdateDownloadProgress(id, prog) => {
                if self.updater.stage == UpdateStage::Downloading
                    && is_current_download(self.update_cancel.as_ref().map(|(c, _)| *c), id)
                {
                    self.updater.progress = Some(prog);
                }
                Task::none()
            }
            BusEvent::UpdateDownloadFinished(id, res) => self.on_update_download_finished(id, res),
        }
    }

    /// Another program changed the vault file: reload every cached list,
    /// including each server window's snippets and secrets.
    fn reload_after_vault_changed_on_disk(&mut self) {
        self.refresh_vault_cache();
        let ids: Vec<(window::Id, String)> = self
            .server_windows
            .iter()
            .map(|(&w, s)| (w, s.server.id.clone()))
            .collect();
        for (wid, sid) in ids {
            let (cmds, secrets) =
                self.with_vault(|v| (v.list_commands(&sid), v.list_secrets(&sid)));
            if let Some(srv) = self.server_windows.get_mut(&wid) {
                srv.cached_commands = cmds;
                srv.cached_secrets = secrets;
            }
        }
        self.logger.push(
            LogLevel::Info,
            "Vault",
            "The vault was changed by another program; reloaded",
        );
    }
}
