//! The SFTP page: remote browsing, the remote file editor, file prompts,
//! uploads and downloads. The second pane and the transfer queue are in
//! `sftp_and_tunnel_handlers.rs`.

use super::*;

impl GlyphApp {
    pub(super) fn handle_sftp_msg(&mut self, wid: window::Id, msg: SftpPageMsg) -> Task<Message> {
        // Without a session only the editor's own text can still be worked on.
        if let Some(srv) = self.server_windows.get_mut(&wid) {
            if srv.disconnected.is_some()
                && !matches!(msg, SftpPageMsg::EditorAction(_) | SftpPageMsg::EditorClose)
            {
                srv.sftp.error =
                    Some("Not connected. Use Reconnect at the top of this window.".to_string());
                return Task::none();
            }
            // Opening another file would replace the editor.
            if matches!(msg, SftpPageMsg::OpenEntry(_, false))
                && srv.editor_guard() != EditorGuard::Proceed
            {
                srv.sftp.status =
                    Some("Save or close the open file before opening another one.".to_string());
                return Task::none();
            }
        }
        let Some(srv) = self.server_windows.get_mut(&wid) else {
            return Task::none();
        };
        let sess = srv.session.clone();

        match msg {
            msg @ (SftpPageMsg::ToggleDualPane
            | SftpPageMsg::SelectRightPane(_)
            | SftpPageMsg::LocalGoUp
            | SftpPageMsg::LocalNavigate(_)
            | SftpPageMsg::LocalRefresh
            | SftpPageMsg::LocalUploadFile(_)
            | SftpPageMsg::DownloadToLocalPane(..)
            | SftpPageMsg::PeerGoUp
            | SftpPageMsg::PeerNavigate(_)
            | SftpPageMsg::PeerRefresh
            | SftpPageMsg::CopyLeftToPeer(..)
            | SftpPageMsg::CopyPeerToLeft(..)
            | SftpPageMsg::ToggleQueueDrawer
            | SftpPageMsg::CancelTransfer(_)
            | SftpPageMsg::ClearCompletedTransfers) => {
                self.handle_sftp_dual_pane_and_queue_msg(wid, msg);
            }
            SftpPageMsg::OpenRoot => {
                srv.sftp.loading = true;
                srv.sftp.error = None;
                spawn_sftp_readdir(wid, sess, "/".to_string());
            }
            SftpPageMsg::Navigate(path) => {
                srv.sftp.loading = true;
                srv.sftp.error = None;
                srv.sftp.copied_path = false;
                spawn_sftp_readdir(wid, sess, path);
            }
            SftpPageMsg::GoUp => {
                let parent = remote_parent(&srv.sftp.current_path);
                srv.sftp.loading = true;
                srv.sftp.error = None;
                spawn_sftp_readdir(wid, sess, parent);
            }
            SftpPageMsg::Refresh => {
                srv.sftp.loading = true;
                srv.sftp.error = None;
                spawn_sftp_readdir(wid, sess, srv.sftp.current_path.clone());
            }
            SftpPageMsg::CopyCurrentPath => {
                clipboard_set(srv.sftp.current_path.clone());
                srv.sftp.copied_path = true;
            }
            SftpPageMsg::ToggleSort(col) => {
                if srv.sftp.sort_col == col {
                    srv.sftp.sort_asc = !srv.sftp.sort_asc;
                } else {
                    srv.sftp.sort_col = col;
                    srv.sftp.sort_asc = true;
                }
            }
            SftpPageMsg::OpenEntry(path, is_dir) => {
                if is_dir {
                    srv.sftp.loading = true;
                    srv.sftp.error = None;
                    spawn_sftp_readdir(wid, sess, path);
                } else {
                    tokio::spawn(async move {
                        let res = sess.sftp_read_text(&path).await.map_err(|e| e.to_string());
                        let _ = app_bus_sender().send(BusEvent::SftpFileRead(wid, path, res));
                    });
                }
            }
            SftpPageMsg::DownloadFile(remote_path, name) => {
                // The name comes from the server; only a plain file name is
                // offered to the save dialog, which itself asks before replacing.
                let name = sanitize_file_name(&name);
                return Task::perform(
                    async move {
                        let opt = rfd::AsyncFileDialog::new()
                            .set_title("Save Remote File")
                            .set_file_name(&name)
                            .save_file()
                            .await
                            .map(|h| h.path().to_path_buf());
                        (remote_path, opt)
                    },
                    move |(rp, opt)| Message::SftpDownloadSavePicked(wid, rp, opt),
                );
            }
            SftpPageMsg::UploadPickFiles => {
                return Task::perform(
                    async {
                        rfd::AsyncFileDialog::new()
                            .set_title("Select Files to Upload via SFTP")
                            .pick_files()
                            .await
                            .unwrap_or_default()
                            .into_iter()
                            .map(|h| h.path().to_path_buf())
                            .collect()
                    },
                    move |paths| Message::SftpUploadPicked(wid, paths),
                );
            }
            SftpPageMsg::CopyItem(entry) => {
                srv.sftp.clipboard = Some(sftp_page::SftpClipboard {
                    path: entry.path,
                    name: entry.filename.clone(),
                    is_copy: true,
                });
                srv.sftp.status = Some(format!("Copied \"{}\" to SFTP clipboard", entry.filename));
            }
            SftpPageMsg::CutItem(entry) => {
                srv.sftp.clipboard = Some(sftp_page::SftpClipboard {
                    path: entry.path,
                    name: entry.filename.clone(),
                    is_copy: false,
                });
                srv.sftp.status = Some(format!(
                    "Cut \"{}\" — navigate & click Paste",
                    entry.filename
                ));
            }
            SftpPageMsg::PasteClipboard => {
                if let Some(clip) = srv.sftp.clipboard.take() {
                    let dst = join_remote_path(&srv.sftp.current_path, &clip.name);
                    if clip.is_copy {
                        srv.sftp.clipboard = Some(clip.clone());
                        tokio::spawn(async move {
                            let res = sess
                                .sftp_copy(&clip.path, &dst)
                                .await
                                .map(|()| format!("Copied \"{}\" to {dst}", clip.name))
                                .map_err(|e| e.to_string());
                            let _ = app_bus_sender().send(BusEvent::SftpActionDone(wid, res));
                        });
                    } else {
                        tokio::spawn(async move {
                            let res = sess
                                .sftp_rename(&clip.path, &dst)
                                .await
                                .map(|()| format!("Moved \"{}\" to {dst}", clip.name))
                                .map_err(|e| e.to_string());
                            let _ = app_bus_sender().send(BusEvent::SftpActionDone(wid, res));
                        });
                    }
                }
            }
            // Each prompt takes the keyboard as it opens.
            SftpPageMsg::OpenNewFolderPrompt => {
                srv.sftp.prompt = Some(SftpPrompt::NewFolder);
                srv.sftp.prompt_input.clear();
                return focus_input(crate::ui::focus::SFTP_PROMPT_INPUT);
            }
            SftpPageMsg::OpenNewFilePrompt => {
                srv.sftp.prompt = Some(SftpPrompt::NewFile);
                srv.sftp.prompt_input.clear();
                return focus_input(crate::ui::focus::SFTP_PROMPT_INPUT);
            }
            SftpPageMsg::OpenRenamePrompt(path, name) => {
                srv.sftp.prompt = Some(SftpPrompt::Rename { old_path: path });
                srv.sftp.prompt_input = name;
                return focus_input(crate::ui::focus::SFTP_PROMPT_INPUT);
            }
            SftpPageMsg::OpenChmodPrompt(path, perms) => {
                srv.sftp.prompt = Some(SftpPrompt::Chmod { path });
                srv.sftp.prompt_input = format!("{:03o}", perms & 0o777);
                return focus_input(crate::ui::focus::SFTP_PROMPT_INPUT);
            }
            SftpPageMsg::OpenDeletePrompt(path, name, is_dir) => {
                srv.sftp.prompt = Some(SftpPrompt::ConfirmDelete { path, name, is_dir });
                srv.sftp.prompt_input.clear();
            }
            SftpPageMsg::PromptInputChanged(v) => srv.sftp.prompt_input = v,
            SftpPageMsg::PromptCancel => {
                srv.sftp.prompt = None;
                srv.sftp.prompt_input.clear();
            }
            SftpPageMsg::PromptSubmit => self.submit_sftp_prompt(wid, sess),
            SftpPageMsg::EditorAction(action) => {
                if let Some(ed) = &mut srv.sftp.editor {
                    let is_edit = matches!(action, text_editor::Action::Edit(_));
                    // While a save is running the text is frozen: otherwise the
                    // save would clear "unsaved" for text it never wrote.
                    if !(is_edit && ed.saving) {
                        ed.content.perform(action);
                        if is_edit {
                            ed.dirty = true;
                        }
                    }
                }
            }
            SftpPageMsg::EditorSave => {
                if let Some(ed) = srv.sftp.editor.as_mut().filter(|e| !e.saving) {
                    ed.saving = true;
                    let path = ed.path.clone();
                    let text_body = ed.content.text();
                    tokio::spawn(async move {
                        let res = sess
                            .sftp_write_text(&path, &text_body)
                            .await
                            .map_err(|e| e.to_string());
                        let _ = app_bus_sender().send(BusEvent::SftpFileSaved(wid, path, res));
                    });
                }
            }
            SftpPageMsg::EditorClose => match srv.editor_guard() {
                EditorGuard::Proceed => {
                    srv.sftp.editor = None;
                    srv.sftp.status = None;
                }
                EditorGuard::Busy => {
                    srv.sftp.status = Some("Saving... the file closes when it is saved.".into());
                    srv.editor_after_save = Some(EditorFollowUp::CloseEditor);
                }
                EditorGuard::Ask => {
                    let path = srv
                        .sftp
                        .editor
                        .as_ref()
                        .map(|e| e.path.clone())
                        .unwrap_or_default();
                    srv.confirm = Some(WindowConfirm::UnsavedEditor {
                        path,
                        then: EditorFollowUp::CloseEditor,
                    });
                }
            },
            SftpPageMsg::DismissTransfer => {
                srv.sftp.transfer = None;
            }
        }
        Task::none()
    }

