//! The remote desktop (VNC over SSH) page of a server window.

use super::*;
use crate::ui::vnc_page::{StartedServer, VncSetup};
use glyph_core::vnc_setup;
use tokio_util::sync::CancellationToken;

impl GlyphApp {
    pub(super) fn handle_vnc_msg(&mut self, wid: window::Id, msg: VncPageMsg) -> Task<Message> {
        let Some(srv) = self.server_windows.get_mut(&wid) else {
            return Task::none();
        };
        // Lines for the log, written once `srv` is no longer borrowed.
        let mut log: Vec<(LogLevel, String)> = Vec::new();

        match msg {
            VncPageMsg::HostChanged(h) => srv.vnc.host = h,
            VncPageMsg::PortChanged(p) => srv.vnc.port = p,
            VncPageMsg::PasswordChanged(pw) => srv.vnc.password = pw,
            VncPageMsg::ToggleShowPassword => srv.vnc.show_password = !srv.vnc.show_password,
            VncPageMsg::Connect => {
                let port: u16 = match srv.vnc.port.trim().parse() {
                    Ok(p) if p > 0 => p,
                    _ => {
                        srv.vnc.error = Some("Enter a valid VNC port (e.g. 5900).".into());
                        return Task::none();
                    }
                };
                let host = if srv.vnc.host.trim().is_empty() {
                    "127.0.0.1".to_string()
                } else {
                    srv.vnc.host.trim().to_string()
                };
                // The password is handed to the connection and not kept in the
                // window's state afterwards.
                let pw = Some(std::mem::take(&mut srv.vnc.password)).filter(|p| !p.is_empty());
                srv.vnc.show_password = false;
                srv.vnc.connecting = true;
                srv.vnc.error = None;
                spawn_vnc_connect(wid, srv.session.clone(), host, port, pw);
            }
            VncPageMsg::Disconnect => {
                if let Some(vh) = srv.vnc.handle.take() {
                    vh.disconnect();
                }
                srv.vnc.connected = false;
                srv.vnc.connecting = false;
                srv.vnc.frame = None;
                if let Some(started) = srv.vnc.started.take() {
                    log.push((
                        LogLevel::Info,
                        "Stopping the VNC server Glyph started".into(),
                    ));
                    spawn_stop(wid, srv.session.clone(), started, false);
                }
            }
            VncPageMsg::ToggleFit => srv.vnc.fit_to_window = !srv.vnc.fit_to_window,
            VncPageMsg::SendCtrlAltDel => {
                if let Some(vh) = &srv.vnc.handle {
                    vh.send_ctrl_alt_del();
                }
            }
            VncPageMsg::SendLocalClipboard => {
                if let (Some(vh), Some(txt)) = (&srv.vnc.handle, clipboard_get()) {
                    vh.send_clipboard(txt);
                }
            }
            VncPageMsg::CopyRemoteClipboard => {
                if let Some(txt) = &srv.vnc.server_clipboard {
                    clipboard_set(txt.clone());
                }
            }
            VncPageMsg::RefreshFrame => {
                if let Some(vh) = &srv.vnc.handle {
                    vh.request_refresh(false);
                }
            }
            VncPageMsg::Viewport(ev) => match ev {
                VncUiEvent::Pointer { x, y, mask } => {
                    if let Some(vh) = &srv.vnc.handle {
                        vh.send_pointer(x, y, mask);
                    }
                }
                VncUiEvent::Wheel {
                    x,
                    y,
                    held_mask,
                    wheel_bit,
                    steps,
                } => {
                    if let Some(vh) = &srv.vnc.handle {
                        vh.send_wheel(x, y, held_mask, wheel_bit, steps);
                    }
                }
                VncUiEvent::Key { keysym, down } => {
                    if let Some(vh) = &srv.vnc.handle {
                        vh.send_key(keysym, down);
                    }
                }
                VncUiEvent::Focused => srv.vnc.focused = true,
            },

            VncPageMsg::StartVnc => {
                if srv.vnc.connecting || srv.vnc.connected {
                    return Task::none();
                }
                srv.vnc.error = None;
                srv.vnc.setup = VncSetup::Probing;
                spawn_probe(wid, srv.session.clone());
            }
            VncPageMsg::SetupProbed(res) => {
                // A result that arrives after Cancel is dropped.
                if !matches!(srv.vnc.setup, VncSetup::Probing) {
                    return Task::none();
                }
                match res {
                    Ok(probe) => {
                        let plan = vnc_setup::plan(&probe);
                        log.push((LogLevel::Info, format!("Start VNC: {}", plan.system)));
                        let running = probe.running.clone();
                        if plan.blocked.is_some() && running.is_empty() {
                            srv.vnc.error = plan.blocked.clone();
                            srv.vnc.setup = VncSetup::Idle;
                        } else {
                            srv.vnc.setup = VncSetup::Choosing {
                                plan: Box::new(plan),
                                running,
                                offer: 0,
                            };
                        }
                    }
                    Err(e) => {
                        log.push((LogLevel::Error, e.clone()));
                        srv.vnc.error = Some(e);
                        srv.vnc.setup = VncSetup::Idle;
                    }
                }
            }
            VncPageMsg::ChooseOffer(i) => {
                if let VncSetup::Choosing { offer, plan, .. } = &mut srv.vnc.setup {
                    if i < plan.offers.len() {
                        *offer = i;
                    }
                }
            }
            VncPageMsg::RunOffer { with_updates } => {
                let VncSetup::Choosing { plan, offer, .. } = &srv.vnc.setup else {
                    return Task::none();
                };
                let Some(chosen) = plan.offers.get(*offer) else {
                    return Task::none();
                };
                let mut steps = chosen.install.clone();
                if with_updates {
                    steps.extend(chosen.update.iter().cloned());
                }
                let mode = chosen.mode.clone();
                let use_sudo = plan.use_sudo;
                for step in &steps {
                    log.push((LogLevel::Info, format!("Start VNC runs: {}", step.command)));
                }
                let cancel = CancellationToken::new();
                srv.vnc.setup_cancel = Some(cancel.clone());
                srv.vnc.setup = VncSetup::Working {
                    title: steps
                        .first()
                        .map(|s| s.title.clone())
                        .unwrap_or_else(|| "Starting the VNC server".into()),
                    output: String::new(),
                };
                spawn_run_offer(wid, srv.session.clone(), steps, mode, use_sudo, cancel);
            }
            VncPageMsg::SetupStep(title) => {
                if let VncSetup::Working {
                    title: t,
                    output: o,
                } = &mut srv.vnc.setup
                {
                    *t = title;
                    o.clear();
                }
            }
            VncPageMsg::SetupOutput(out) => {
                if let VncSetup::Working { output, .. } = &mut srv.vnc.setup {
                    *output = out;
                }
            }
            VncPageMsg::SetupStarted {
                dir,
                port,
                use_sudo,
            } => {
                log.push((
                    LogLevel::Success,
                    format!("Started a VNC server on port {port} (localhost only)"),
                ));
                let new = StartedServer { dir, use_sudo };
                if let Some(old) = srv.vnc.started.replace(new.clone()) {
                    if old != new {
                        spawn_stop(wid, srv.session.clone(), old, false);
                    }
                }
                srv.vnc.setup = VncSetup::Idle;
                srv.vnc.setup_cancel = None;
                srv.vnc.host = "127.0.0.1".into();
                srv.vnc.port = port.to_string();
                srv.vnc.connecting = true;
                srv.vnc.error = None;
            }
            VncPageMsg::SetupFailed(e) => {
                log.push((LogLevel::Error, e.clone()));
                srv.vnc.setup = VncSetup::Idle;
                srv.vnc.setup_cancel = None;
                srv.vnc.connecting = false;
                srv.vnc.error = Some(e);
            }
            VncPageMsg::CancelSetup => {
                if let Some(cancel) = srv.vnc.setup_cancel.take() {
                    cancel.cancel();
                }
                srv.vnc.setup = VncSetup::Idle;
            }
            VncPageMsg::ConnectRunning(i) => {
                let VncSetup::Choosing { plan, running, .. } = &srv.vnc.setup else {
                    return Task::none();
                };
                let Some(r) = running.get(i).cloned() else {
                    return Task::none();
                };
                let started = StartedServer {
                    dir: r.dir,
                    use_sudo: plan.use_sudo,
                };
                srv.vnc.started = Some(started.clone());
                srv.vnc.setup = VncSetup::Idle;
                srv.vnc.host = "127.0.0.1".into();
                srv.vnc.port = r.port.to_string();
                srv.vnc.connecting = true;
                srv.vnc.error = None;
                spawn_reconnect(wid, srv.session.clone(), started, r.port);
            }
            VncPageMsg::StopRunning(i) => {
                let VncSetup::Choosing { plan, running, .. } = &srv.vnc.setup else {
                    return Task::none();
                };
                let Some(r) = running.get(i).cloned() else {
                    return Task::none();
                };
                let started = StartedServer {
                    dir: r.dir,
                    use_sudo: plan.use_sudo,
                };
                if srv.vnc.started.as_ref() == Some(&started) {
                    srv.vnc.started = None;
                }
                srv.vnc.setup = VncSetup::Probing;
                spawn_stop(wid, srv.session.clone(), started, true);
            }
            VncPageMsg::SetupStopped(res) => {
                if let Err(e) = res {
                    log.push((LogLevel::Error, e.clone()));
                    srv.vnc.error = Some(e);
                }
                // After Stop it, the list is read again.
                if matches!(srv.vnc.setup, VncSetup::Probing) {
                    spawn_probe(wid, srv.session.clone());
                }
            }
        }
        for (level, line) in log {
            self.logger.push(level, "VNC", line);
        }
        Task::none()
    }

