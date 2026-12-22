//! Window lifecycle: opening, showing and closing the manager and server
//! windows, quitting, a server window's session ending, and the per-window
//! questions (unsaved file, overwrite a local file).

use super::*;

impl GlyphApp {
    pub(crate) fn show_manager_window(&mut self) -> Task<Message> {
        self.show_splash = false;
        if let Some(mid) = self.manager_window {
            self.manager_visible = true;
            Task::batch([
                window::set_mode(mid, window::Mode::Windowed),
                window::gain_focus(mid),
            ])
        } else {
            let (mid, task) = window::open(manager_window_settings());
            self.manager_window = Some(mid);
            self.manager_visible = true;
            task.discard()
        }
    }

    pub(crate) fn reveal_server_window(&mut self, wid: window::Id) -> Task<Message> {
        Task::batch([
            window::set_mode(wid, window::Mode::Windowed),
            window::gain_focus(wid),
        ])
    }

    /// Quits, unless a remote file with unsaved changes is open: then the window
    /// holding it asks first, and quitting continues from the answer.
    pub(crate) fn request_quit(&mut self) -> Task<Message> {
        let blocking = self
            .server_windows
            .iter()
            .find(|(_, s)| s.editor_guard() != EditorGuard::Proceed)
            .map(|(&wid, s)| (wid, s.editor_guard()));
        let Some((wid, guard)) = blocking else {
            return self.quit_all();
        };
        if self.locked {
            self.lock_screen.error = Some(
                "A remote file has unsaved changes. Unlock Glyph to save or discard it before quitting."
                    .to_string(),
            );
            return self.show_manager_window();
        }
        if let Some(srv) = self.server_windows.get_mut(&wid) {
            srv.active_tab = ServerTab::Sftp;
            if guard == EditorGuard::Ask {
                let path = srv
                    .sftp
                    .editor
                    .as_ref()
                    .map(|e| e.path.clone())
                    .unwrap_or_default();
                srv.confirm = Some(WindowConfirm::UnsavedEditor {
                    path,
                    then: EditorFollowUp::Quit,
                });
            } else {
                srv.editor_after_save = Some(EditorFollowUp::Quit);
            }
        }
        self.reveal_server_window(wid)
    }

    pub(super) fn quit_all(&mut self) -> Task<Message> {
        self.cancel_pending_connect("quitting");
        self.is_quitting = true;
        let sessions: Vec<SshSession> = self
            .server_windows
            .values()
            .map(|s| s.session.clone())
            .collect();
        for srv in self.server_windows.values() {
            if let Some(vh) = &srv.vnc.handle {
                vh.disconnect();
            }
        }
        for qt in self.quick_windows.values() {
            qt.transport.close();
        }
        self.quick_windows.clear();
        self.server_windows.clear();
        let api_handle = api_handle_cell().lock().ok().and_then(|mut g| g.take());
        let api_sessions = Arc::clone(&self.api_sessions);
        tokio::spawn(async move {
            api_sessions.lock().await.clear();
            if let Some(h) = api_handle {
                h.shutdown().await;
            }
            for sess in sessions {
                sess.disconnect().await;
            }
        });
        // The activity log is written by its own thread; give it a moment to
        // put the last lines on disk before the process goes away.
        self.logger.flush();
        iced::exit()
    }

    pub(super) fn on_window_opened(&mut self, wid: window::Id) -> Task<Message> {
        if !self.tray_initialized {
            self.tray_initialized = true;
            self.tray = TrayManager::init(&self.servers);
            if let Some(tray) = &self.tray {
                tray.set_locked(self.locked);
            }
        }
        if Some(wid) == self.manager_window {
            if self.show_splash && self.splash_started_at.is_none() {
                self.splash_started_at = Some(Instant::now());
            }
            if !self.launched_by_mcp {
                return window::gain_focus(wid);
            }
        }
        Task::none()
    }

    pub(super) fn on_window_resized(&mut self, wid: window::Id, size: Size) -> Task<Message> {
        if Some(wid) == self.manager_window {
            self.manager_size = size;
        } else if let Some(srv) = self.server_windows.get_mut(&wid) {
            srv.window_size = size;
        }
        Task::none()
    }