    /// OK in a new-folder, new-file, rename, permissions or delete prompt.
    fn submit_sftp_prompt(&mut self, wid: window::Id, sess: SshSession) {
        let Some(srv) = self.server_windows.get_mut(&wid) else {
            return;
        };
        let Some(prompt) = srv.sftp.prompt.take() else {
            return;
        };
        let val = srv.sftp.prompt_input.trim().to_string();
        let dir = srv.sftp.current_path.clone();
        srv.sftp.prompt_input.clear();
        match prompt {
            SftpPrompt::NewFolder => {
                if !val.is_empty() {
                    let target = join_remote_path(&dir, &val);
                    tokio::spawn(async move {
                        let res = sess
                            .sftp_mkdir(&target)
                            .await
                            .map(|()| format!("Created folder {val}"))
                            .map_err(|e| e.to_string());
                        let _ = app_bus_sender().send(BusEvent::SftpActionDone(wid, res));
                    });
                }
            }
            SftpPrompt::NewFile => {
                if !val.is_empty() {
                    let target = join_remote_path(&dir, &val);
                    tokio::spawn(async move {
                        let res = sess
                            .sftp_create_empty_file(&target)
                            .await
                            .map(|()| format!("Created file {val}"))
                            .map_err(|e| e.to_string());
                        let _ = app_bus_sender().send(BusEvent::SftpActionDone(wid, res));
                    });
                }
            }
            SftpPrompt::Rename { old_path } => {
                if !val.is_empty() {
                    let new_path = join_remote_path(&remote_parent(&old_path), &val);
                    tokio::spawn(async move {
                        let res = sess
                            .sftp_rename(&old_path, &new_path)
                            .await
                            .map(|()| format!("Renamed to {val}"))
                            .map_err(|e| e.to_string());
                        let _ = app_bus_sender().send(BusEvent::SftpActionDone(wid, res));
                    });
                }
            }
            SftpPrompt::Chmod { path } => {
                if let Ok(mode) = u32::from_str_radix(&val, 8) {
                    tokio::spawn(async move {
                        let res = sess
                            .sftp_chmod(&path, mode)
                            .await
                            .map(|()| format!("Updated permissions on {path} to {mode:o}"))
                            .map_err(|e| e.to_string());
                        let _ = app_bus_sender().send(BusEvent::SftpActionDone(wid, res));
                    });
                } else {
                    srv.sftp.error = Some(format!(
                        "Invalid octal mode \"{val}\" (use e.g. 755 or 644)"
                    ));
                }
            }
            SftpPrompt::ConfirmDelete { path, name, is_dir } => {
                tokio::spawn(async move {
                    let res = sess
                        .sftp_delete(&path, is_dir)
                        .await
                        .map(|()| format!("Deleted {name}"))
                        .map_err(|e| e.to_string());
                    let _ = app_bus_sender().send(BusEvent::SftpActionDone(wid, res));
                });
            }
        }
    }

