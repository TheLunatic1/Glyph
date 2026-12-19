//! The host dialogs (identities, host groups, host import and export) and
//! snippets: the snippets page, filling in a snippet's variables, sending a
//! snippet to one or more terminals, and running a command across a group.

use crate::app::{app_bus_sender, display_server_name, BusEvent, GlyphApp, Message};
use crate::ui::commands_page::{CommandsPageMsg, CommandsSubView};
use crate::ui::host_modals::{
    GroupRunModalState, GroupRunTargetResult, HostModal, HostModalMsg, IdentitiesModalState,
    SnippetVarsModalState,
};
use crate::ui::sidebar::ServerTab;
use crate::ui::terminal_page::BroadcastMode;
use glyph_core::cloud_import::fetch_cloud_hosts;
use glyph_core::importers::{
    add_imported_servers, decode_text_bytes, export_ssh_config, parse_putty_or_csv,
    parse_ssh_config_file,
};
use glyph_core::models::{AuthMethod, HostGroup, IdentityInput};
use glyph_core::ssh::{HostKeyPrompt, SessionEvent, SshSession};
use glyph_core::vault::{extract_template_vars, render_template_cmd};
use iced::window;
use std::collections::HashMap;
use tokio::sync::mpsc;

impl GlyphApp {
    pub(crate) fn send_terminal_payload(
        &mut self,
        origin_wid: window::Id,
        origin_tab_id: &str,
        bytes: Vec<u8>,
    ) {
        let Some(mode) = self
            .server_windows
            .get(&origin_wid)
            .map(|s| s.terminal.broadcast_mode)
        else {
            return;
        };

        match mode {
            BroadcastMode::Off => {
                if let Some(srv) = self.server_windows.get(&origin_wid) {
                    srv.terminal.send_input(origin_tab_id, bytes);
                }
            }
            BroadcastMode::Tabs => {
                if let Some(srv) = self.server_windows.get(&origin_wid) {
                    for tab in &srv.terminal.tabs {
                        srv.terminal.send_input(&tab.id, bytes.clone());
                    }
                }
            }
            BroadcastMode::AllWindows => {
                for srv in self.server_windows.values() {
                    let target = if srv.terminal.focused_tab_id.is_empty() {
                        srv.terminal.active_tab_id.as_str()
                    } else {
                        srv.terminal.focused_tab_id.as_str()
                    };
                    srv.terminal.send_input(target, bytes.clone());
                }
            }
        }
    }

    pub(crate) fn trigger_snippet_or_prompt(
        &mut self,
        wid: window::Id,
        snippet_id: Option<u64>,
        title: String,
        cmd: String,
    ) {
        let vars = extract_template_vars(&cmd);
        if !vars.is_empty() {
            self.host_modal_window = Some(wid);
            self.host_modal = Some(HostModal::SnippetVars(SnippetVarsModalState {
                title,
                template: cmd,
                vars: vars.into_iter().map(|v| (v, String::new())).collect(),
                window_id: wid,
                snippet_id,
                error: None,
            }));
            return;
        }
        self.execute_snippet_now(wid, snippet_id, cmd);
    }

    fn execute_snippet_now(&mut self, wid: window::Id, snippet_id: Option<u64>, cmd: String) {
        let (sid_opt, focused_tab) = if let Some(srv) = self.server_windows.get(&wid) {
            (
                Some(srv.server.id.clone()),
                srv.terminal.focused_tab_id.clone(),
            )
        } else {
            (None, String::new())
        };

        if let (Some(sid), Some(cmd_id)) = (sid_opt, snippet_id) {
            let updated = self.with_vault(|v| {
                let _ = v.increment_command_use(&sid, cmd_id);
                v.list_commands(&sid)
            });
            if let Some(srv) = self.server_windows.get_mut(&wid) {
                srv.cached_commands = updated;
            }
        }

        let mut payload = cmd.into_bytes();
        payload.push(b'\r');
        self.send_terminal_payload(wid, &focused_tab, payload);
        if let Some(srv) = self.server_windows.get_mut(&wid) {
            srv.active_tab = ServerTab::Terminal;
        }
    }

