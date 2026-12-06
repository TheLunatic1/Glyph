//! A server window's SFTP side (the transfer queue, the local or second-server
//! pane, copies between servers) and its tunnels (the tunnel form and saved
//! tunnel profiles), plus what starts automatically when the window connects.

use crate::app::{
    app_bus_sender, display_server_name, spawn_sftp_readdir_peer, BusEvent, GlyphApp, MAIN_TAB_ID,
};
use crate::ui::sftp_page::{
    local_parent_path, DualPaneMode, QueuedTransfer, SftpPageMsg, TransferStatus,
};
use crate::ui::tunnels_page::{TunnelsPageMsg, UiTunnelDirection};
use glyph_core::models::{SavedTunnelRule, TunnelDirection};
use glyph_core::sftp::{join_remote_path, sftp_transfer_between_sessions, TransferKind};
use glyph_core::ssh::SshSession;
use glyph_terminal::SessionRecorder;
use iced::window;
use std::path::PathBuf;
use std::time::Instant;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

impl GlyphApp {
    /// Starts what the server's settings ask for once its window is
    /// connected: a recording of the main terminal tab when auto-logging is
    /// on, and every saved tunnel marked auto-start.
    pub(crate) fn start_auto_recording_and_tunnels(&mut self, wid: window::Id) {
        let Some(srv) = self.server_windows.get_mut(&wid) else {
            return;
        };
        if srv.server.auto_log && !srv.terminal.recorders.contains_key(MAIN_TAB_ID) {
            let label = display_server_name(&srv.server);
            // Record the pane's real size; later changes are added as resize events.
            let (cols, rows) = srv
                .terminal
                .tabs
                .iter()
                .find(|t| t.id == MAIN_TAB_ID)
                .map(|t| (t.emulator.cols() as u32, t.emulator.rows() as u32))
                .unwrap_or((100, 30));
            if let Ok(rec) = SessionRecorder::start(&label, cols, rows) {
                srv.terminal.notice =
                    Some(format!("Auto-recording .cast -> {}", rec.path().display()));
                srv.terminal.recorders.insert(MAIN_TAB_ID.to_string(), rec);
            }
        }

        let auto_rules: Vec<SavedTunnelRule> = srv
            .server
            .saved_tunnels
            .iter()
            .filter(|r| r.auto_start)
            .cloned()
            .collect();
        if !auto_rules.is_empty() {
            let sess = srv.session.clone();
            tokio::spawn(async move {
                let mut failures = Vec::new();
                for rule in auto_rules {
                    let label = saved_rule_label(&rule);
                    if let Err(e) = start_saved_rule(&sess, rule).await {
                        failures.push(format!("{label}: {e}"));
                    }
                }
                let list = sess.list_tunnels().await;
                // A tunnel the user relies on that did not start is said out loud.
                let event = if failures.is_empty() {
                    BusEvent::TunnelsListed(wid, list)
                } else {
                    let _ = app_bus_sender().send(BusEvent::TunnelsListed(wid, list));
                    BusEvent::TunnelOpDone(
                        wid,
                        Err(format!(
                            "Auto-start tunnel(s) did not start: {}",
                            failures.join("; ")
                        )),
                    )
                };
                let _ = app_bus_sender().send(event);
            });
        }
    }

    pub(crate) fn enqueue_upload_files(
        &mut self,
        wid: window::Id,
        remote_dir: String,
        paths: Vec<PathBuf>,
    ) {
        let Some(srv) = self.server_windows.get_mut(&wid) else {
            return;
        };
        let sess = srv.session.clone();
        let slots = srv.sftp.transfer_slots.clone();
        srv.sftp.show_queue = true;

        for p in paths {
            let tid = Uuid::new_v4().to_string();
            let cancel = CancellationToken::new();
            let name = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
                .to_string();
            let remote_path = join_remote_path(&remote_dir, &name);

            // The size arrives with the first progress report; asking the disk
            // for it here would block the UI on a slow or network drive.
            srv.sftp.transfer_queue.push(QueuedTransfer {
                id: tid.clone(),
                kind: TransferKind::Upload,
                filename: name.clone(),
                subtitle: format!("-> {remote_path}"),
                transferred: 0,
                total: 1,
                status: TransferStatus::Pending,
            });
            self.transfer_cancels.insert(tid.clone(), cancel.clone());

            let sess_c = sess.clone();
            let slots = slots.clone();
            tokio::spawn(async move {
                let bus = app_bus_sender();
                let Some(_slot) = wait_for_transfer_slot(wid, &tid, slots, &cancel).await else {
                    return;
                };
                let (ptx, prx) = mpsc::unbounded_channel();
                forward_progress(wid, prx);
                let res = sess_c
                    .sftp_upload_file_with_cancel(
                        &p,
                        &remote_path,
                        tid.clone(),
                        Some(ptx),
                        Some(cancel),
                    )
                    .await
                    .map(|n| format!("Uploaded {name} ({n} bytes)"))
                    .map_err(|e| e.to_string());
                let _ = bus.send(BusEvent::SftpTransferFinished(wid, tid, res));
            });
        }
    }