    pub(super) fn on_sftp_file_saved(
        &mut self,
        wid: window::Id,
        path: String,
        res: Result<(), String>,
    ) -> Task<Message> {
        let mut follow_up = None;
        if let Some(srv) = self.server_windows.get_mut(&wid) {
            // Edits are held back while a save runs (see EditorAction), so
            // the text on screen is the text that was written.
            let same_file = srv.sftp.editor.as_ref().is_some_and(|e| e.path == path);
            if let Some(ed) = srv.sftp.editor.as_mut().filter(|_| same_file) {
                ed.saving = false;
                if res.is_ok() {
                    ed.dirty = false;
                }
            }
            let after = srv.editor_after_save.take();
            match res {
                Ok(()) => {
                    srv.sftp.error = None;
                    srv.sftp.status = Some(format!("Saved {path}"));
                    if srv.disconnected.is_none() {
                        spawn_sftp_readdir(wid, srv.session.clone(), srv.sftp.current_path.clone());
                    }
                    // Only when nothing unsaved is left.
                    if srv.editor_guard() == EditorGuard::Proceed {
                        follow_up = after;
                    }
                }
                // The save failed: the editor and its text stay, and
                // whatever was waiting for the save (close, quit) is dropped.
                Err(e) => {
                    srv.sftp.error = Some(format!("{path} was not saved: {e}"));
                }
            }
        }
        match follow_up {
            Some(then) => self.run_editor_follow_up(wid, then),
            None => Task::none(),
        }
    }