    pub(crate) fn handle_host_modal_msg(&mut self, msg: HostModalMsg) -> iced::Task<Message> {
        match msg {
            HostModalMsg::Noop => iced::Task::none(),
            HostModalMsg::Close => {
                self.host_modal = None;
                self.host_modal_window = None;
                iced::Task::none()
            }

            // ── Identities CRUD ───────────────────────────────────────────────
            HostModalMsg::IdentitySelectEdit(id) => {
                if let Some(ident) = self.identities.iter().find(|i| i.id == id).cloned() {
                    if let Some(HostModal::Identities(st)) = &mut self.host_modal {
                        st.editing_id = Some(ident.id);
                        st.name = ident.name;
                        st.username = ident.username;
                        st.auth_method = ident.auth_method;
                        st.password.clear();
                        st.ssh_key_id = ident.ssh_key_id;
                        st.private_key_path = ident.private_key_path;
                        // Without a password the attached key is what signs in.
                        if st.auth_method == AuthMethod::Password && !ident.has_password {
                            if st.ssh_key_id.is_some() {
                                st.auth_method = AuthMethod::VaultKey;
                            } else if !st.private_key_path.is_empty() {
                                st.auth_method = AuthMethod::KeyFile;
                            }
                        }
                        st.passphrase.clear();
                        st.status = None;
                        st.error = None;
                        // The question was about the previous identity.
                        st.confirm_delete = false;
                    }
                }
                iced::Task::none()
            }
            HostModalMsg::IdentityNew => {
                if let Some(HostModal::Identities(st)) = &mut self.host_modal {
                    *st = IdentitiesModalState::default();
                }
                iced::Task::none()
            }
            HostModalMsg::IdentityName(v) => {
                if let Some(HostModal::Identities(st)) = &mut self.host_modal {
                    st.name = v;
                }
                iced::Task::none()
            }
            HostModalMsg::IdentityUsername(v) => {
                if let Some(HostModal::Identities(st)) = &mut self.host_modal {
                    st.username = v;
                }
                iced::Task::none()
            }
            HostModalMsg::IdentityAuthMethod(a) => {
                if let Some(HostModal::Identities(st)) = &mut self.host_modal {
                    st.auth_method = a;
                    // The form only shows the fields of the chosen method; a key of
                    // another method would stay attached without being visible.
                    if a != AuthMethod::VaultKey {
                        st.ssh_key_id = None;
                    }
                    if a != AuthMethod::KeyFile {
                        st.private_key_path.clear();
                    }
                }
                iced::Task::none()
            }
            HostModalMsg::IdentityPassword(v) => {
                if let Some(HostModal::Identities(st)) = &mut self.host_modal {
                    st.password = v;
                }
                iced::Task::none()
            }
            HostModalMsg::IdentitySshKey(k) => {
                if let Some(HostModal::Identities(st)) = &mut self.host_modal {
                    st.ssh_key_id = k;
                }
                iced::Task::none()
            }
            HostModalMsg::IdentityKeyPath(v) => {
                if let Some(HostModal::Identities(st)) = &mut self.host_modal {
                    st.private_key_path = v;
                }
                iced::Task::none()
            }
            HostModalMsg::IdentityBrowseKey => iced::Task::perform(
                async {
                    rfd::AsyncFileDialog::new()
                        .set_title("Select Identity Private Key")
                        .pick_file()
                        .await
                        .map(|h| h.path().display().to_string())
                },
                Message::IdentityKeyFilePicked,
            ),
            HostModalMsg::IdentityPassphrase(v) => {
                if let Some(HostModal::Identities(st)) = &mut self.host_modal {
                    st.passphrase = v;
                }
                iced::Task::none()
            }
            HostModalMsg::IdentitySave => {
                let Some(HostModal::Identities(st)) = &mut self.host_modal else {
                    return iced::Task::none();
                };
                let input = IdentityInput {
                    name: st.name.clone(),
                    username: st.username.clone(),
                    auth_method: st.auth_method,
                    password: (!st.password.is_empty()).then(|| st.password.clone()),
                    ssh_key_id: st.ssh_key_id.clone(),
                    private_key_path: st.private_key_path.clone(),
                    passphrase: (!st.passphrase.is_empty()).then(|| st.passphrase.clone()),
                };
                let editing = st.editing_id.clone();
                let res = self
                    .vault
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Vault busy"))
                    .and_then(|mut v| {
                        if let Some(id) = editing {
                            v.edit_identity(&id, input)?;
                            Ok("Updated identity".to_string())
                        } else {
                            v.add_identity(input)?;
                            Ok("Saved new identity".to_string())
                        }
                    });
                match res {
                    Ok(msg) => {
                        if let Some(HostModal::Identities(st)) = &mut self.host_modal {
                            st.error = None;
                            st.status = Some(msg);
                            st.password.clear();
                            st.passphrase.clear();
                        }
                        self.reload_groups_identities_and_rules();
                    }
                    Err(e) => {
                        if let Some(HostModal::Identities(st)) = &mut self.host_modal {
                            st.error = Some(e.to_string());
                        }
                    }
                }
                iced::Task::none()
            }
            HostModalMsg::CancelDelete => {
                if let Some(modal) = &mut self.host_modal {
                    modal.cancel_pending_confirm();
                }
                iced::Task::none()
            }
            HostModalMsg::IdentityAskDelete => {
                if let Some(HostModal::Identities(st)) = &mut self.host_modal {
                    st.confirm_delete = st.editing_id.is_some();
                    st.status = None;
                    st.error = None;
                }
                iced::Task::none()
            }
            HostModalMsg::GroupAskDelete => {
                if let Some(HostModal::Group(st)) = &mut self.host_modal {
                    st.confirm_delete = st.editing_id.is_some();
                    st.error = None;
                }
                iced::Task::none()
            }
            HostModalMsg::IdentityDelete(id) => {
                // Only the question's own button deletes: a stale or repeated
                // message without a pending question changes nothing.
                let asked = matches!(
                    &self.host_modal,
                    Some(HostModal::Identities(st))
                        if st.confirm_delete && st.editing_id.as_deref() == Some(id.as_str())
                );
                if !asked {
                    return iced::Task::none();
                }
                let res = self.with_vault(|v| v.delete_identity(&id));
                match res {
                    Ok(()) => {
                        if let Some(HostModal::Identities(st)) = &mut self.host_modal {
                            *st = IdentitiesModalState::default();
                            st.status = Some("Identity deleted".to_string());
                        }
                        self.reload_groups_identities_and_rules();
                    }
                    Err(e) => {
                        if let Some(HostModal::Identities(st)) = &mut self.host_modal {
                            st.confirm_delete = false;
                            st.error = Some(format!("The identity was not deleted: {e}"));
                        }
                    }
                }
                iced::Task::none()
            }

            // ── Host Groups CRUD ──────────────────────────────────────────────
            HostModalMsg::GroupName(v) => {
                if let Some(HostModal::Group(st)) = &mut self.host_modal {
                    st.name = v;
                }
                iced::Task::none()
            }
            HostModalMsg::GroupParent(p) => {
                if let Some(HostModal::Group(st)) = &mut self.host_modal {
                    st.parent_id = p;
                }
                iced::Task::none()
            }
            HostModalMsg::GroupIdentity(i) => {
                if let Some(HostModal::Group(st)) = &mut self.host_modal {
                    st.identity_id = i;
                }
                iced::Task::none()
            }
            HostModalMsg::GroupJumpHost(j) => {
                if let Some(HostModal::Group(st)) = &mut self.host_modal {
                    st.proxy_jump_id = j;
                }
                iced::Task::none()
            }
            HostModalMsg::GroupDefaultPort(p) => {
                if let Some(HostModal::Group(st)) = &mut self.host_modal {
                    st.default_port = p;
                }
                iced::Task::none()
            }
            HostModalMsg::GroupTags(t) => {
                if let Some(HostModal::Group(st)) = &mut self.host_modal {
                    st.tags = t;
                }
                iced::Task::none()
            }
            HostModalMsg::GroupSave => {
                let Some(HostModal::Group(st)) = &mut self.host_modal else {
                    return iced::Task::none();
                };
                // A typo in the port box is reported, not saved as "no port".
                let default_port = match crate::ui::host_modals::parse_group_port(&st.default_port)
                {
                    Ok(p) => p,
                    Err(e) => {
                        st.error = Some(e);
                        return iced::Task::none();
                    }
                };
                if st.name.trim().is_empty() {
                    st.error = Some("Give the group a name.".to_string());
                    return iced::Task::none();
                }
                let tags = st
                    .tags
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .collect();
                let grp = HostGroup {
                    id: st.editing_id.clone().unwrap_or_default(),
                    name: st.name.clone(),
                    parent_id: st.parent_id.clone(),
                    identity_id: st.identity_id.clone(),
                    proxy_jump_id: st.proxy_jump_id.clone(),
                    default_port,
                    tags,
                };
                let editing = st.editing_id.clone();
                let res = self.with_vault(|v| {
                    if let Some(id) = editing {
                        v.edit_group(&id, grp)
                    } else {
                        v.add_group(grp).map(|_| ())
                    }
                });
                match res {
                    Ok(()) => {
                        self.host_modal = None;
                        self.host_modal_window = None;
                        self.reload_groups_identities_and_rules();
                    }
                    Err(e) => {
                        if let Some(HostModal::Group(st)) = &mut self.host_modal {
                            st.error = Some(e.to_string());
                        }
                    }
                }
                iced::Task::none()
            }
            HostModalMsg::GroupDelete(gid) => {
                let asked = matches!(
                    &self.host_modal,
                    Some(HostModal::Group(st))
                        if st.confirm_delete && st.editing_id.as_deref() == Some(gid.as_str())
                );
                if !asked {
                    return iced::Task::none();
                }
                match self.vault_write("delete the group", |v| v.delete_group(&gid)) {
                    Ok(_) => {
                        if self.selected_group_filter.as_deref() == Some(gid.as_str()) {
                            self.selected_group_filter = None;
                        }
                        self.host_modal = None;
                        self.host_modal_window = None;
                    }
                    // The dialog stays open and says why the group is still there.
                    Err(e) => {
                        if let Some(HostModal::Group(st)) = &mut self.host_modal {
                            st.confirm_delete = false;
                            st.error = Some(e);
                        }
                    }
                }
                self.reload_groups_identities_and_rules();
                iced::Task::none()
            }

            // ── Host Importer (~/.ssh/config, PuTTY, CSV, Cloud) ──────────────
            HostModalMsg::ImportTab(tab) => {
                if let Some(HostModal::ImportHosts(st)) = &mut self.host_modal {
                    st.tab = tab;
                    st.error = None;
                    st.status = None;
                }
                iced::Task::none()
            }
            HostModalMsg::ImportSshPath(p) => {
                if let Some(HostModal::ImportHosts(st)) = &mut self.host_modal {
                    st.ssh_config_path = p;
                }
                iced::Task::none()
            }
            HostModalMsg::ImportBrowseSshPath => iced::Task::perform(
                async {
                    rfd::AsyncFileDialog::new()
                        .set_title("Select OpenSSH config file")
                        .pick_file()
                        .await
                        .map(|h| h.path().display().to_string())
                },
                Message::ImportHostsSshFilePicked,
            ),
            HostModalMsg::ImportParseSshConfig => {
                if let Some(HostModal::ImportHosts(st)) = &mut self.host_modal {
                    // Reading through the importer resolves `Include` relative to this file.
                    match parse_ssh_config_file(std::path::Path::new(st.ssh_config_path.trim())) {
                        Ok(parsed) => {
                            st.selected = vec![true; parsed.len()];
                            st.status =
                                Some(format!("Parsed {} OpenSSH host block(s).", parsed.len()));
                            st.error = None;
                            st.preview = parsed;
                        }
                        Err(e) => {
                            st.error = Some(format!("Failed to read SSH config: {e}"));
                        }
                    }
                }
                iced::Task::none()
            }
            HostModalMsg::ImportExportSshConfig => {
                let text_out = export_ssh_config(&self.servers);
                iced::Task::perform(
                    async move {
                        let Some(h) = rfd::AsyncFileDialog::new()
                            .set_title("Export Glyph Servers to OpenSSH Config")
                            .set_file_name("glyph_ssh_config")
                            .save_file()
                            .await
                        else {
                            return Ok(None);
                        };
                        let p = h.path().to_path_buf();
                        tokio::fs::write(&p, text_out.as_bytes())
                            .await
                            .map_err(|e| e.to_string())?;
                        Ok(Some(p.display().to_string()))
                    },
                    Message::ExportSshConfigDone,
                )
            }
            HostModalMsg::ImportBrowsePuttyCsv => iced::Task::perform(
                async {
                    let Some(h) = rfd::AsyncFileDialog::new()
                        .set_title("Select PuTTY .reg or CSV hosts file")
                        .add_filter("Hosts Import", &["reg", "csv", "txt"])
                        .pick_file()
                        .await
                    else {
                        return Ok(None);
                    };
                    let path = h.path().display().to_string();
                    // regedit exports are UTF-16; read bytes and let the importer decode them.
                    let bytes = tokio::fs::read(h.path()).await.map_err(|e| e.to_string())?;
                    Ok(Some((path, decode_text_bytes(&bytes))))
                },
                Message::ImportPuttyFileLoaded,
            ),
            HostModalMsg::ImportPuttyText(txt) => {
                if let Some(HostModal::ImportHosts(st)) = &mut self.host_modal {
                    st.putty_text = txt;
                }
                iced::Task::none()
            }
            HostModalMsg::ImportParsePuttyCsv => {
                if let Some(HostModal::ImportHosts(st)) = &mut self.host_modal {
                    let parsed = parse_putty_or_csv(st.putty_text.as_str());
                    st.selected = vec![true; parsed.len()];
                    st.status = Some(format!("Parsed {} host(s).", parsed.len()));
                    st.error = None;
                    st.preview = parsed;
                }
                iced::Task::none()
            }
            HostModalMsg::ImportCloudProvider(p) => {
                if let Some(HostModal::ImportHosts(st)) = &mut self.host_modal {
                    st.cloud_provider = p;
                }
                iced::Task::none()
            }
            HostModalMsg::ImportCloudToken(t) => {
                if let Some(HostModal::ImportHosts(st)) = &mut self.host_modal {
                    st.cloud_token = t;
                }
                iced::Task::none()
            }
            HostModalMsg::ImportCloudTailnet(tn) => {
                if let Some(HostModal::ImportHosts(st)) = &mut self.host_modal {
                    st.cloud_tailnet = tn;
                }
                iced::Task::none()
            }
            HostModalMsg::ImportFetchCloud => {
                let Some(HostModal::ImportHosts(st)) = &mut self.host_modal else {
                    return iced::Task::none();
                };
                let provider = st.cloud_provider;
                let token = st.cloud_token.clone();
                let tailnet =
                    (!st.cloud_tailnet.trim().is_empty()).then(|| st.cloud_tailnet.clone());
                st.loading = true;
                st.error = None;
                st.status = None;
                iced::Task::perform(
                    async move {
                        fetch_cloud_hosts(provider, &token, tailnet.as_deref())
                            .await
                            .map_err(|e| e.to_string())
                    },
                    Message::CloudHostsFetched,
                )
            }
            HostModalMsg::ImportTargetGroup(g) => {
                if let Some(HostModal::ImportHosts(st)) = &mut self.host_modal {
                    st.target_group_id = g;
                }
                iced::Task::none()
            }
            HostModalMsg::ImportToggleRow(idx, val) => {
                if let Some(HostModal::ImportHosts(st)) = &mut self.host_modal {
                    if let Some(slot) = st.selected.get_mut(idx) {
                        *slot = val;
                    }
                }
                iced::Task::none()
            }
            HostModalMsg::ImportSelectAll(all) => {
                if let Some(HostModal::ImportHosts(st)) = &mut self.host_modal {
                    st.selected.fill(all);
                }
                iced::Task::none()
            }
            HostModalMsg::ImportCommit => {
                let Some(HostModal::ImportHosts(st)) = &mut self.host_modal else {
                    return iced::Task::none();
                };
                let mut picked = Vec::new();
                for (idx, mut h) in st.preview.iter().cloned().enumerate() {
                    if st.selected.get(idx).copied().unwrap_or(false) {
                        if let Some(gid) = &st.target_group_id {
                            h.group_id = Some(gid.clone());
                        }
                        picked.push(h);
                    }
                }
                // Also links OpenSSH ProxyJump aliases to the jump hosts' vault entries.
                let res = self.with_vault(|v| add_imported_servers(v, picked));
                match res {
                    Ok(n) => {
                        self.refresh_vault_cache();
                        self.reload_groups_identities_and_rules();
                        if let Some(HostModal::ImportHosts(st)) = &mut self.host_modal {
                            st.preview.clear();
                            st.selected.clear();
                            st.error = None;
                            st.status = Some(format!("Imported {n} host(s) into Vault."));
                        }
                    }
                    Err(e) => {
                        if let Some(HostModal::ImportHosts(st)) = &mut self.host_modal {
                            st.error = Some(e.to_string());
                        }
                    }
                }
                iced::Task::none()
            }

            // ── Parameterized Snippet Execution ───────────────────────────────
            HostModalMsg::SnippetVarChanged(idx, v) => {
                if let Some(HostModal::SnippetVars(st)) = &mut self.host_modal {
                    if let Some(pair) = st.vars.get_mut(idx) {
                        pair.1 = v;
                    }
                }
                iced::Task::none()
            }
            HostModalMsg::SnippetVarRun => {
                let Some(HostModal::SnippetVars(st)) = self.host_modal.take() else {
                    return iced::Task::none();
                };
                self.host_modal_window = None;
                let map: HashMap<String, String> = st.vars.into_iter().collect();
                let rendered = render_template_cmd(&st.template, &map);
                self.execute_snippet_now(st.window_id, st.snippet_id, rendered);
                iced::Task::none()
            }

            // ── Parallel Multi-Host Group Execution ───────────────────────────
            HostModalMsg::GroupRunCommandChanged(cmd) => {
                if let Some(HostModal::GroupRun(st)) = &mut self.host_modal {
                    st.command = cmd;
                }
                iced::Task::none()
            }
            HostModalMsg::GroupRunGroupChanged(gid) => {
                if let Some(HostModal::GroupRun(st)) = &mut self.host_modal {
                    st.selected_group_id = gid;
                }
                iced::Task::none()
            }
            HostModalMsg::GroupRunExecute => {
                let (cmd, group_filter) = match &self.host_modal {
                    Some(HostModal::GroupRun(st)) => {
                        (st.command.trim().to_string(), st.selected_group_id.clone())
                    }
                    _ => return iced::Task::none(),
                };
                if cmd.is_empty() {
                    if let Some(HostModal::GroupRun(st)) = &mut self.host_modal {
                        st.error = Some("Enter a shell command to run.".to_string());
                    }
                    return iced::Task::none();
                }

                let targets = self.with_vault(|v| {
                    let mut list = Vec::new();
                    let known = v.known_hosts_map();
                    for s in &self.servers {
                        let matches = match &group_filter {
                            None => true,
                            Some(gid) => v.is_server_in_group_subtree(s, gid),
                        };
                        if matches {
                            let cfg = v.get_connection_config(&s.id).ok();
                            list.push((s.id.clone(), display_server_name(s), cfg, known.clone()));
                        }
                    }
                    list
                });

                if targets.is_empty() {
                    if let Some(HostModal::GroupRun(st)) = &mut self.host_modal {
                        st.error = Some("No servers match the chosen group.".to_string());
                    }
                    return iced::Task::none();
                }

                if let Some(HostModal::GroupRun(st)) = &mut self.host_modal {
                    st.error = None;
                    st.running = true;
                    st.results = targets
                        .iter()
                        .map(|(sid, sname, _, _)| GroupRunTargetResult {
                            server_id: sid.clone(),
                            server_name: sname.clone(),
                            status: "Running".to_string(),
                            output: "Executing...".to_string(),
                        })
                        .collect();
                }

                for (sid, _sname, cfg_opt, known_hosts) in targets {
                    let active_sess = self
                        .server_windows
                        .values()
                        // A window that lost its session keeps a dead one:
                        // connect afresh instead of reusing it.
                        .find(|sw| sw.server.id == sid && sw.disconnected.is_none())
                        .map(|sw| sw.session.clone());
                    let cmd_c = cmd.clone();
                    tokio::spawn(async move {
                        let res = if let Some(sess) = active_sess {
                            run_group_command(&sess, &cmd_c).await
                        } else if let Some(cfg) = cfg_opt {
                            let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<SessionEvent>();
                            let (hk_tx, mut hk_rx) = mpsc::unbounded_channel::<HostKeyPrompt>();
                            tokio::spawn(async move { while ev_rx.recv().await.is_some() {} });
                            tokio::spawn(async move {
                                while let Some(prompt) = hk_rx.recv().await {
                                    let _ = prompt.responder.send(false);
                                }
                            });
                            match SshSession::connect(cfg, known_hosts, ev_tx, hk_tx).await {
                                Ok(outcome) => {
                                    let out = run_group_command(&outcome.session, &cmd_c).await;
                                    outcome.session.disconnect().await;
                                    out
                                }
                                Err(e) => Err(e.to_string()),
                            }
                        } else {
                            Err("Failed to build SSH config".to_string())
                        };
                        let _ = app_bus_sender().send(BusEvent::GroupRunHostDone {
                            server_id: sid,
                            result: res,
                        });
                    });
                }

                iced::Task::none()
            }
        }
    }