    pub(crate) fn enqueue_download_file(
        &mut self,
        wid: window::Id,
        remote_path: String,
        local_path: PathBuf,
    ) {
        let Some(srv) = self.server_windows.get_mut(&wid) else {
            return;
        };
        let sess = srv.session.clone();
        let slots = srv.sftp.transfer_slots.clone();
        srv.sftp.show_queue = true;
        let tid = Uuid::new_v4().to_string();
        let cancel = CancellationToken::new();
        let name = PathBuf::from(&remote_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("download")
            .to_string();
        let total = srv
            .sftp
            .entries
            .iter()
            .find(|e| e.path == remote_path)
            .map(|e| e.size)
            .unwrap_or(0);

        srv.sftp.transfer_queue.push(QueuedTransfer {
            id: tid.clone(),
            kind: TransferKind::Download,
            filename: name.clone(),
            subtitle: format!("-> {}", local_path.display()),
            transferred: 0,
            total: total.max(1),
            status: TransferStatus::Pending,
        });
        self.transfer_cancels.insert(tid.clone(), cancel.clone());

        tokio::spawn(async move {
            let bus = app_bus_sender();
            let Some(_slot) = wait_for_transfer_slot(wid, &tid, slots, &cancel).await else {
                return;
            };
            let (ptx, prx) = mpsc::unbounded_channel();
            forward_progress(wid, prx);
            let res = sess
                .sftp_download_file_with_cancel(
                    &remote_path,
                    &local_path,
                    tid.clone(),
                    Some(ptx),
                    Some(cancel),
                )
                .await
                .map(|n| format!("Downloaded {name} ({n} bytes)"))
                .map_err(|e| e.to_string());
            let _ = bus.send(BusEvent::SftpTransferFinished(wid, tid, res));
        });
    }

    pub(crate) fn enqueue_remote_copy(
        &mut self,
        owner_wid: window::Id,
        src_sess: SshSession,
        src_path: String,
        dst_sess: SshSession,
        dst_path: String,
        filename: String,
    ) {
        let Some(srv) = self.server_windows.get_mut(&owner_wid) else {
            return;
        };
        srv.sftp.show_queue = true;
        let slots = srv.sftp.transfer_slots.clone();
        let tid = Uuid::new_v4().to_string();
        let cancel = CancellationToken::new();
        srv.sftp.transfer_queue.push(QueuedTransfer {
            id: tid.clone(),
            kind: TransferKind::RemoteCopy,
            filename: filename.clone(),
            subtitle: format!("-> {dst_path}"),
            transferred: 0,
            total: 1,
            status: TransferStatus::Pending,
        });
        self.transfer_cancels.insert(tid.clone(), cancel.clone());

        tokio::spawn(async move {
            let bus = app_bus_sender();
            let Some(_slot) = wait_for_transfer_slot(owner_wid, &tid, slots, &cancel).await else {
                return;
            };
            let (ptx, prx) = mpsc::unbounded_channel();
            forward_progress(owner_wid, prx);
            let res = sftp_transfer_between_sessions(
                &src_sess,
                &src_path,
                &dst_sess,
                &dst_path,
                tid.clone(),
                Some(ptx),
                Some(cancel),
            )
            .await
            .map(|n| format!("Copied {filename} ({n} bytes) between servers"))
            .map_err(|e| e.to_string());
            let _ = bus.send(BusEvent::SftpTransferFinished(owner_wid, tid, res));
        });
    }

    /// SFTP page messages for the second pane (local folder or another
    /// server) and the transfer queue. Returns false for the messages
    /// `handle_sftp_msg` handles itself.
    pub(crate) fn handle_sftp_dual_pane_and_queue_msg(
        &mut self,
        wid: window::Id,
        msg: SftpPageMsg,
    ) -> bool {
        // An action on the other server's pane after that window was closed is
        // answered with a message instead of doing nothing.
        if matches!(
            msg,
            SftpPageMsg::PeerGoUp
                | SftpPageMsg::PeerNavigate(_)
                | SftpPageMsg::PeerRefresh
                | SftpPageMsg::CopyLeftToPeer(..)
                | SftpPageMsg::CopyPeerToLeft(..)
        ) {
            let peer = match self.server_windows.get(&wid).map(|s| s.sftp.dual_pane) {
                Some(DualPaneMode::RemoteServer(peer)) => Some(peer),
                _ => None,
            };
            if let Some(peer) = peer.filter(|p| !self.server_windows.contains_key(p)) {
                let mut list = None;
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    srv.sftp.peer_closed(peer);
                    list = Some(srv.sftp.local_path.clone());
                }
                if let Some(path) = list {
                    self.start_local_listing(wid, path);
                }
                return true;
            }
        }
        match msg {
            SftpPageMsg::ToggleDualPane => {
                let mut list = None;
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    if srv.sftp.dual_pane == DualPaneMode::Off {
                        srv.sftp.dual_pane = DualPaneMode::LocalFs;
                        list = Some(srv.sftp.local_path.clone());
                    } else {
                        srv.sftp.dual_pane = DualPaneMode::Off;
                    }
                }
                if let Some(path) = list {
                    self.start_local_listing(wid, path);
                }
                true
            }
            SftpPageMsg::SelectRightPane(opt) => {
                match opt.window_id {
                    None => {
                        let mut list = None;
                        if let Some(srv) = self.server_windows.get_mut(&wid) {
                            srv.sftp.dual_pane = DualPaneMode::LocalFs;
                            list = Some(srv.sftp.local_path.clone());
                        }
                        if let Some(path) = list {
                            self.start_local_listing(wid, path);
                        }
                    }
                    Some(peer_wid) => {
                        let peer_sess = self
                            .server_windows
                            .get(&peer_wid)
                            .map(|s| s.session.clone());
                        match (self.server_windows.get_mut(&wid), peer_sess) {
                            (Some(srv), Some(psess)) => {
                                srv.sftp.dual_pane = DualPaneMode::RemoteServer(peer_wid);
                                srv.sftp.remote_peer_loading = true;
                                spawn_sftp_readdir_peer(
                                    wid,
                                    psess,
                                    srv.sftp.remote_peer_path.clone(),
                                );
                            }
                            (Some(srv), None) => {
                                srv.sftp.error =
                                    Some("That server's window is no longer open.".to_string());
                            }
                            _ => {}
                        }
                    }
                }
                true
            }
            SftpPageMsg::LocalGoUp => {
                if let Some(target) = self
                    .server_windows
                    .get(&wid)
                    .map(|s| local_parent_path(&s.sftp.local_path))
                {
                    self.start_local_listing(wid, target);
                }
                true
            }
            SftpPageMsg::LocalNavigate(path) => {
                self.start_local_listing(wid, path);
                true
            }
            SftpPageMsg::LocalRefresh => {
                if let Some(cur) = self
                    .server_windows
                    .get(&wid)
                    .map(|s| s.sftp.local_path.clone())
                {
                    self.start_local_listing(wid, cur);
                }
                true
            }
            SftpPageMsg::LocalUploadFile(path) => {
                if let Some(rdir) = self
                    .server_windows
                    .get(&wid)
                    .map(|s| s.sftp.current_path.clone())
                {
                    self.enqueue_upload_files(wid, rdir, vec![path]);
                }
                true
            }
            SftpPageMsg::DownloadToLocalPane(remote_path, name) => {
                // `name` is whatever the server called the file. It is reduced to a
                // plain file name, checked to land inside the local folder, and an
                // existing file is only replaced after the user said so.
                self.download_to_local_pane(wid, remote_path, name);
                true
            }
            SftpPageMsg::PeerGoUp => {
                if let Some(DualPaneMode::RemoteServer(peer_wid)) =
                    self.server_windows.get(&wid).map(|s| s.sftp.dual_pane)
                {
                    let peer_sess = self
                        .server_windows
                        .get(&peer_wid)
                        .map(|s| s.session.clone());
                    if let (Some(srv), Some(ps)) = (self.server_windows.get_mut(&wid), peer_sess) {
                        let parent = crate::app::remote_parent(&srv.sftp.remote_peer_path);
                        srv.sftp.remote_peer_loading = true;
                        spawn_sftp_readdir_peer(wid, ps, parent);
                    }
                }
                true
            }
            SftpPageMsg::PeerNavigate(path) => {
                if let Some(DualPaneMode::RemoteServer(peer_wid)) =
                    self.server_windows.get(&wid).map(|s| s.sftp.dual_pane)
                {
                    let peer_sess = self
                        .server_windows
                        .get(&peer_wid)
                        .map(|s| s.session.clone());
                    if let (Some(srv), Some(ps)) = (self.server_windows.get_mut(&wid), peer_sess) {
                        srv.sftp.remote_peer_loading = true;
                        spawn_sftp_readdir_peer(wid, ps, path);
                    }
                }
                true
            }
            SftpPageMsg::PeerRefresh => {
                if let Some(DualPaneMode::RemoteServer(peer_wid)) =
                    self.server_windows.get(&wid).map(|s| s.sftp.dual_pane)
                {
                    let peer_sess = self
                        .server_windows
                        .get(&peer_wid)
                        .map(|s| s.session.clone());
                    if let (Some(srv), Some(ps)) = (self.server_windows.get_mut(&wid), peer_sess) {
                        srv.sftp.remote_peer_loading = true;
                        spawn_sftp_readdir_peer(wid, ps, srv.sftp.remote_peer_path.clone());
                    }
                }
                true
            }
            SftpPageMsg::CopyLeftToPeer(src_path, name) => {
                let info = self
                    .server_windows
                    .get(&wid)
                    .and_then(|s| match s.sftp.dual_pane {
                        DualPaneMode::RemoteServer(pwid) => Some((
                            s.session.clone(),
                            pwid,
                            join_remote_path(&s.sftp.remote_peer_path, &name),
                        )),
                        _ => None,
                    });
                if let Some((src_sess, peer_wid, dst_path)) = info {
                    if let Some(dst_sess) = self
                        .server_windows
                        .get(&peer_wid)
                        .map(|s| s.session.clone())
                    {
                        self.enqueue_remote_copy(wid, src_sess, src_path, dst_sess, dst_path, name);
                    }
                }
                true
            }
            SftpPageMsg::CopyPeerToLeft(src_path, name) => {
                let info = self
                    .server_windows
                    .get(&wid)
                    .and_then(|s| match s.sftp.dual_pane {
                        DualPaneMode::RemoteServer(pwid) => Some((
                            pwid,
                            s.session.clone(),
                            join_remote_path(&s.sftp.current_path, &name),
                        )),
                        _ => None,
                    });
                if let Some((peer_wid, dst_sess, dst_path)) = info {
                    if let Some(src_sess) = self
                        .server_windows
                        .get(&peer_wid)
                        .map(|s| s.session.clone())
                    {
                        self.enqueue_remote_copy(wid, src_sess, src_path, dst_sess, dst_path, name);
                    }
                }
                true
            }
            SftpPageMsg::ToggleQueueDrawer => {
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    srv.sftp.show_queue = !srv.sftp.show_queue;
                }
                true
            }
            SftpPageMsg::CancelTransfer(tid) => {
                if let Some(tok) = self.transfer_cancels.remove(&tid) {
                    tok.cancel();
                }
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    if let Some(item) = srv.sftp.transfer_queue.iter_mut().find(|q| q.id == tid) {
                        item.status = TransferStatus::Cancelled;
                    }
                }
                true
            }
            SftpPageMsg::ClearCompletedTransfers => {
                if let Some(srv) = self.server_windows.get_mut(&wid) {
                    srv.sftp.transfer_queue.retain(|q| q.status.is_open());
                }
                true
            }
            _ => false,
        }
    }

    /// Stores a tunnel profile; a failure is shown on the tunnels page instead of
    /// letting the profile silently not exist at the next connect.
    fn save_tunnel_profile(&mut self, wid: window::Id, sid: &str, rule: SavedTunnelRule) {
        let res = self.vault_write("save the tunnel profile", |v| v.add_saved_tunnel(sid, rule));
        let updated = self.with_vault(|v| v.get_server(sid));
        self.refresh_vault_cache();
        if let Some(srv_mut) = self.server_windows.get_mut(&wid) {
            if let Some(s) = updated {
                srv_mut.server = s;
            }
            match res {
                Ok(_) => srv_mut.tunnels.profile_name.clear(),
                Err(e) => srv_mut.tunnels.error = Some(e),
            }
        }
    }

    /// Tunnels page messages for the new-tunnel form and saved tunnel
    /// profiles. Returns false for the messages `handle_tunnels_msg` handles
    /// itself.
    pub(crate) fn handle_tunnel_form_and_profiles_msg(
        &mut self,
        wid: window::Id,
        msg: TunnelsPageMsg,
    ) -> bool {
        let Some(srv) = self.server_windows.get_mut(&wid) else {
            return false;
        };
        let sess = srv.session.clone();
        let sid = srv.server.id.clone();

        match msg {
            TunnelsPageMsg::ToggleSaveProfile(v) => {
                srv.tunnels.save_as_profile = v;
                true
            }
            TunnelsPageMsg::ProfileNameChanged(v) => {
                srv.tunnels.profile_name = v;
                true
            }
            TunnelsPageMsg::ToggleProfileAutoStart(v) => {
                srv.tunnels.profile_auto_start = v;
                true
            }
            TunnelsPageMsg::BindAddressChanged(v) => {
                srv.tunnels.bind_address = v;
                srv.tunnels.error = None;
                true
            }
            TunnelsPageMsg::StartSavedProfile(rule_id) => {
                if let Some(rule) = srv
                    .server
                    .saved_tunnels
                    .iter()
                    .find(|r| r.id == rule_id)
                    .cloned()
                {
                    srv.tunnels.busy = true;
                    srv.tunnels.error = None;
                    tokio::spawn(async move {
                        let res = match start_saved_rule(&sess, rule).await {
                            Ok(()) => Ok(sess.list_tunnels().await),
                            Err(e) => Err(e),
                        };
                        let _ = app_bus_sender().send(BusEvent::TunnelOpDone(wid, res));
                    });
                }
                true
            }
            TunnelsPageMsg::ToggleSavedAutoStart(rule_id) => {
                let res = self.vault_write("change the tunnel's auto-start", |v| {
                    v.toggle_saved_tunnel_autostart(&sid, &rule_id)
                });
                let updated = self.with_vault(|v| v.get_server(&sid));
                self.refresh_vault_cache();
                if let Some(srv_mut) = self.server_windows.get_mut(&wid) {
                    if let Some(s) = updated {
                        srv_mut.server = s;
                    }
                    srv_mut.tunnels.error = res.err();
                }
                true
            }
            TunnelsPageMsg::AskDeleteSavedProfile(rule_id) => {
                srv.tunnels.confirm_delete.ask(rule_id);
                true
            }
            TunnelsPageMsg::CancelDelete => {
                srv.tunnels.confirm_delete.cancel();
                true
            }
            TunnelsPageMsg::DeleteSavedProfile(rule_id) => {
                // Only the profile the question was shown for is deleted.
                if !srv.tunnels.confirm_delete.confirm(&rule_id) {
                    return true;
                }
                let res = self.vault_write("delete the saved tunnel", |v| {
                    v.delete_saved_tunnel(&sid, &rule_id)
                });
                let updated = self.with_vault(|v| v.get_server(&sid));
                self.refresh_vault_cache();
                if let Some(srv_mut) = self.server_windows.get_mut(&wid) {
                    if let Some(s) = updated {
                        srv_mut.server = s;
                    }
                    srv_mut.tunnels.error = res.err();
                }
                true
            }
            TunnelsPageMsg::BindSubmit => {
                let bind_port: u16 = match srv.tunnels.bind_port.trim().parse() {
                    Ok(p) => p,
                    Err(_) => {
                        srv.tunnels.error =
                            Some("Enter a valid numeric bind port (0-65535).".into());
                        return true;
                    }
                };
                let dir = srv.tunnels.direction;
                // Where a remote forward listens on the server. Loopback unless
                // the user typed something else, and never a guess.
                let bind_address = if dir == UiTunnelDirection::Remote {
                    if bind_port == 0 {
                        srv.tunnels.error =
                            Some("Enter the port the server should listen on (1-65535).".into());
                        return true;
                    }
                    match crate::app::normalize_remote_bind_address(&srv.tunnels.bind_address) {
                        Ok(a) => a,
                        Err(e) => {
                            srv.tunnels.error = Some(e);
                            return true;
                        }
                    }
                } else {
                    String::new()
                };
                let save_profile = srv.tunnels.save_as_profile;
                let auto_start = srv.tunnels.profile_auto_start;
                let prof_name = srv.tunnels.profile_name.trim().to_string();
                // SSH forwarding is TCP; there is no other choice to offer.
                let proto = crate::ui::tunnels_page::TUNNEL_PROTOCOL.to_string();

                if dir == UiTunnelDirection::Dynamic {
                    srv.tunnels.busy = true;
                    srv.tunnels.error = None;
                    if save_profile {
                        let rule = SavedTunnelRule {
                            id: Uuid::new_v4().to_string(),
                            name: if prof_name.is_empty() {
                                format!("SOCKS5 :{bind_port}")
                            } else {
                                prof_name
                            },
                            direction: TunnelDirection::Dynamic,
                            local_port: bind_port,
                            remote_host: "socks5".to_string(),
                            remote_port: 0,
                            protocol: "TCP".to_string(),
                            auto_start,
                            bind_address: String::new(),
                        };
                        self.save_tunnel_profile(wid, &sid, rule);
                    }
                    tokio::spawn(async move {
                        let res = match sess.start_dynamic_socks5_tunnel(bind_port).await {
                            Ok(_) => Ok(sess.list_tunnels().await),
                            Err(e) => Err(e.to_string()),
                        };
                        let _ = app_bus_sender().send(BusEvent::TunnelOpDone(wid, res));
                    });
                    return true;
                }

                let target_port: u16 = match srv.tunnels.target_port.trim().parse() {
                    Ok(p) if p > 0 => p,
                    _ => {
                        srv.tunnels.error = Some("Enter a valid non-zero destination port.".into());
                        return true;
                    }
                };
                let target_host = srv.tunnels.target_host.trim().to_string();
                srv.tunnels.busy = true;
                srv.tunnels.error = None;
                if crate::app::bind_address_is_public(&bind_address) {
                    self.logger.push(
                        crate::ui::logger_panel::LogLevel::Warning,
                        "Tunnel",
                        format!(
                            "Remote forward on {bind_address}:{bind_port} can be reached from other machines on the server's networks"
                        ),
                    );
                }

                if save_profile {
                    let rule_dir = if dir == UiTunnelDirection::Local {
                        TunnelDirection::Local
                    } else {
                        TunnelDirection::Remote
                    };
                    let rule = SavedTunnelRule {
                        id: Uuid::new_v4().to_string(),
                        name: if prof_name.is_empty() {
                            format!("{bind_port}->{target_host}:{target_port}")
                        } else {
                            prof_name
                        },
                        direction: rule_dir,
                        local_port: if dir == UiTunnelDirection::Local {
                            bind_port
                        } else {
                            target_port
                        },
                        remote_host: target_host.clone(),
                        remote_port: if dir == UiTunnelDirection::Local {
                            target_port
                        } else {
                            bind_port
                        },
                        protocol: proto.clone(),
                        auto_start,
                        // The default loopback is stored as "" (the field is then
                        // not written), so a default -R rule keeps main's shape.
                        bind_address: saved_bind_address(&bind_address),
                    };
                    self.save_tunnel_profile(wid, &sid, rule);
                }

                tokio::spawn(async move {
                    let op = match dir {
                        UiTunnelDirection::Local => sess
                            .start_local_tunnel(bind_port, target_host, target_port, proto)
                            .await
                            .map(|_| ()),
                        UiTunnelDirection::Remote => sess
                            .start_remote_tunnel(bind_address, bind_port, target_host, target_port)
                            .await
                            .map(|_| ()),
                        UiTunnelDirection::Dynamic => unreachable!(),
                    };
                    let res = match op {
                        Ok(()) => Ok(sess.list_tunnels().await),
                        Err(e) => Err(e.to_string()),
                    };
                    let _ = app_bus_sender().send(BusEvent::TunnelOpDone(wid, res));
                });
                true
            }
            _ => false,
        }
    }
}

