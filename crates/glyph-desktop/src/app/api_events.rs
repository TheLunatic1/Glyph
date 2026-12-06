//! What the local API reports about agent (MCP) activity, so the windows show
//! what an agent did.

use super::*;

impl GlyphApp {
    pub(super) fn handle_api_ui_event(&mut self, ev: ApiUiEvent) -> Task<Message> {
        match ev {
            ApiUiEvent::SessionConnected {
                server_id,
                os,
                session,
                ..
            } => self.on_agent_session_connected(server_id, os, session),
            ApiUiEvent::SwitchTab { server_id, tab } => {
                let ui_tab = match tab {
                    ApiUiTab::Dashboard => ServerTab::Dashboard,
                    ApiUiTab::Terminal => ServerTab::Terminal,
                    ApiUiTab::Sftp => ServerTab::Sftp,
                    ApiUiTab::Commands => ServerTab::Commands,
                    ApiUiTab::Secrets => ServerTab::Secrets,
                    ApiUiTab::Tunnels => ServerTab::Tunnels,
                    ApiUiTab::Containers => ServerTab::Containers,
                    ApiUiTab::Vnc => ServerTab::Vnc,
                };
                for (&wid, srv) in &mut self.server_windows {
                    // The user's unsaved file stays in front of them.
                    if srv.server.id == server_id && srv.agent_may_change_view() {
                        srv.active_tab = ui_tab;
                        match ui_tab {
                            ServerTab::Tunnels => spawn_list_tunnels(wid, srv.session.clone()),
                            ServerTab::Containers => {
                                srv.containers.loading = true;
                                spawn_list_containers(wid, srv.session.clone());
                            }
                            ServerTab::Sftp if !srv.sftp.opened => {
                                srv.sftp.loading = true;
                                spawn_sftp_readdir(
                                    wid,
                                    srv.session.clone(),
                                    srv.sftp.current_path.clone(),
                                );
                            }
                            ServerTab::Sftp
                            | ServerTab::Dashboard
                            | ServerTab::Terminal
                            | ServerTab::Commands
                            | ServerTab::Secrets
                            | ServerTab::Vnc => {}
                        }
                    }
                }
                Task::none()
            }
            ApiUiEvent::AgentCommandStarted { server_id, command } => {
                self.logger.push(
                    LogLevel::Info,
                    "MCP",
                    format!("Agent command on {server_id}: {command}"),
                );
                for srv in self.server_windows.values_mut() {
                    if srv.server.id == server_id {
                        if srv.agent_may_change_view() {
                            srv.active_tab = ServerTab::Terminal;
                        }
                        srv.terminal.append_agent_command(&command);
                    }
                }
                Task::none()
            }
            ApiUiEvent::AgentCommandOutput { server_id, output } => {
                // Output arrives in many pieces; it is appended to the agent tab
                // without pulling the user back to the terminal each time.
                for srv in self.server_windows.values_mut() {
                    if srv.server.id == server_id {
                        srv.terminal.append_agent_output(&output);
                    }
                }
                Task::none()
            }
            ApiUiEvent::AgentSftpFile {
                server_id,
                action,
                path,
                content,
            } => self.on_agent_sftp_file(server_id, action, path, content),
            ApiUiEvent::SessionDisconnected { server_id } => {
                self.on_agent_session_disconnected(server_id)
            }
            ApiUiEvent::AgentTelemetryUpdated {
                server_id,
                snapshot,
            } => {
                self.logger.push(
                    LogLevel::Info,
                    "MCP",
                    format!("Collected system telemetry for {server_id}"),
                );
                for srv in self.server_windows.values_mut() {
                    if srv.server.id == server_id {
                        srv.active_tab = ServerTab::Dashboard;
                        srv.dashboard.set_stats(*snapshot.clone());
                    }
                }
                Task::none()
            }
            ApiUiEvent::AgentSftpDir {
                server_id,
                path,
                entries,
                status,
            } => {
                self.logger.push(LogLevel::Info, "MCP SFTP", status.clone());
                for srv in self.server_windows.values_mut() {
                    if srv.server.id == server_id {
                        if !srv.agent_may_change_view() {
                            srv.sftp.status = Some(status.clone());
                            continue;
                        }
                        srv.active_tab = ServerTab::Sftp;
                        srv.sftp.opened = true;
                        srv.sftp.loading = false;
                        srv.sftp.error = None;
                        srv.sftp.current_path = path.clone();
                        srv.sftp.entries = entries.clone();
                        srv.sftp.editor = None;
                        srv.sftp.status = Some(status.clone());
                    }
                }
                Task::none()
            }
            ApiUiEvent::AgentSftpRefresh {
                server_id,
                dir,
                status,
            } => {
                self.logger
                    .push(LogLevel::Success, "MCP SFTP", status.clone());
                for (&wid, srv) in &mut self.server_windows {
                    if srv.server.id == server_id {
                        if !srv.agent_may_change_view() {
                            srv.sftp.status = Some(status.clone());
                            continue;
                        }
                        srv.active_tab = ServerTab::Sftp;
                        srv.sftp.opened = true;
                        srv.sftp.loading = true;
                        srv.sftp.error = None;
                        srv.sftp.editor = None;
                        srv.sftp.status = Some(status.clone());
                        spawn_sftp_readdir(wid, srv.session.clone(), dir.clone());
                    }
                }
                Task::none()
            }
            ApiUiEvent::AgentTunnelDirection {
                server_id,
                direction,
            } => {
                self.logger.push(
                    LogLevel::Info,
                    "MCP Tunnel",
                    format!("Updated {direction} tunnel view on {server_id}"),
                );
                let dir_enum = match direction.as_str() {
                    "remote" => UiTunnelDirection::Remote,
                    "dynamic" => UiTunnelDirection::Dynamic,
                    _ => UiTunnelDirection::Local,
                };
                for (&wid, srv) in &mut self.server_windows {
                    if srv.server.id == server_id {
                        srv.active_tab = ServerTab::Tunnels;
                        srv.tunnels.direction = dir_enum;
                        spawn_list_tunnels(wid, srv.session.clone());
                    }
                }
                Task::none()
            }
            ApiUiEvent::AgentContainerDetail {
                server_id,
                container_id,
                show_inspect,
                logs,
                inspect,
            } => {
                self.on_agent_container_detail(server_id, container_id, show_inspect, logs, inspect)
            }
            ApiUiEvent::AgentComposeResult {
                server_id,
                dir,
                output,
            } => {
                self.logger.push(
                    LogLevel::Success,
                    "MCP Docker",
                    format!("Ran Docker Compose action in {dir} on {server_id}"),
                );
                for (&wid, srv) in &mut self.server_windows {
                    if srv.server.id == server_id {
                        srv.active_tab = ServerTab::Containers;
                        srv.containers.active_tab = None;
                        srv.containers.show_compose = true;
                        srv.containers.compose_path = dir.clone();
                        srv.containers.compose_busy = false;
                        srv.containers.compose_output = Some(output.clone());
                        spawn_list_containers(wid, srv.session.clone());
                    }
                }
                Task::none()
            }
            ApiUiEvent::AgentOpenVnc {
                server_id,
                host,
                port,
                auto_connect,
            } => {
                self.logger.push(
                    LogLevel::Info,
                    "MCP VNC",
                    format!("Agent prepared VNC target {host}:{port} on {server_id}"),
                );
                for (&wid, srv) in &mut self.server_windows {
                    if srv.server.id == server_id {
                        srv.active_tab = ServerTab::Vnc;
                        srv.vnc.host = host.clone();
                        srv.vnc.port = port.to_string();
                        srv.vnc.error = None;
                        if auto_connect && !srv.vnc.connected && !srv.vnc.connecting {
                            srv.vnc.connecting = true;
                            spawn_vnc_connect(wid, srv.session.clone(), host.clone(), port, None);
                        }
                    }
                }
                Task::none()
            }
            ApiUiEvent::SecretsChanged { server_id } => {
                self.logger.push(
                    LogLevel::Info,
                    "Vault",
                    format!("Updated secrets index for {server_id}"),
                );
                let updated = self.with_vault(|v| v.list_secrets(&server_id));
                for srv in self.server_windows.values_mut() {
                    if srv.server.id == server_id {
                        srv.cached_secrets = updated.clone();
                    }
                }
                Task::none()
            }
            ApiUiEvent::CommandsChanged { server_id } => {
                let updated = self.with_vault(|v| v.list_commands(&server_id));
                for srv in self.server_windows.values_mut() {
                    if srv.server.id == server_id {
                        srv.cached_commands = updated.clone();
                    }
                }
                Task::none()
            }
            ApiUiEvent::TunnelsChanged { server_id } => {
                for (&wid, srv) in &self.server_windows {
                    if srv.server.id == server_id {
                        spawn_list_tunnels(wid, srv.session.clone());
                    }
                }
                Task::none()
            }
            ApiUiEvent::VaultChanged => {
                self.refresh_vault_cache();
                self.reload_groups_identities_and_rules();
                self.rebuild_palette();
                Task::none()
            }
        }
    }