    pub(super) fn on_sftp_transfer_finished(
        &mut self,
        wid: window::Id,
        tid: String,
        res: Result<String, String>,
    ) {
        self.transfer_cancels.remove(&tid);
        // Cancelled is what the user did to this transfer (its queue entry
        // was marked when they pressed Cancel), not a word in an error text:
        // a file called "cancelled.txt" that fails is a failure.
        let user_cancelled = self.server_windows.get(&wid).is_some_and(|s| {
            s.sftp
                .transfer_queue
                .iter()
                .any(|q| q.id == tid && q.status == crate::ui::sftp_page::TransferStatus::Cancelled)
        });
        match &res {
            Ok(msg) => self.logger.push(LogLevel::Success, "SFTP", msg.clone()),
            Err(e) if user_cancelled => self.logger.push(
                LogLevel::Warning,
                "SFTP",
                format!("Transfer cancelled: {e}"),
            ),
            Err(e) => self.logger.push(LogLevel::Error, "SFTP", e.clone()),
        }
        let mut refresh_peer = None;
        let mut refresh_local = None;
        if let Some(srv) = self.server_windows.get_mut(&wid) {
            srv.sftp.transfer = None;
            if let Some(q) = srv.sftp.transfer_queue.iter_mut().find(|q| q.id == tid) {
                match &res {
                    Ok(_) => {
                        q.transferred = q.total;
                        q.status = crate::ui::sftp_page::TransferStatus::Done;
                    }
                    Err(_) if user_cancelled => {}
                    Err(e) => {
                        q.status = crate::ui::sftp_page::TransferStatus::Failed(e.clone());
                    }
                }
            }
            match res {
                Ok(msg) => {
                    srv.sftp.error = None;
                    srv.sftp.status = Some(msg);
                    spawn_sftp_readdir(wid, srv.session.clone(), srv.sftp.current_path.clone());
                    if srv.sftp.dual_pane == crate::ui::sftp_page::DualPaneMode::LocalFs {
                        refresh_local = Some(srv.sftp.local_path.clone());
                    } else if let crate::ui::sftp_page::DualPaneMode::RemoteServer(pwid) =
                        srv.sftp.dual_pane
                    {
                        refresh_peer = Some((pwid, srv.sftp.remote_peer_path.clone()));
                    }
                }
                Err(_) if user_cancelled => {}
                Err(e) => srv.sftp.error = Some(e),
            }
        }
        if let Some(path) = refresh_local {
            self.start_local_listing(wid, path);
        }
        if let Some((pwid, peer_path)) = refresh_peer {
            if let Some(psess) = self.server_windows.get(&pwid).map(|s| s.session.clone()) {
                spawn_sftp_readdir_peer(wid, psess, peer_path);
            }
        }
    }