fn saved_rule_label(rule: &SavedTunnelRule) -> String {
    if rule.name.trim().is_empty() {
        format!("port {}", rule.local_port)
    } else {
        rule.name.clone()
    }
}

/// The `bind_address` to store in a saved rule: empty for the default loopback
/// (`start_remote_tunnel` treats empty as 127.0.0.1), the address otherwise.
fn saved_bind_address(normalized: &str) -> String {
    if normalized == "127.0.0.1" {
        String::new()
    } else {
        normalized.to_string()
    }
}

/// Starts a saved tunnel rule. A remote forward listens where the rule says;
/// a rule saved before that could be chosen has no address and gets the
/// server's loopback, not every interface.
async fn start_saved_rule(sess: &SshSession, rule: SavedTunnelRule) -> Result<(), String> {
    let res = match rule.direction {
        TunnelDirection::Local => sess
            .start_local_tunnel(
                rule.local_port,
                rule.remote_host,
                rule.remote_port,
                // Always TCP, also for a rule an older build saved as "UDP".
                crate::ui::tunnels_page::TUNNEL_PROTOCOL.to_string(),
            )
            .await
            .map(|_| ()),
        TunnelDirection::Remote => sess
            .start_remote_tunnel(
                rule.bind_address,
                rule.remote_port,
                rule.remote_host,
                rule.local_port,
            )
            .await
            .map(|_| ()),
        TunnelDirection::Dynamic => sess
            .start_dynamic_socks5_tunnel(rule.local_port)
            .await
            .map(|_| ()),
    };
    res.map_err(|e| format!("{e:#}"))
}