    pub(super) fn handle_titlebar_msg(
        &mut self,
        wid: window::Id,
        msg: TitleBarMsg,
    ) -> Task<Message> {
        match msg {
            TitleBarMsg::Close => self.handle_window_close(wid),
            TitleBarMsg::ToggleLogs => {
                self.logger.toggle();
                Task::none()
            }
            other => titlebar::handle_titlebar_action(wid, other),
        }
    }

    pub(crate) fn handle_window_close(&mut self, wid: window::Id) -> Task<Message> {
        if Some(wid) == self.manager_window {
            let has_children = !self.server_windows.is_empty() || !self.quick_windows.is_empty();
            if !self.is_quitting && (self.tray.is_some() || has_children) {
                self.manager_window = None;
                self.manager_visible = false;
                self.logger.push(
                    LogLevel::Info,
                    "Window",
                    if has_children {
                        "Closed Manager window while active child sessions continue running"
                    } else {
                        "Closed Manager window to system tray"
                    },
                );
                return window::close(wid);
            }
            return self.request_quit();
        }

        if let Some(qt) = self.quick_windows.remove(&wid) {
            let title = qt.title();
            qt.transport.close();
            self.logger.push(
                LogLevel::Info,
                "Terminal",
                format!("Closed quick terminal: {title}"),
            );
            let mut tasks = vec![window::close(wid)];
            if self.manager_window.is_none()
                && self.server_windows.is_empty()
                && self.quick_windows.is_empty()
                && self.tray.is_none()
            {
                tasks.push(self.show_manager_window());
            }
            return Task::batch(tasks);
        }

        if let Some(srv) = self.server_windows.get_mut(&wid) {
            match srv.editor_guard() {
                EditorGuard::Proceed => {}
                EditorGuard::Busy => {
                    srv.sftp.status =
                        Some("Saving the open file. Close the window once it is saved.".into());
                    return Task::none();
                }
                EditorGuard::Ask => {
                    // While locked the question cannot be shown; the window stays.
                    if !self.locked {
                        let path = srv
                            .sftp
                            .editor
                            .as_ref()
                            .map(|e| e.path.clone())
                            .unwrap_or_default();
                        srv.active_tab = ServerTab::Sftp;
                        srv.confirm = Some(WindowConfirm::UnsavedEditor {
                            path,
                            then: EditorFollowUp::CloseWindow,
                        });
                    }
                    return Task::none();
                }
            }
        }
        self.close_server_window(wid)
    }

    /// Closes a server window without asking. Callers check for unsaved text first.
    pub(crate) fn close_server_window(&mut self, wid: window::Id) -> Task<Message> {
        if matches!(&self.pending_connect, Some(p) if p.target_window == Some(wid)) {
            self.cancel_pending_connect("window closed");
            if matches!(self.modal, Some(ManagerModal::Connecting(_))) {
                self.modal = None;
            }
        }
        if let Some(srv) = self.server_windows.remove(&wid) {
            // Windows that showed this server in their right pane go back to
            // the local pane and say why.
            let mut relist = Vec::new();
            for (&other, other_srv) in &mut self.server_windows {
                if other_srv.sftp.peer_closed(wid) {
                    relist.push((other, other_srv.sftp.local_path.clone()));
                }
            }
            for (other, path) in relist {
                self.start_local_listing(other, path);
            }
            if let Some(vh) = &srv.vnc.handle {
                vh.disconnect();
            }
            let name = display_server_name(&srv.server);
            let sid = srv.server.id;
            let vnc_started = srv.vnc.started.clone();
            let sess = srv.session;
            let api_sessions = Arc::clone(&self.api_sessions);
            tokio::spawn(async move {
                api_sessions.lock().await.remove(&sid);
                // A VNC server Glyph started for this window goes with it. If this
                // does not get through, the server stops itself (no viewer for
                // 10 minutes).
                if let Some(started) = vnc_started {
                    let _ =
                        glyph_core::vnc_setup::stop(&sess, &started.dir, started.use_sudo).await;
                }
                sess.disconnect().await;
            });
            self.rebuild_palette();
            self.logger.push(
                LogLevel::Info,
                "SSH",
                format!("Closed session window: {name}"),
            );
            let mut tasks = vec![window::close(wid)];
            if self.manager_window.is_none()
                && self.server_windows.is_empty()
                && self.quick_windows.is_empty()
                && self.tray.is_none()
            {
                tasks.push(self.show_manager_window());
            }
            return Task::batch(tasks);
        }

        window::close(wid)
    }