    /// What the VNC client reports: the desktop's size, frames, the server's
    /// clipboard and the end of the connection.
    pub(super) fn on_vnc_event(&mut self, wid: window::Id, vev: VncEvent) {
        if let Some(srv) = self.server_windows.get_mut(&wid) {
            match vev {
                VncEvent::Connected {
                    desktop_name,
                    width,
                    height,
                } => {
                    srv.vnc.desktop_name = desktop_name;
                    srv.vnc.width = width;
                    srv.vnc.height = height;
                    srv.vnc.connected = true;
                }
                VncEvent::Frame(frame) => {
                    // Acknowledging the frame is what lets the client ask the
                    // server for the next one, so frames never queue up.
                    frame.mark_presented();
                    srv.vnc.width = frame.width;
                    srv.vnc.height = frame.height;
                    srv.vnc.frame = Some(frame);
                }
                VncEvent::ServerClipboard(clip) => {
                    srv.vnc.server_clipboard = Some(clip);
                }
                VncEvent::Disconnected(reason) => {
                    // A server Glyph started stays known: a separate desktop keeps
                    // running for 10 minutes for Start VNC to reconnect to, and
                    // closing the window still stops it.
                    srv.vnc.connected = false;
                    srv.vnc.connecting = false;
                    srv.vnc.handle = None;
                    if srv.vnc.error.is_none() {
                        srv.vnc.error = Some(reason);
                    }
                }
                VncEvent::Error(err) => {
                    srv.vnc.error = Some(err);
                }
            }
        }
    }
}

