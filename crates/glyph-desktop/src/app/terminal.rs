//! A server window's sidebar and its terminal page: tabs, split view, search,
//! recording, pasting and what the terminal widget reports.

use super::*;

impl GlyphApp {
    pub(super) fn handle_sidebar_msg(&mut self, wid: window::Id, msg: SidebarMsg) -> Task<Message> {
        match msg {
            SidebarMsg::SelectTab(tab) => {
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    srv.active_tab = tab;
                    match tab {
                        ServerTab::Terminal => {
                            let active = srv.terminal.active_tab_id.clone();
                            srv.terminal.focused_tab_id = active;
                        }
                        ServerTab::Tunnels => {
                            spawn_list_tunnels(wid, srv.session.clone());
                        }
                        ServerTab::Containers
                            if !srv.containers.loaded_once && !srv.containers.loading =>
                        {
                            srv.containers.loading = true;
                            spawn_list_containers(wid, srv.session.clone());
                        }
                        ServerTab::Dashboard
                        | ServerTab::Sftp
                        | ServerTab::Commands
                        | ServerTab::Secrets
                        | ServerTab::Containers
                        | ServerTab::Vnc => {}
                    }
                }
                Task::none()
            }
            SidebarMsg::OpenMobile => {
                Task::batch([self.open_mobile_modal(), self.show_manager_window()])
            }
            SidebarMsg::Disconnect => self.handle_window_close(wid),
            SidebarMsg::OpenGithub => {
                titlebar::open_url_in_browser("https://github.com/TheLunatic1");
                Task::none()
            }
        }
    }

    pub(super) fn handle_terminal_msg(
        &mut self,
        wid: window::Id,
        msg: TerminalPageMsg,
    ) -> Task<Message> {
        let Some(srv) = self.server_windows.get_mut(&wid) else {
            return Task::none();
        };

        match msg {
            TerminalPageMsg::NewTab => {
                if srv.disconnected.is_some() {
                    srv.terminal.notice =
                        Some("Not connected. Reconnect before opening a new tab.".to_string());
                    return Task::none();
                }
                let tid = srv.terminal.add_tab();
                terminal_page::spawn_open_shell(
                    srv.session.clone(),
                    tid,
                    100,
                    30,
                    wid,
                    srv.output_gate.clone(),
                );
            }
            TerminalPageMsg::SelectTab(tid) => srv.terminal.select_tab(&tid),
            TerminalPageMsg::CloseTab(tid) => {
                if srv.terminal.remove_tab(&tid) {
                    let sess = srv.session.clone();
                    tokio::spawn(async move {
                        sess.close_shell(&tid).await;
                    });
                }
            }
            TerminalPageMsg::ToggleSplit => {
                if srv.terminal.split_tab_id.is_some() {
                    srv.terminal.split_tab_id = None;
                    srv.terminal.focused_tab_id = srv.terminal.active_tab_id.clone();
                } else if let Some(other_id) = srv
                    .terminal
                    .tabs
                    .iter()
                    .find(|t| t.id != srv.terminal.active_tab_id)
                    .map(|t| t.id.clone())
                {
                    srv.terminal.split_tab_id = Some(other_id.clone());
                    srv.terminal.focused_tab_id = other_id;
                } else if srv.disconnected.is_none() {
                    let prev_active = srv.terminal.active_tab_id.clone();
                    let new_id = srv.terminal.add_tab();
                    srv.terminal.active_tab_id = prev_active;
                    srv.terminal.split_tab_id = Some(new_id.clone());
                    srv.terminal.focused_tab_id = new_id.clone();
                    terminal_page::spawn_open_shell(
                        srv.session.clone(),
                        new_id,
                        50,
                        30,
                        wid,
                        srv.output_gate.clone(),
                    );
                }
            }
            TerminalPageMsg::SelectTheme(theme_id) => {
                srv.terminal.theme = theme_id;
            }
            TerminalPageMsg::FontSmaller => {
                srv.terminal.font_size = (srv.terminal.font_size - 1.0).max(10.0);
            }
            TerminalPageMsg::FontLarger => {
                srv.terminal.font_size = (srv.terminal.font_size + 1.0).min(26.0);
            }
            TerminalPageMsg::ToggleSearch => {
                if srv.terminal.show_search {
                    srv.terminal.close_search();
                } else {
                    srv.terminal.show_search = true;
                    srv.terminal.keys_elsewhere = true;
                    return focus_input(crate::ui::focus::TERMINAL_SEARCH_INPUT);
                }
            }
            TerminalPageMsg::CloseMenus => {
                srv.terminal.show_snippets = false;
                srv.terminal.show_secrets = false;
            }
            TerminalPageMsg::DismissNotice => srv.terminal.notice = None,
            TerminalPageMsg::CancelPaste => srv.terminal.pending_paste = None,
            TerminalPageMsg::ConfirmPaste => {
                if let Some(paste) = srv.terminal.pending_paste.take() {
                    let payload = srv
                        .terminal
                        .tabs
                        .iter()
                        .find(|t| t.id == paste.tab_id)
                        .map(|tab| tab.emulator.paste_bytes(&paste.text));
                    if let Some(payload) = payload {
                        self.send_terminal_payload(wid, &paste.tab_id, payload);
                    }
                    return Task::none();
                }
            }
            TerminalPageMsg::SearchInput(q) => {
                srv.terminal.search_text = q.clone();
                if let Some(tab) = srv.terminal.active_tab_mut() {
                    if q.is_empty() {
                        tab.emulator.clear_search();
                    } else {
                        tab.emulator.search(&q, false);
                    }
                }
            }
            TerminalPageMsg::SearchNext => {
                let q = srv.terminal.search_text.clone();
                if let Some(tab) = srv.terminal.active_tab_mut() {
                    if !q.is_empty() {
                        tab.emulator.search(&q, true);
                    }
                }
            }
            TerminalPageMsg::SearchPrev => {
                let q = srv.terminal.search_text.clone();
                if let Some(tab) = srv.terminal.active_tab_mut() {
                    if !q.is_empty() {
                        tab.emulator.search(&q, false);
                    }
                }
            }
            TerminalPageMsg::ClearActive => {
                if let Some(tab) = srv.terminal.active_tab_mut() {
                    tab.emulator.clear();
                }
            }
            TerminalPageMsg::ToggleSnippets => {
                srv.terminal.show_snippets = !srv.terminal.show_snippets;
                if srv.terminal.show_snippets {
                    srv.terminal.show_secrets = false;
                }
            }
            TerminalPageMsg::ToggleSecrets => {
                srv.terminal.show_secrets = !srv.terminal.show_secrets;
                if srv.terminal.show_secrets {
                    srv.terminal.show_snippets = false;
                }
            }
            TerminalPageMsg::SetBroadcast(mode) => {
                srv.terminal.broadcast_mode = mode;
            }
            TerminalPageMsg::ToggleHighlights => {
                srv.terminal.highlights_enabled = !srv.terminal.highlights_enabled;
            }
            TerminalPageMsg::ToggleRecording => {
                // The pane the user is working in, not always the left one.
                let active_id = srv.terminal.target_tab_id();
                if let Some(rec) = srv.terminal.recorders.remove(&active_id) {
                    srv.terminal.notice =
                        Some(format!("Saved .cast recording -> {}", rec.path().display()));
                } else {
                    let label = format!("{}-{}", display_server_name(&srv.server), active_id);
                    let (cols, rows) = srv
                        .terminal
                        .tabs
                        .iter()
                        .find(|t| t.id == active_id)
                        .map(|t| (t.emulator.cols() as u16, t.emulator.rows() as u16))
                        .unwrap_or((100, 30));
                    match glyph_terminal::SessionRecorder::start(
                        &label,
                        u32::from(cols),
                        u32::from(rows),
                    ) {
                        Ok(rec) => {
                            srv.terminal.notice =
                                Some(format!("Recording .cast -> {}", rec.path().display()));
                            srv.terminal.recorders.insert(active_id, rec);
                        }
                        Err(e) => srv.terminal.notice = Some(format!("Record error: {e}")),
                    }
                }
            }
            TerminalPageMsg::ExportPlainLog => {
                let active_id = srv.terminal.target_tab_id();
                let label = format!("{}-{}", display_server_name(&srv.server), active_id);
                if let Some(tab) = srv.terminal.tabs.iter().find(|t| t.id == active_id) {
                    let body = tab.emulator.all_text();
                    match glyph_terminal::export_plain_log(&label, &body) {
                        Ok(p) => {
                            srv.terminal.notice =
                                Some(format!("Exported plain log -> {}", p.display()));
                        }
                        Err(e) => srv.terminal.notice = Some(format!("Log export error: {e}")),
                    }
                }
            }
            TerminalPageMsg::RunSnippet(cmd) => {
                srv.terminal.show_snippets = false;
                self.trigger_snippet_or_prompt(wid, None, "Quick Snippet".to_string(), cmd);
                return Task::none();
            }
            TerminalPageMsg::InjectSecret(secret_id) => {
                srv.terminal.show_secrets = false;
                let secret_val = self
                    .vault
                    .lock()
                    .map_err(|_| "the vault is busy".to_string())
                    .and_then(|v| v.get_secret_value(&secret_id).map_err(|e| format!("{e:#}")));
                match secret_val {
                    Ok(Some(val)) => {
                        let target = srv.terminal.target_tab_id();
                        srv.terminal.send_input(&target, val.into_bytes());
                    }
                    Ok(None) => {
                        srv.terminal.notice =
                            Some("Nothing was typed: this secret no longer exists.".to_string());
                    }
                    Err(e) => {
                        srv.terminal.notice = Some(format!(
                            "Nothing was typed: the secret could not be decrypted ({e})."
                        ));
                    }
                }
            }
            TerminalPageMsg::CanvasAction(tid, ev) => {
                return self.handle_terminal_canvas_event(wid, tid, ev);
            }
        }

        Task::none()
    }

    /// What the terminal widget of tab `tid` reports: typing, mouse, resizes,
    /// copy and paste, selection and scrolling.
    fn handle_terminal_canvas_event(
        &mut self,
        wid: window::Id,
        tid: String,
        ev: TerminalEvent,
    ) -> Task<Message> {
        let Some(srv) = self.server_windows.get_mut(&wid) else {
            return Task::none();
        };
        match ev {
            TerminalEvent::Input(bytes) => {
                // Typing dismisses the selection, so a later Ctrl+C interrupts.
                if let Some(tab) = srv.terminal.tabs.iter_mut().find(|t| t.id == tid) {
                    tab.emulator.clear_selection();
                }
                self.send_terminal_payload(wid, &tid, bytes);
                return Task::none();
            }
            TerminalEvent::MouseInput(bytes) => {
                // Mouse reports belong to the program under the pointer only: they
                // are never broadcast to other tabs or windows.
                srv.terminal.focused_tab_id = tid.clone();
                srv.terminal.keys_elsewhere = false;
                srv.terminal.send_input(&tid, bytes);
            }
            TerminalEvent::MouseMotion(bytes) => {
                // Moving the pointer over a pane must not take focus from the search
                // box or from another pane: only forward the report.
                srv.terminal.send_input(&tid, bytes);
            }
            TerminalEvent::Resized { cols, rows } => {
                srv.terminal.resize_pane(&tid, cols, rows);
            }
            TerminalEvent::CopyText(txt) => {
                clipboard_set(txt);
                if let Some(tab) = srv.terminal.tabs.iter_mut().find(|t| t.id == tid) {
                    tab.emulator.clear_selection();
                }
            }
            TerminalEvent::PasteRequested => {
                if let Some(txt) = clipboard_get() {
                    // Text that would run as commands the moment it arrives, or
                    // that fans out to other terminals, is confirmed first.
                    let bracketed = srv
                        .terminal
                        .tabs
                        .iter()
                        .find(|t| t.id == tid)
                        .is_some_and(|tab| tab.emulator.bracketed_paste_mode());
                    if terminal_page::paste_warning(&txt, bracketed, srv.terminal.broadcast_mode)
                        .is_some()
                    {
                        srv.terminal.pending_paste = Some(terminal_page::PendingPaste {
                            tab_id: tid,
                            text: txt,
                        });
                        return Task::none();
                    }
                    // Wrapped in bracketed-paste markers when the remote shell asked
                    // for them, so pasted line breaks are not executed one by one.
                    let payload = srv
                        .terminal
                        .tabs
                        .iter()
                        .find(|t| t.id == tid)
                        .map(|tab| tab.emulator.paste_bytes(&txt));
                    if let Some(payload) = payload {
                        self.send_terminal_payload(wid, &tid, payload);
                    }
                    return Task::none();
                }
            }
            TerminalEvent::ToggleSearch => {
                // Same behaviour as the toolbar button.
                return self.handle_terminal_msg(wid, TerminalPageMsg::ToggleSearch);
            }
            TerminalEvent::FocusRequested => {
                srv.terminal.focused_tab_id = tid;
                srv.terminal.keys_elsewhere = false;
            }
            TerminalEvent::StartSelection { col, row, kind } => {
                srv.terminal.focused_tab_id = tid.clone();
                srv.terminal.keys_elsewhere = false;
                if let Some(tab) = srv.terminal.tabs.iter_mut().find(|t| t.id == tid) {
                    tab.emulator.start_selection_with(kind, col, row);
                }
            }
            TerminalEvent::UpdateSelection { col, row } => {
                if let Some(tab) = srv.terminal.tabs.iter_mut().find(|t| t.id == tid) {
                    tab.emulator.update_selection(col, row);
                }
            }
            TerminalEvent::WheelScroll(delta) => {
                if let Some(tab) = srv.terminal.tabs.iter_mut().find(|t| t.id == tid) {
                    tab.emulator.scroll_display(delta);
                }
            }
        }
        Task::none()
    }
}