    fn on_agent_session_connected(
        &mut self,
        server_id: String,
        os: Option<String>,
        session: SshSession,
    ) -> Task<Message> {
        if os.is_some() {
            // Not fatal for the session; vault_write records a failure.
            let _ = self.vault_write("save the detected operating system", |v| {
                v.update_server_os(&server_id, os)
            });
            self.refresh_vault_cache();
        }

        if let Some((&wid, existing)) = self
            .server_windows
            .iter()
            .find(|(_, s)| s.server.id == server_id)
        {
            if existing.disconnected.is_none() {
                self.logger.push(
                    LogLevel::Info,
                    "MCP",
                    format!("Agent attached to existing session ({server_id})"),
                );
                return Task::none();
            }
            // The window lost its session and the agent opened a new one:
            // attach it to the same window instead of opening a second.
            let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<SessionEvent>();
            let bus = app_bus_sender();
            tokio::spawn(async move {
                while let Some(sev) = ev_rx.recv().await {
                    let _ = bus.send(BusEvent::Session(wid, sev));
                }
            });
            session.start_stat_polling(ev_tx);
            if let Some(srv) = self.server_windows.get_mut(&wid) {
                srv.session = session.clone();
                srv.disconnected = None;
                srv.output_gate = glyph_core::ssh::OutputGate::new(OUTPUT_GATE_BYTES);
                srv.sftp.opened = false;
                let tab_ids: Vec<String> = srv.terminal.shell_tab_ids();
                for tab_id in tab_ids {
                    terminal_page::spawn_open_shell(
                        session.clone(),
                        tab_id,
                        100,
                        30,
                        wid,
                        srv.output_gate.clone(),
                    );
                }
            }
            self.start_auto_recording_and_tunnels(wid);
            self.rebuild_palette();
            return Task::none();
        }

        let Some(server) = self.with_vault(|v| v.get_server(&server_id)) else {
            return Task::none();
        };
        self.logger.push(
            LogLevel::Success,
            "MCP",
            format!(
                "Agent opened session: {} ({})",
                display_server_name(&server),
                self.endpoint(&server)
            ),
        );
        let (cached_commands, cached_secrets) =
            self.with_vault(|v| (v.list_commands(&server.id), v.list_secrets(&server.id)));

        // Shown, not hidden: the user must be able to see that an agent is
        // working on this server and what it runs.
        let (new_wid, open_task) = window::open(server_window_settings());
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<SessionEvent>();
        let bus = app_bus_sender();
        tokio::spawn(async move {
            while let Some(sev) = ev_rx.recv().await {
                let _ = bus.send(BusEvent::Session(new_wid, sev));
            }
        });
        session.start_stat_polling(ev_tx);
        let state =
            ServerWindowState::new(server, session.clone(), cached_commands, cached_secrets);
        terminal_page::spawn_open_shell(
            session,
            MAIN_TAB_ID.to_string(),
            100,
            30,
            new_wid,
            state.output_gate.clone(),
        );

        self.server_windows.insert(new_wid, state);
        self.start_auto_recording_and_tunnels(new_wid);
        self.rebuild_palette();
        open_task.discard()
    }