    pub(super) fn on_file_hovered(&mut self, wid: window::Id) -> Task<Message> {
        if let Some(srv) = self.server_windows.get_mut(&wid) {
            if srv.active_tab == ServerTab::Sftp && srv.sftp.opened && srv.sftp.editor.is_none() {
                srv.sftp.drag_hover = true;
            }
        }
        Task::none()
    }

    pub(super) fn on_files_hovered_left(&mut self, wid: window::Id) -> Task<Message> {
        if let Some(srv) = self.server_windows.get_mut(&wid) {
            srv.sftp.drag_hover = false;
        }
        Task::none()
    }

    pub(super) fn on_file_dropped(&mut self, wid: window::Id, path: PathBuf) -> Task<Message> {
        let target_dir = self.server_windows.get_mut(&wid).and_then(|srv| {
            srv.sftp.drag_hover = false;
            (srv.active_tab == ServerTab::Sftp
                && srv.sftp.opened
                && srv.sftp.editor.is_none()
                && srv.disconnected.is_none())
            .then(|| srv.sftp.current_path.clone())
        });
        if let Some(dir) = target_dir {
            // A dropped folder is not uploaded; the user is told so
            // instead of the drop doing nothing.
            let (files, skipped) = sftp_page::split_dropped(vec![path]);
            if let Some(msg) = sftp_page::skipped_drop_message(&skipped) {
                self.logger.push(LogLevel::Warning, "SFTP", msg.clone());
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    srv.sftp.status = None;
                    srv.sftp.error = Some(msg);
                }
            }
            if !files.is_empty() {
                self.enqueue_upload_files(wid, dir, files);
            }
        }
        Task::none()
    }

    pub(super) fn on_upload_picked(
        &mut self,
        wid: window::Id,
        paths: Vec<PathBuf>,
    ) -> Task<Message> {
        if !paths.is_empty() {
            if let Some(dir) = self
                .server_windows
                .get(&wid)
                .map(|s| s.sftp.current_path.clone())
            {
                self.enqueue_upload_files(wid, dir, paths);
            }
        }
        Task::none()
    }

    pub(super) fn on_download_save_picked(
        &mut self,
        wid: window::Id,
        remote_path: String,
        save_opt: Option<PathBuf>,
    ) -> Task<Message> {
        if let Some(local_path) = save_opt {
            self.enqueue_download_file(wid, remote_path, local_path);
        }
        Task::none()
    }

    /// Lists a local folder for the dual-pane view on a worker thread: a slow
    /// disk or a network share must not freeze every window.
    pub(crate) fn start_local_listing(&mut self, wid: window::Id, path: String) {
        if let Some(srv) = self.server_windows.get_mut(&wid) {
            srv.sftp.local_loading = true;
            srv.sftp.local_error = None;
        }
        tokio::spawn(async move {
            let res = tokio::task::spawn_blocking(move || sftp_page::list_local_dir(&path))
                .await
                .unwrap_or_else(|e| Err(format!("Listing failed: {e}")));
            let _ = app_bus_sender().send(BusEvent::LocalDirListed(wid, res));
        });
    }

    /// Starts a "-> Local" download of a remote file into the folder shown in
    /// the local pane. The file name comes from the server and is not trusted.
    pub(crate) fn download_to_local_pane(
        &mut self,
        wid: window::Id,
        remote_path: String,
        server_name: String,
    ) {
        let Some(srv) = self.server_windows.get_mut(&wid) else {
            return;
        };
        let Some(local_path) = safe_local_target(&srv.sftp.local_path, &server_name) else {
            srv.sftp.error = Some(
                "Open a folder in the local pane first: a file cannot be saved to the drive list."
                    .to_string(),
            );
            return;
        };
        let shown = local_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if shown != server_name {
            srv.sftp.status = Some(format!(
                "The server's file name is not valid here; saving as \"{shown}\"."
            ));
        }
        tokio::spawn(async move {
            let probe = local_path.clone();
            let exists = tokio::task::spawn_blocking(move || probe.exists())
                .await
                .unwrap_or(true);
            let _ = app_bus_sender().send(BusEvent::DownloadTargetChecked {
                window_id: wid,
                remote_path,
                local_path,
                exists,
            });
        });
    }
}