fn send_setup(wid: window::Id, msg: VncPageMsg) {
    let _ = app_bus_sender().send(BusEvent::VncSetup(wid, msg));
}

pub(super) fn spawn_vnc_connect(
    wid: window::Id,
    sess: SshSession,
    host: String,
    port: u16,
    password: Option<String>,
) {
    tokio::spawn(vnc_connect(wid, sess, host, port, password));
}

async fn vnc_connect(
    wid: window::Id,
    sess: SshSession,
    host: String,
    port: u16,
    password: Option<String>,
) {
    let bus = app_bus_sender();
    match sess.open_direct_tcpip(&host, port).await {
        Ok(stream) => {
            let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<VncEvent>();
            let bus_ev = bus.clone();
            tokio::spawn(async move {
                while let Some(vev) = ev_rx.recv().await {
                    let _ = bus_ev.send(BusEvent::VncEvent(wid, vev));
                }
            });
            let res = connect_vnc_stream(stream, password, ev_tx)
                .await
                .map_err(|e| e.to_string());
            let _ = bus.send(BusEvent::VncConnected(wid, res));
        }
        Err(e) => {
            let _ = bus.send(BusEvent::VncConnected(wid, Err(e.to_string())));
        }
    }
}

fn spawn_probe(wid: window::Id, sess: SshSession) {
    tokio::spawn(async move {
        let res = vnc_setup::probe(&sess)
            .await
            .map(Box::new)
            .map_err(|e| e.to_string());
        send_setup(wid, VncPageMsg::SetupProbed(res));
    });
}