    fn on_agent_sftp_file(
        &mut self,
        server_id: String,
        action: String,
        path: String,
        content: String,
    ) -> Task<Message> {
        let verb = if action == "write" { "Wrote" } else { "Read" };
        self.logger.push(
            LogLevel::Success,
            "MCP SFTP",
            format!("{verb} {path} on {server_id}"),
        );
        let parent_dir = match path.rsplit_once('/') {
            Some(("", _)) | None => "/".to_string(),
            Some((dir, _)) => dir.to_string(),
        };
        for (&wid, srv) in &mut self.server_windows {
            if srv.server.id == server_id {
                if !srv.agent_may_change_view() {
                    // The user is editing a file with unsaved changes: the
                    // agent's file is reported, never put in its place.
                    let same_file = srv.sftp.editor.as_ref().is_some_and(|e| e.path == path);
                    srv.sftp.status = Some(if same_file && action == "write" {
                        format!(
                            "[MCP Agent] changed {path} on the server while you have unsaved edits. Saving will overwrite the agent's version."
                        )
                    } else {
                        format!("[MCP Agent] {verb} {path} (your open file was left untouched)")
                    });
                    continue;
                }
                srv.active_tab = ServerTab::Sftp;
                srv.sftp.opened = true;
                srv.sftp.loading = true;
                srv.sftp.error = None;
                spawn_sftp_readdir(wid, srv.session.clone(), parent_dir.clone());
                srv.sftp.editor = Some(SftpEditorState {
                    path: path.clone(),
                    content: text_editor::Content::with_text(&content),
                    dirty: false,
                    saving: false,
                });
                srv.sftp.status = Some(format!("[MCP Agent] {verb} {path}"));
            }
        }
        Task::none()
    }