/// Waits until the window's transfer queue lets this transfer run, then marks
/// it as running. Returns `None`, after reporting the transfer as finished,
/// when the user cancelled it while it waited.
async fn wait_for_transfer_slot(
    wid: window::Id,
    tid: &str,
    slots: std::sync::Arc<tokio::sync::Semaphore>,
    cancel: &CancellationToken,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    let bus = app_bus_sender();
    match crate::ui::sftp_page::transfer_slot(slots, cancel).await {
        Some(permit) => {
            let _ = bus.send(BusEvent::SftpTransferStarted(wid, tid.to_string()));
            Some(permit)
        }
        None => {
            let _ = bus.send(BusEvent::SftpTransferFinished(
                wid,
                tid.to_string(),
                Err("Cancelled before it started".to_string()),
            ));
            None
        }
    }
}

/// Passes transfer progress on to the UI at most ten times a second. The
/// transfer reports after every chunk; without this a fast link floods the UI
/// queue with events that are stale by the time they are drawn.
fn forward_progress(
    wid: window::Id,
    mut prx: mpsc::UnboundedReceiver<glyph_core::sftp::SftpProgress>,
) {
    tokio::spawn(async move {
        let bus = app_bus_sender();
        let mut last_sent: Option<Instant> = None;
        let mut held = None;
        while let Some(pr) = prx.recv().await {
            let finished = pr.total > 0 && pr.transferred >= pr.total;
            let due = last_sent.is_none_or(|t| t.elapsed().as_millis() >= 100);
            if finished || due {
                last_sent = Some(Instant::now());
                held = None;
                let _ = bus.send(BusEvent::SftpProgress(wid, pr));
            } else {
                held = Some(pr);
            }
        }
        // The last report always gets through, so the bar ends where the transfer did.
        if let Some(pr) = held {
            let _ = bus.send(BusEvent::SftpProgress(wid, pr));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_loopback_bind_is_saved_empty() {
        let loopback = crate::app::normalize_remote_bind_address("").unwrap();
        assert_eq!(saved_bind_address(&loopback), "");
        let any = crate::app::normalize_remote_bind_address("*").unwrap();
        assert_eq!(saved_bind_address(&any), "0.0.0.0");
        assert_eq!(saved_bind_address("::1"), "::1");
    }
}