    /// Applies what a server window's SSH session reports: statistics, shell
    /// output and the end of the session.
    pub(super) fn on_session_event(&mut self, wid: window::Id, sev: SessionEvent) {
        let Some(srv) = self.server_windows.get_mut(&wid) else {
            return;
        };
        match sev {
            SessionEvent::Status(_) => {}
            SessionEvent::Stats(snap) => {
                srv.dashboard.set_stats(snap);
            }
            SessionEvent::StatsUnavailable(why) => {
                srv.dashboard.set_unavailable(why);
            }
            SessionEvent::Shell(ShellEvent::Data { tab_id, bytes }) => {
                if let Some(rec) = srv.terminal.recorders.get_mut(&tab_id) {
                    rec.record_output(&bytes);
                }
                srv.terminal.feed_output(&tab_id, &bytes);
                // Processed: the reader may hand over this much more.
                srv.output_gate.ack(bytes.len());
            }
            SessionEvent::Shell(ShellEvent::Closed { tab_id }) => {
                srv.terminal.mark_closed(&tab_id);
            }
            SessionEvent::Disconnected(reason) => self.on_session_disconnected(wid, reason),
        }
    }

    fn on_session_disconnected(&mut self, wid: window::Id, reason: String) {
        let Some(srv) = self.server_windows.get_mut(&wid) else {
            return;
        };
        // After a reconnect the old session can still report its
        // end; that says nothing about the session in use now.
        let stale = !srv.session.closed_token().is_cancelled();
        if srv.disconnected.is_none() && !stale {
            let name = display_server_name(&srv.server);
            let sid = srv.server.id.clone();
            if let Some(vh) = &srv.vnc.handle {
                vh.disconnect();
            }
            // The window stays: scrollback, tabs and any unsaved
            // editor text are still there, with a Reconnect button.
            srv.disconnected = Some(reason.clone());
            let tab_ids: Vec<String> = srv.terminal.shell_tab_ids();
            for tab_id in tab_ids {
                srv.terminal.feed_output(
                    &tab_id,
                    format!(
                        "\r\n\x1b[31m--- disconnected: {} ---\x1b[0m\r\n",
                        reason.replace(['\r', '\n', '\x1b'], " ")
                    )
                    .as_bytes(),
                );
                srv.terminal.mark_closed(&tab_id);
            }
            if let Some(ed) = &mut srv.sftp.editor {
                ed.saving = false;
            }
            let api_sessions = Arc::clone(&self.api_sessions);
            tokio::spawn(async move {
                api_sessions.lock().await.remove(&sid);
            });
            self.rebuild_palette();
            self.logger.push(
                LogLevel::Error,
                "SSH",
                format!("Disconnected from {name}: {reason}"),
            );
        }
    }

    pub(super) fn handle_server_window_msg(
        &mut self,
        wid: window::Id,
        msg: ServerWindowMsg,
    ) -> Task<Message> {
        match msg {
            ServerWindowMsg::Reconnect => {
                let Some(srv) = self.server_windows.get(&wid) else {
                    return Task::none();
                };
                if srv.disconnected.is_none() {
                    return Task::none();
                }
                let sid = srv.server.id.clone();
                // A second click while the attempt runs is ignored by start_connect.
                self.start_connect(sid)
            }
            ServerWindowMsg::CloseWindow => self.handle_window_close(wid),
        }
    }