    /// Snippets page messages that run snippets or change snippet packages.
    /// `handle_commands_msg` names the messages it sends here; this returns
    /// false for any other message.
    pub(crate) fn handle_snippet_runs_and_packages_msg(
        &mut self,
        wid: window::Id,
        msg: CommandsPageMsg,
    ) -> bool {
        // A delete acts only for the item whose "Delete?" question is on screen;
        // the first click on a bin only shows that question. Deleting a plain
        // snippet is checked the same way in `handle_commands_msg`.
        let delete_key = match &msg {
            CommandsPageMsg::DeletePackage(pid) => Some(crate::ui::commands_page::package_key(pid)),
            CommandsPageMsg::DeletePackageSnippet(pid, id) => {
                Some(crate::ui::commands_page::package_snippet_key(pid, *id))
            }
            _ => None,
        };
        if let Some(key) = delete_key {
            let confirmed = self
                .server_windows
                .get_mut(&wid)
                .is_some_and(|s| s.commands.confirm_delete.confirm(&key));
            if !confirmed {
                return true;
            }
        }
        match msg {
            CommandsPageMsg::AskDelete(key) => {
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    srv.commands.confirm_delete.ask(key);
                }
                true
            }
            CommandsPageMsg::CancelDelete => {
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    srv.commands.confirm_delete.cancel();
                }
                true
            }
            CommandsPageMsg::SwitchSubView(sv) => {
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    srv.commands.sub_view = sv;
                    if sv == CommandsSubView::Packages
                        && srv.commands.selected_package_id.is_empty()
                    {
                        if let Some(first) = self.snippet_packages.first() {
                            srv.commands.selected_package_id = first.id.clone();
                        }
                    }
                }
                true
            }
            CommandsPageMsg::Run(id, title, cmd) => {
                self.trigger_snippet_or_prompt(wid, Some(id), title, cmd);
                true
            }
            CommandsPageMsg::RunPackageSnippet(title, cmd) => {
                self.trigger_snippet_or_prompt(wid, None, title, cmd);
                true
            }
            CommandsPageMsg::RunOnGroup(title, cmd) => {
                let default_gid = self
                    .server_windows
                    .get(&wid)
                    .and_then(|s| s.server.group_id.clone());
                self.host_modal_window = Some(wid);
                self.host_modal = Some(HostModal::GroupRun(GroupRunModalState {
                    title,
                    command: cmd,
                    selected_group_id: default_gid,
                    results: Vec::new(),
                    running: false,
                    error: None,
                }));
                true
            }
            CommandsPageMsg::SelectPackage(pid) => {
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    srv.commands.selected_package_id = pid;
                }
                true
            }
            CommandsPageMsg::ToggleNewPackageForm => {
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    srv.commands.show_new_pkg = !srv.commands.show_new_pkg;
                }
                true
            }
            CommandsPageMsg::NewPackageNameInput(v) => {
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    srv.commands.new_pkg_name = v;
                }
                true
            }
            CommandsPageMsg::NewPackageDescInput(v) => {
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    srv.commands.new_pkg_desc = v;
                }
                true
            }
            CommandsPageMsg::AddPackageSubmit => {
                let (name, desc) = match self.server_windows.get(&wid) {
                    Some(s) => (
                        s.commands.new_pkg_name.clone(),
                        s.commands.new_pkg_desc.clone(),
                    ),
                    None => return true,
                };
                let res = self.with_vault(|v| v.add_snippet_package(&name, &desc));
                match res {
                    Ok(pid) => {
                        self.reload_groups_identities_and_rules();
                        if let Some(srv) = self.server_windows.get_mut(&wid) {
                            srv.commands.selected_package_id = pid;
                            srv.commands.new_pkg_name.clear();
                            srv.commands.new_pkg_desc.clear();
                            srv.commands.show_new_pkg = false;
                            srv.commands.error = None;
                        }
                    }
                    Err(e) => {
                        if let Some(srv) = self.server_windows.get_mut(&wid) {
                            srv.commands.error = Some(e.to_string());
                        }
                    }
                }
                true
            }
            CommandsPageMsg::DeletePackage(pid) => {
                let res = self.vault_write("delete the snippet package", |v| {
                    v.delete_snippet_package(&pid)
                });
                self.reload_groups_identities_and_rules();
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    match res {
                        Ok(_) => {
                            srv.commands.error = None;
                            srv.commands.selected_package_id = self
                                .snippet_packages
                                .first()
                                .map(|p| p.id.clone())
                                .unwrap_or_default();
                        }
                        Err(e) => srv.commands.error = Some(e),
                    }
                }
                true
            }
            CommandsPageMsg::AddPackageSnippetSubmit => {
                let (pid, name, cmd) = match self.server_windows.get(&wid) {
                    Some(s) => {
                        let pid = if s.commands.selected_package_id.is_empty() {
                            self.snippet_packages
                                .first()
                                .map(|p| p.id.clone())
                                .unwrap_or_default()
                        } else {
                            s.commands.selected_package_id.clone()
                        };
                        (pid, s.commands.new_name.clone(), s.commands.new_cmd.clone())
                    }
                    None => return true,
                };
                if name.trim().is_empty() || cmd.trim().is_empty() {
                    if let Some(srv) = self.server_windows.get_mut(&wid) {
                        srv.commands.error =
                            Some("Enter both a Snippet Name and Shell Command.".into());
                    }
                    return true;
                }
                let res = self.with_vault(|v| v.add_package_snippet(&pid, &name, &cmd));
                match res {
                    Ok(_) => {
                        self.reload_groups_identities_and_rules();
                        if let Some(srv) = self.server_windows.get_mut(&wid) {
                            srv.commands.new_name.clear();
                            srv.commands.new_cmd.clear();
                            srv.commands.error = None;
                        }
                    }
                    Err(e) => {
                        if let Some(srv) = self.server_windows.get_mut(&wid) {
                            srv.commands.error = Some(e.to_string());
                        }
                    }
                }
                true
            }
            CommandsPageMsg::DeletePackageSnippet(pid, sid) => {
                let res = self.vault_write("delete the snippet", |v| {
                    v.remove_package_snippet(&pid, sid)
                });
                self.reload_groups_identities_and_rules();
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    srv.commands.error = res.err();
                }
                true
            }
            _ => false,
        }
    }
}

/// Runs one command of a group run and reports failure honestly: a command that
/// exits non-zero, is killed, or has its output cut off is not a success.
async fn run_group_command(sess: &SshSession, cmd: &str) -> Result<String, String> {
    let out = sess
        .exec_with(cmd, glyph_core::ssh::ExecOptions::default())
        .await
        .map_err(|e| format!("{e:#}"))?;
    if out.success() {
        return Ok(out.stdout);
    }
    let mut msg = out.failure_message();
    let printed = out.stdout.trim();
    if !printed.is_empty() && !msg.contains(printed) {
        msg.push_str("\n--- output ---\n");
        msg.push_str(printed);
    }
    Err(msg)
}
