//! The port-forwarding page of a server window: listing and stopping tunnels.
//! The new-tunnel form and saved profiles are in `sftp_and_tunnel_handlers.rs`.

use super::*;

impl GlyphApp {
    pub(super) fn handle_tunnels_msg(
        &mut self,
        wid: window::Id,
        msg: TunnelsPageMsg,
    ) -> Task<Message> {
        let Some(srv) = self.server_windows.get_mut(&wid) else {
            return Task::none();
        };
        let sess = srv.session.clone();

        match msg {
            msg @ (TunnelsPageMsg::ToggleSaveProfile(_)
            | TunnelsPageMsg::ProfileNameChanged(_)
            | TunnelsPageMsg::ToggleProfileAutoStart(_)
            | TunnelsPageMsg::BindAddressChanged(_)
            | TunnelsPageMsg::StartSavedProfile(_)
            | TunnelsPageMsg::ToggleSavedAutoStart(_)
            | TunnelsPageMsg::AskDeleteSavedProfile(_)
            | TunnelsPageMsg::CancelDelete
            | TunnelsPageMsg::DeleteSavedProfile(_)
            | TunnelsPageMsg::BindSubmit) => {
                self.handle_tunnel_form_and_profiles_msg(wid, msg);
            }
            TunnelsPageMsg::SelectDirection(d) => srv.tunnels.direction = d,
            TunnelsPageMsg::BindPortChanged(v) => srv.tunnels.bind_port = v,
            TunnelsPageMsg::TargetHostChanged(v) => srv.tunnels.target_host = v,
            TunnelsPageMsg::TargetPortChanged(v) => srv.tunnels.target_port = v,
            TunnelsPageMsg::ToggleScheme(tid) => {
                let entry = srv.tunnels.schemes.entry(tid).or_insert(false);
                *entry = !*entry;
            }
            TunnelsPageMsg::OpenUrl(url) => {
                if !titlebar::open_url_in_browser(&url) {
                    srv.tunnels.error = Some(format!(
                        "Not opened: \"{url}\" is not a plain http or https address."
                    ));
                }
            }
            TunnelsPageMsg::Refresh => spawn_list_tunnels(wid, sess),
            TunnelsPageMsg::StopTunnel(tid) => {
                srv.tunnels.busy = true;
                tokio::spawn(async move {
                    let res = match sess.stop_tunnel_by_id(&tid).await {
                        Ok(()) => Ok(sess.list_tunnels().await),
                        Err(e) => Err(e.to_string()),
                    };
                    let _ = app_bus_sender().send(BusEvent::TunnelOpDone(wid, res));
                });
            }
        }
        Task::none()
    }
}

pub(super) fn spawn_list_tunnels(wid: window::Id, sess: SshSession) {
    tokio::spawn(async move {
        let list = sess.list_tunnels().await;
        let _ = app_bus_sender().send(BusEvent::TunnelsListed(wid, list));
    });
}

/// The address a remote (-R) forward listens on at the server. Empty means the
/// server's loopback only; anything else has to be an IP address or `localhost`,
/// so a typo cannot silently expose the port.
pub(crate) fn normalize_remote_bind_address(raw: &str) -> Result<String, String> {
    let t = raw.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("localhost") {
        return Ok("127.0.0.1".to_string());
    }
    if t == "*" {
        return Ok("0.0.0.0".to_string());
    }
    t.parse::<std::net::IpAddr>()
        .map(|ip| ip.to_string())
        .map_err(|_| {
            format!(
                "\"{t}\" is not an IP address. Use 127.0.0.1 (only the server itself) or 0.0.0.0 (every network the server is on)."
            )
        })
}

/// True when a bind address makes the forwarded port reachable from other machines.
pub(crate) fn bind_address_is_public(addr: &str) -> bool {
    addr.parse::<std::net::IpAddr>()
        .map(|ip| !ip.is_loopback())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_forward_bind_address_defaults_to_loopback() {
        assert_eq!(
            normalize_remote_bind_address(""),
            Ok("127.0.0.1".to_string())
        );
        assert_eq!(
            normalize_remote_bind_address("  "),
            Ok("127.0.0.1".to_string())
        );
        assert_eq!(
            normalize_remote_bind_address("LocalHost"),
            Ok("127.0.0.1".to_string())
        );
        assert_eq!(
            normalize_remote_bind_address("*"),
            Ok("0.0.0.0".to_string())
        );
        assert_eq!(
            normalize_remote_bind_address(" 0.0.0.0 "),
            Ok("0.0.0.0".to_string())
        );
        assert_eq!(normalize_remote_bind_address("::1"), Ok("::1".to_string()));
        assert_eq!(
            normalize_remote_bind_address("10.0.0.5"),
            Ok("10.0.0.5".to_string())
        );
        // A typo is refused, not turned into "all interfaces".
        assert!(normalize_remote_bind_address("0.0.0").is_err());
        assert!(normalize_remote_bind_address("example.com").is_err());

        assert!(!bind_address_is_public("127.0.0.1"));
        assert!(!bind_address_is_public("::1"));
        assert!(!bind_address_is_public(""));
        assert!(bind_address_is_public("0.0.0.0"));
        assert!(bind_address_is_public("10.0.0.5"));
    }
}