pub(crate) fn remote_parent(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() || trimmed == "/" {
        return "/".to_string();
    }
    match trimmed.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(pos) => trimmed[..pos].to_string(),
    }
}

pub(crate) fn spawn_sftp_readdir(wid: window::Id, sess: SshSession, path: String) {
    tokio::spawn(async move {
        let res = sess.sftp_readdir(&path).await.map_err(|e| e.to_string());
        let _ = app_bus_sender().send(BusEvent::SftpListed(wid, path, res));
    });
}

pub(crate) fn spawn_sftp_readdir_peer(wid: window::Id, sess: SshSession, path: String) {
    tokio::spawn(async move {
        let res = sess.sftp_readdir(&path).await.map_err(|e| e.to_string());
        let _ = app_bus_sender().send(BusEvent::SftpPeerListed(wid, path, res));
    });
}

/// Characters Windows does not allow in a file name. `/` is refused everywhere.
const WINDOWS_FORBIDDEN: &[char] = &['<', '>', ':', '"', '/', '\\', '|', '?', '*'];

/// Turns a name supplied by a server into a plain file name that is safe to
/// create in a local folder: no path separators, no parent or current-directory
/// names, no drive prefix or alternate data stream, no reserved device name, no
/// control characters. `windows_rules` applies the stricter Windows set.
pub(crate) fn sanitize_file_name_for(raw: &str, windows_rules: bool) -> String {
    // Both separators are cut on every platform: a file named `a\b` by a Unix
    // server must not turn into a path if the folder is later opened on Windows.
    let last = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let mut name: String = last
        .chars()
        .map(|c| {
            if c.is_control() || (windows_rules && WINDOWS_FORBIDDEN.contains(&c)) {
                '_'
            } else {
                c
            }
        })
        .collect();
    if windows_rules {
        // Windows drops trailing dots and spaces, which would change the name.
        name = name.trim_end_matches(['.', ' ']).to_string();
    }
    let name = name.trim().to_string();
    if name.is_empty() || name == "." || name == ".." {
        return "download".to_string();
    }
    if windows_rules {
        let stem = name.split('.').next().unwrap_or("").to_ascii_uppercase();
        let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (stem.len() == 4
                && (stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.as_bytes()[3].is_ascii_digit()
                && stem.as_bytes()[3] != b'0');
        if reserved {
            return format!("_{name}");
        }
    }
    name
}

pub(crate) fn sanitize_file_name(raw: &str) -> String {
    sanitize_file_name_for(raw, cfg!(windows))
}

/// The file a download of `server_name` goes to inside `dir`. `None` when the
/// folder is not a real directory path or the result would not be directly
/// inside it.
pub(crate) fn safe_local_target(dir: &str, server_name: &str) -> Option<PathBuf> {
    if dir.trim().is_empty() {
        return None;
    }
    let dir_path = PathBuf::from(dir);
    if !dir_path.is_absolute() {
        return None;
    }
    let target = dir_path.join(sanitize_file_name(server_name));
    (target.parent() == Some(dir_path.as_path())).then_some(target)
}

/// `report.txt` -> `report (1).txt`, `report (2).txt`, ... : the first that is free.
pub(crate) fn unique_sibling_path(path: &Path, exists: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    let parent = path.parent()?;
    let stem = path.file_stem()?.to_string_lossy().into_owned();
    let ext = path.extension().map(|e| e.to_string_lossy().into_owned());
    (1..1000u32)
        .map(|n| {
            let name = match &ext {
                Some(ext) => format!("{stem} ({n}).{ext}"),
                None => format!("{stem} ({n})"),
            };
            parent.join(name)
        })
        .find(|candidate| !exists(candidate))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_file_names_become_plain_local_names() {
        for windows in [false, true] {
            assert_eq!(sanitize_file_name_for("report.txt", windows), "report.txt");
            // Path separators of either kind never survive.
            assert_eq!(
                sanitize_file_name_for("../../etc/passwd", windows),
                "passwd"
            );
            assert_eq!(
                sanitize_file_name_for("..\\..\\Windows\\evil.dll", windows),
                "evil.dll"
            );
            assert_eq!(sanitize_file_name_for("/abs/olute", windows), "olute");
            // Names that are only a directory reference get a neutral name.
            assert_eq!(sanitize_file_name_for("..", windows), "download");
            assert_eq!(sanitize_file_name_for(".", windows), "download");
            assert_eq!(sanitize_file_name_for("", windows), "download");
            assert_eq!(sanitize_file_name_for("dir/", windows), "download");
            assert_eq!(sanitize_file_name_for("a\nb\u{0}c", windows), "a_b_c");
        }
    }

    #[test]
    fn windows_rules_remove_drive_prefixes_streams_and_device_names() {
        assert_eq!(sanitize_file_name_for("C:evil.txt", true), "C_evil.txt");
        assert_eq!(
            sanitize_file_name_for("file.txt:stream", true),
            "file.txt_stream"
        );
        assert_eq!(
            sanitize_file_name_for("a<b>c|d?e*f\"g", true),
            "a_b_c_d_e_f_g"
        );
        assert_eq!(sanitize_file_name_for("CON", true), "_CON");
        assert_eq!(sanitize_file_name_for("nul.txt", true), "_nul.txt");
        assert_eq!(sanitize_file_name_for("COM1.log", true), "_COM1.log");
        assert_eq!(sanitize_file_name_for("lpt9", true), "_lpt9");
        // Not reserved: no such device.
        assert_eq!(sanitize_file_name_for("COM0", true), "COM0");
        assert_eq!(sanitize_file_name_for("console.txt", true), "console.txt");
        assert_eq!(sanitize_file_name_for("name. . ", true), "name");
        assert_eq!(sanitize_file_name_for("...", true), "download");
        // Unix keeps what is legal there.
        assert_eq!(sanitize_file_name_for("a:b", false), "a:b");
        assert_eq!(sanitize_file_name_for("CON", false), "CON");
    }

    #[test]
    fn download_target_stays_inside_the_local_folder() {
        let dir = std::env::temp_dir();
        let dir_s = dir.to_string_lossy().into_owned();
        for hostile in ["../../x.txt", "..\\..\\x.txt", "/etc/x.txt", "sub/x.txt"] {
            let t = safe_local_target(&dir_s, hostile).expect("a target inside the folder");
            assert_eq!(t.parent(), Some(dir.as_path()), "{hostile}");
            assert_eq!(t.file_name().and_then(|n| n.to_str()), Some("x.txt"));
        }
        // The drive list ("") and relative folders are not places to save to.
        assert_eq!(safe_local_target("", "x.txt"), None);
        assert_eq!(safe_local_target("   ", "x.txt"), None);
        assert_eq!(safe_local_target("relative/dir", "x.txt"), None);
    }

    #[test]
    fn keep_both_picks_the_first_free_numbered_name() {
        let base = Path::new("/tmp/dl/report.txt");
        let taken = [
            PathBuf::from("/tmp/dl/report (1).txt"),
            PathBuf::from("/tmp/dl/report (2).txt"),
        ];
        let got = unique_sibling_path(base, |p| taken.iter().any(|t| t == p));
        assert_eq!(got, Some(PathBuf::from("/tmp/dl/report (3).txt")));
        let no_ext = unique_sibling_path(Path::new("/tmp/dl/Makefile"), |_| false);
        assert_eq!(no_ext, Some(PathBuf::from("/tmp/dl/Makefile (1)")));
        // Everything taken: give up instead of looping forever.
        assert_eq!(unique_sibling_path(base, |_| true), None);
    }

    #[test]
    fn remote_parent_handles_root_and_trailing_slashes() {
        assert_eq!(remote_parent("/"), "/");
        assert_eq!(remote_parent(""), "/");
        assert_eq!(remote_parent("/etc"), "/");
        assert_eq!(remote_parent("/etc/"), "/");
        assert_eq!(remote_parent("/var/log/nginx"), "/var/log");
        assert_eq!(remote_parent("/var/log/nginx/"), "/var/log");
        assert_eq!(remote_parent("relative"), "/");
    }
}
