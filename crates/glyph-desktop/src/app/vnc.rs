//! The remote desktop (VNC over SSH) page of a server window.

use super::*;

impl GlyphApp {
    pub(super) fn handle_vnc_msg(&mut self, wid: window::Id, msg: VncPageMsg) -> Task<Message> {
        let Some(srv) = self.server_windows.get_mut(&wid) else {
            return Task::none();
        };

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

pub(super) fn spawn_vnc_connect(
    wid: window::Id,
    sess: SshSession,
    host: String,
    port: u16,
    password: Option<String>,
) {
    let bus = app_bus_sender();
    tokio::spawn(async move {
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
    });
}