/// Runs the steps the user agreed to, starts the server with a new one-time
/// password and connects. The password goes from here to the connection only.
fn spawn_run_offer(
    wid: window::Id,
    sess: SshSession,
    steps: Vec<vnc_setup::Step>,
    mode: vnc_setup::Mode,
    use_sudo: bool,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        for step in &steps {
            send_setup(wid, VncPageMsg::SetupStep(step.title.clone()));
            let res = vnc_setup::run_step(&sess, step, use_sudo, cancel.clone(), |out| {
                send_setup(wid, VncPageMsg::SetupOutput(out));
            })
            .await;
            if let Err(e) = res {
                if !cancel.is_cancelled() {
                    send_setup(wid, VncPageMsg::SetupFailed(e.to_string()));
                }
                return;
            }
        }
        if cancel.is_cancelled() {
            return;
        }
        send_setup(wid, VncPageMsg::SetupStep("Starting the VNC server".into()));
        let password = match vnc_setup::new_password() {
            Ok(p) => p,
            Err(e) => {
                send_setup(wid, VncPageMsg::SetupFailed(e.to_string()));
                return;
            }
        };
        let file = glyph_vnc::vnc_password_file(password.as_bytes());
        match vnc_setup::start(&sess, &mode, use_sudo, &file).await {
            Ok(started) => {
                if cancel.is_cancelled() {
                    // The user stopped waiting while it started: do not leave it
                    // running unseen.
                    let _ = vnc_setup::stop(&sess, &started.dir, use_sudo).await;
                    return;
                }
                send_setup(
                    wid,
                    VncPageMsg::SetupStarted {
                        dir: started.dir,
                        port: started.port,
                        use_sudo,
                    },
                );
                vnc_connect(wid, sess, "127.0.0.1".into(), started.port, Some(password)).await;
            }
            Err(e) => {
                if !cancel.is_cancelled() {
                    send_setup(wid, VncPageMsg::SetupFailed(e.to_string()));
                }
            }
        }
    });
}

/// Connects to a server Glyph started earlier, with the password in its folder.
fn spawn_reconnect(wid: window::Id, sess: SshSession, started: StartedServer, port: u16) {
    tokio::spawn(async move {
        match vnc_setup::read_password_file(&sess, &started.dir, started.use_sudo).await {
            Ok(file) => {
                let password =
                    String::from_utf8_lossy(&glyph_vnc::vnc_password_from_file(&file)).into_owned();
                vnc_connect(wid, sess, "127.0.0.1".into(), port, Some(password)).await;
            }
            Err(e) => {
                let _ = app_bus_sender().send(BusEvent::VncConnected(wid, Err(e.to_string())));
            }
        }
    });
}

/// Stops a server Glyph started. `report`: send the result back to the page.
pub(super) fn spawn_stop(wid: window::Id, sess: SshSession, started: StartedServer, report: bool) {
    tokio::spawn(async move {
        let res = vnc_setup::stop(&sess, &started.dir, started.use_sudo)
            .await
            .map_err(|e| e.to_string());
        if report {
            send_setup(wid, VncPageMsg::SetupStopped(res));
        }
    });
}