    /// Carries on with what the unsaved-file question interrupted.
    pub(super) fn run_editor_follow_up(
        &mut self,
        wid: window::Id,
        then: EditorFollowUp,
    ) -> Task<Message> {
        match then {
            EditorFollowUp::CloseEditor => {
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    srv.sftp.editor = None;
                }
                Task::none()
            }
            EditorFollowUp::CloseWindow => self.close_server_window(wid),
            EditorFollowUp::Quit => self.request_quit(),
        }
    }

    pub(super) fn handle_window_confirm(
        &mut self,
        wid: window::Id,
        choice: ConfirmChoice,
    ) -> Task<Message> {
        let Some(srv) = self.server_windows.get_mut(&wid) else {
            return Task::none();
        };
        let Some(confirm) = srv.confirm.take() else {
            return Task::none();
        };
        match (confirm, choice) {
            (_, ConfirmChoice::Cancel) => Task::none(),
            (WindowConfirm::UnsavedEditor { then, .. }, ConfirmChoice::Secondary) => {
                // Discard: the user chose to lose the text.
                srv.sftp.editor = None;
                self.run_editor_follow_up(wid, then)
            }
            (WindowConfirm::UnsavedEditor { path, then }, ConfirmChoice::Primary) => {
                if srv.disconnected.is_some() {
                    srv.confirm = Some(WindowConfirm::UnsavedEditor { path, then });
                    srv.sftp.error = Some(
                        "Not connected: reconnect to save this file, or discard the changes."
                            .to_string(),
                    );
                    return Task::none();
                }
                // The follow-up runs when the save reports success; a failed save
                // leaves the editor open with its text.
                srv.editor_after_save = Some(then);
                self.handle_sftp_msg(wid, SftpPageMsg::EditorSave)
            }
            (
                WindowConfirm::OverwriteLocal {
                    remote_path,
                    local_path,
                },
                ConfirmChoice::Primary,
            ) => {
                self.enqueue_download_file(wid, remote_path, local_path);
                Task::none()
            }
            (
                WindowConfirm::OverwriteLocal {
                    remote_path,
                    local_path,
                },
                ConfirmChoice::Secondary,
            ) => {
                // Keep both: the download goes to "name (1).ext", the first free one.
                tokio::spawn(async move {
                    let free = tokio::task::spawn_blocking(move || {
                        unique_sibling_path(&local_path, |p| p.exists())
                    })
                    .await
                    .ok()
                    .flatten();
                    if let Some(local_path) = free {
                        let _ = app_bus_sender().send(BusEvent::DownloadTargetChecked {
                            window_id: wid,
                            remote_path,
                            local_path,
                            exists: false,
                        });
                    }
                });
                Task::none()
            }
        }
    }
}

fn load_window_icon() -> Option<window::Icon> {
    // Decoded and scaled once: this used to run on the UI thread for every window.
    static ICON_RGBA: OnceLock<Option<(Vec<u8>, u32, u32)>> = OnceLock::new();
    let (bytes, w, h) = ICON_RGBA
        .get_or_init(|| {
            let img = image::load_from_memory(LOGO_PNG).ok()?.resize(
                64,
                64,
                image::imageops::FilterType::Lanczos3,
            );
            let rgba = img.to_rgba8();
            let (w, h) = rgba.dimensions();
            Some((rgba.into_raw(), w, h))
        })
        .as_ref()?;
    window::icon::from_rgba(bytes.clone(), *w, *h).ok()
}

fn build_platform_settings() -> window::settings::PlatformSpecific {
    #[cfg(target_os = "windows")]
    {
        window::settings::PlatformSpecific {
            undecorated_shadow: true,
            corner_preference: CornerPreference::Round,
            ..Default::default()
        }
    }
    #[cfg(target_os = "macos")]
    {
        window::settings::PlatformSpecific {
            title_hidden: true,
            titlebar_transparent: true,
            fullsize_content_view: true,
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        window::settings::PlatformSpecific::default()
    }
}

pub(super) fn manager_window_settings() -> window::Settings {
    window::Settings {
        size: Size::new(1200.0, 800.0),
        min_size: Some(Size::new(880.0, 600.0)),
        resizable: true,
        decorations: cfg!(target_os = "macos"),
        exit_on_close_request: false,
        icon: load_window_icon(),
        platform_specific: build_platform_settings(),
        ..Default::default()
    }
}

fn server_window_settings_impl(visible: bool) -> window::Settings {
    window::Settings {
        size: Size::new(1280.0, 820.0),
        min_size: Some(Size::new(960.0, 640.0)),
        visible,
        resizable: true,
        decorations: cfg!(target_os = "macos"),
        exit_on_close_request: false,
        icon: load_window_icon(),
        platform_specific: build_platform_settings(),
        ..Default::default()
    }
}

pub(crate) fn server_window_settings() -> window::Settings {
    server_window_settings_impl(true)
}