    fn on_agent_session_disconnected(&mut self, server_id: String) -> Task<Message> {
        self.logger.push(
            LogLevel::Info,
            "MCP",
            format!("Agent closed session ({server_id})"),
        );
        let target_wids: Vec<window::Id> = self
            .server_windows
            .iter()
            .filter(|(_, s)| s.server.id == server_id)
            .map(|(&wid, _)| wid)
            .collect();
        let mut tasks = Vec::with_capacity(target_wids.len());
        for wid in target_wids {
            // A window holding unsaved text is not closed under the user;
            // it stays, marked as disconnected, with the text intact.
            let keep = self
                .server_windows
                .get(&wid)
                .is_some_and(|s| s.editor_guard() != EditorGuard::Proceed);
            if keep {
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    if let Some(vh) = &srv.vnc.handle {
                        vh.disconnect();
                    }
                    if let Some(ed) = &mut srv.sftp.editor {
                        ed.saving = false;
                    }
                    srv.disconnected = Some("The session was closed by the MCP agent".to_string());
                }
            } else {
                // The same cleanup as a user closing it: a reconnect aimed at
                // it is cancelled, other windows' right panes leave it, and
                // the main window comes back when nothing else is left.
                tasks.push(self.close_server_window(wid));
            }
        }
        self.rebuild_palette();
        Task::batch(tasks)
    }

    fn on_agent_container_detail(
        &mut self,
        server_id: String,
        container_id: String,
        show_inspect: bool,
        logs: Option<String>,
        inspect: Option<Box<ContainerDetails>>,
    ) -> Task<Message> {
        self.logger.push(
            LogLevel::Info,
            "MCP Docker",
            format!("Inspected container {container_id} on {server_id}"),
        );
        for (&wid, srv) in &mut self.server_windows {
            if srv.server.id == server_id {
                srv.active_tab = ServerTab::Containers;
                if srv.containers.containers.is_empty() {
                    spawn_list_containers(wid, srv.session.clone());
                }
                let matched = srv
                    .containers
                    .containers
                    .iter()
                    .find(|c| {
                        c.id == container_id
                            || c.id.starts_with(&container_id)
                            || c.name == container_id
                    })
                    .cloned();
                let summary = matched.unwrap_or_else(|| ContainerSummary {
                    id: container_id.clone(),
                    image: String::new(),
                    name: container_id.clone(),
                    status: String::new(),
                    state: "running".to_string(),
                });
                let resolved_id = summary.id.clone();
                if !srv.containers.open_tabs.contains(&resolved_id) {
                    srv.containers.open_tabs.push(resolved_id.clone());
                }
                let det = srv
                    .containers
                    .details
                    .entry(resolved_id.clone())
                    .or_insert_with(|| ContainerTabDetail::new(summary));
                det.subtab = if show_inspect {
                    ContainerSubTab::Inspect
                } else {
                    ContainerSubTab::Logs
                };
                det.loading = false;
                if let Some(ref l) = logs {
                    det.logs = l.clone();
                }
                if let Some(ref insp) = inspect {
                    det.inspect = Some((**insp).clone());
                }
                srv.containers.active_tab = Some(resolved_id);
            }
        }
        Task::none()
    }
}
