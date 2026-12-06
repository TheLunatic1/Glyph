//! Connecting to a server from the GUI: one attempt at a time, the questions
//! the SSH layer asks during it (host key, one-time codes), and turning a
//! finished attempt into a server window.

use super::*;

/// The waiting end of a question the SSH layer asked during a connection attempt.
pub(crate) enum PromptResponder {
    HostKey(oneshot::Sender<bool>),
    Auth(oneshot::Sender<Option<Vec<String>>>),
}

impl PromptResponder {
    /// Answers "no": the host key is not trusted, the verification is abandoned.
    pub(super) fn reject(self) {
        match self {
            Self::HostKey(tx) => {
                let _ = tx.send(false);
            }
            Self::Auth(tx) => {
                let _ = tx.send(None);
            }
        }
    }
}

/// Open prompts by prompt id, each tagged with the connection attempt that asked.
#[derive(Default)]
pub(crate) struct PromptRegistry {
    next_id: u64,
    open: HashMap<u64, (u64, PromptResponder)>,
}

impl PromptRegistry {
    pub(crate) fn register(&mut self, attempt: u64, responder: PromptResponder) -> u64 {
        self.next_id += 1;
        self.open.insert(self.next_id, (attempt, responder));
        self.next_id
    }

    pub(crate) fn take(&mut self, prompt_id: u64) -> Option<PromptResponder> {
        self.open.remove(&prompt_id).map(|(_, r)| r)
    }

    /// Rejects every prompt of one attempt and returns how many there were. A
    /// cancelled or replaced attempt must never be left waiting for an answer,
    /// and its prompt must never be answered later by mistake.
    pub(crate) fn reject_attempt(&mut self, attempt: u64) -> usize {
        let ids: Vec<u64> = self
            .open
            .iter()
            .filter(|(_, (a, _))| *a == attempt)
            .map(|(id, _)| *id)
            .collect();
        for id in &ids {
            if let Some((_, responder)) = self.open.remove(id) {
                responder.reject();
            }
        }
        ids.len()
    }
}

static PROMPTS: OnceLock<Mutex<PromptRegistry>> = OnceLock::new();
static ATTEMPT_SEQ: AtomicU64 = AtomicU64::new(1);

pub(super) fn prompts() -> std::sync::MutexGuard<'static, PromptRegistry> {
    PROMPTS
        .get_or_init(|| Mutex::new(PromptRegistry::default()))
        .lock()
        .unwrap_or_else(|p| p.into_inner())
}

/// A connection attempt that has not finished yet.
pub(crate) struct PendingConnect {
    pub(crate) attempt: u64,
    pub(crate) server_id: String,
    pub(crate) cancel: tokio_util::sync::CancellationToken,
    /// Set when reconnecting a window that lost its session.
    pub(crate) target_window: Option<window::Id>,
}

/// What a request to connect to a server should do, given what is already open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectDecision<W> {
    /// A live window for this server exists: bring it to the front.
    Focus(W),
    /// A window for this server lost its session: reconnect into it.
    Reconnect(W),
    /// An attempt for this server is already running: do nothing.
    AlreadyConnecting,
    Start,
}

/// `windows` lists (window, server id, has lost its session).
pub(crate) fn decide_connect<W: Copy>(
    server_id: &str,
    windows: &[(W, &str, bool)],
    pending_server: Option<&str>,
) -> ConnectDecision<W> {
    if pending_server == Some(server_id) {
        return ConnectDecision::AlreadyConnecting;
    }
    match windows.iter().find(|(_, sid, _)| *sid == server_id) {
        Some((w, _, false)) => ConnectDecision::Focus(*w),
        Some((w, _, true)) => ConnectDecision::Reconnect(*w),
        None => ConnectDecision::Start,
    }
}

impl GlyphApp {
    /// Stops the running connection attempt, if any.
    pub(crate) fn cancel_pending_connect(&mut self, why: &str) {
        if let Some(p) = self.pending_connect.take() {
            // Already over (it failed and its dialog was showing the error).
            let finished = p.cancel.is_cancelled();
            p.cancel.cancel();
            let rejected = prompts().reject_attempt(p.attempt);
            self.connect_started_at = None;
            if finished {
                return;
            }
            self.logger.push(
                LogLevel::Info,
                "SSH",
                format!(
                    "Connection attempt cancelled ({why}){}",
                    if rejected > 0 {
                        "; the pending question was answered no"
                    } else {
                        ""
                    }
                ),
            );
        }
    }

    pub(super) fn is_current_attempt(&self, attempt: u64) -> bool {
        matches!(&self.pending_connect, Some(p) if p.attempt == attempt)
    }

    /// Connects to a server, or brings its window forward when it is already
    /// open. A second request while an attempt is running does nothing, so a
    /// double click cannot open two sessions.
    pub(crate) fn start_connect(&mut self, server_id: String) -> Task<Message> {
        if self.locked {
            return Task::none();
        }
        let windows: Vec<(window::Id, &str, bool)> = self
            .server_windows
            .iter()
            .map(|(&w, s)| (w, s.server.id.as_str(), s.disconnected.is_some()))
            .collect();
        let pending = self
            .pending_connect
            .as_ref()
            .filter(|p| !p.cancel.is_cancelled())
            .map(|p| p.server_id.as_str());
        match decide_connect(&server_id, &windows, pending) {
            ConnectDecision::AlreadyConnecting => Task::none(),
            ConnectDecision::Focus(wid) => self.reveal_server_window(wid),
            // The reconnect's dialog and any host-key or sign-in question are
            // drawn in that window, so it has to come forward.
            ConnectDecision::Reconnect(wid) => {
                let connect = self.begin_connect(server_id, Some(wid));
                Task::batch([self.reveal_server_window(wid), connect])
            }
            ConnectDecision::Start => self.begin_connect(server_id, None),
        }
    }

    pub(super) fn begin_connect(
        &mut self,
        server_id: String,
        target_window: Option<window::Id>,
    ) -> Task<Message> {
        if self.locked {
            return Task::none();
        }
        // One attempt at a time: starting another ends the one before it.
        self.cancel_pending_connect("replaced by a new attempt");
        let info_res = self.with_vault(|v| {
            let Some(summary) = v.get_server(&server_id) else {
                return Ok(None);
            };
            let cfg = v
                .get_connection_config(&server_id)
                .map_err(|e| e.to_string())?;
            let known_hosts = v.known_hosts_map();
            Ok::<_, String>(Some((summary, cfg, known_hosts)))
        });
        let (summary, cfg, known_hosts) = match info_res {
            Ok(Some(d)) => d,
            Ok(None) => {
                // The host was deleted from the vault: say so instead of
                // doing nothing, and drop a dialog left from an earlier try.
                if matches!(&self.modal, Some(ManagerModal::Connecting(s)) if s.server_id == server_id)
                {
                    self.modal = None;
                }
                let why = "This host was deleted from the vault.".to_string();
                if let Some(srv) = target_window.and_then(|w| self.server_windows.get_mut(&w)) {
                    srv.disconnected = Some(why);
                } else {
                    self.disconnect_banner = Some(why);
                }
                return Task::none();
            }
            Err(e) => {
                if let Some(srv) = target_window.and_then(|w| self.server_windows.get_mut(&w)) {
                    srv.disconnected = Some(format!("Cannot reconnect: {e}"));
                } else {
                    self.disconnect_banner = Some(e);
                }
                return Task::none();
            }
        };

        let attempt = ATTEMPT_SEQ.fetch_add(1, Ordering::Relaxed);
        let cancel = tokio_util::sync::CancellationToken::new();
        self.pending_connect = Some(PendingConnect {
            attempt,
            server_id: server_id.clone(),
            cancel: cancel.clone(),
            target_window,
        });
        // The dialog is drawn in the window being reconnected, otherwise in the
        // main window, which therefore has to be on screen.
        let show_task = if target_window.is_none() && !self.manager_visible {
            self.show_manager_window()
        } else {
            Task::none()
        };

        self.connect_started_at = Some(Instant::now());
        // The dialog names the user and port really used, not the empty or 0
        // placeholders a host with an identity or group stores.
        let shown_port = crate::ui::inherit::effective_port(&summary, &self.groups);
        let shown_user = self.login_user(&summary);
        self.modal = Some(ManagerModal::Connecting(ConnectingModalState {
            server_id: summary.id.clone(),
            server_name: display_server_name(&summary),
            host: summary.host.clone(),
            port: shown_port,
            username: shown_user,
            os: summary.os.clone(),
            elapsed_ms: 0,
            logs: vec![format!(
                "Preparing SSH connection to {}:{}...",
                summary.host, shown_port
            )],
            host_key_prompt: None,
            auth_prompt: None,
            error: None,
            blink_on: true,
        }));

        let bus = app_bus_sender();
        tokio::spawn(async move {
            let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<SessionEvent>();
            let (hk_tx, mut hk_rx) = mpsc::unbounded_channel::<HostKeyPrompt>();
            let (auth_tx, mut auth_rx) = mpsc::unbounded_channel::<glyph_core::ssh::AuthPrompt>();
            let window_slot: Arc<Mutex<Option<window::Id>>> = Arc::new(Mutex::new(None));

            // One-time codes, Duo and other questions only the user can answer.
            let bus_auth = bus.clone();
            let cancel_auth = cancel.clone();
            tokio::spawn(async move {
                while let Some(prompt) = auth_rx.recv().await {
                    if cancel_auth.is_cancelled() {
                        let _ = prompt.responder.send(None);
                        continue;
                    }
                    let prompt_id =
                        prompts().register(attempt, PromptResponder::Auth(prompt.responder));
                    let _ = bus_auth.send(BusEvent::AuthPrompt {
                        attempt,
                        prompt_id,
                        name: prompt.name,
                        instructions: prompt.instructions,
                        prompts: prompt
                            .prompts
                            .into_iter()
                            .map(|p| (p.prompt, p.echo))
                            .collect(),
                    });
                }
            });

            // Forward TOFU host key prompts onto global bus
            let bus_hk = bus.clone();
            let cancel_hk = cancel.clone();
            tokio::spawn(async move {
                while let Some(prompt) = hk_rx.recv().await {
                    if cancel_hk.is_cancelled() {
                        let _ = prompt.responder.send(false);
                        continue;
                    }
                    let prompt_id =
                        prompts().register(attempt, PromptResponder::HostKey(prompt.responder));
                    let _ = bus_hk.send(BusEvent::HostKeyPrompt {
                        attempt,
                        prompt_id,
                        host: prompt.host,
                        port: prompt.port,
                        algorithm: prompt.algorithm,
                        fingerprint_sha256: prompt.fingerprint_sha256,
                        mismatch_expected: prompt.mismatch_expected,
                    });
                }
            });

            // Forward status logs before window opens, then full SessionEvents afterward
            let bus_ev = bus.clone();
            let slot_ev = Arc::clone(&window_slot);
            tokio::spawn(async move {
                while let Some(ev) = ev_rx.recv().await {
                    let wid_opt = slot_ev.lock().ok().and_then(|g| *g);
                    if let Some(wid) = wid_opt {
                        let _ = bus_ev.send(BusEvent::Session(wid, ev));
                    } else if let SessionEvent::Status(line) = ev {
                        let _ = bus_ev.send(BusEvent::ConnectLog { attempt, line });
                    }
                }
            });

            let prompts_cfg = glyph_core::ssh::ConnectPrompts {
                host_key_tx: hk_tx,
                auth_prompt_tx: Some(auth_tx),
            };
            // Cancelling drops the connect future, which closes the socket and
            // stops the handshake wherever it is.
            let outcome = tokio::select! {
                biased;
                () = cancel.cancelled() => None,
                res = SshSession::connect_with(cfg, known_hosts, ev_tx.clone(), prompts_cfg) => Some(res),
            };
            match outcome {
                None => {
                    prompts().reject_attempt(attempt);
                }
                Some(Ok(outcome)) => {
                    if cancel.is_cancelled() {
                        outcome.session.disconnect().await;
                        return;
                    }
                    let _ = bus.send(BusEvent::ConnectSucceeded {
                        attempt,
                        server_id,
                        session: outcome.session,
                        detected_os: outcome.os,
                        newly_trusted: outcome.newly_trusted_hosts,
                        event_tx: ev_tx,
                        window_slot,
                    });
                }
                Some(Err(e)) => {
                    let _ = bus.send(BusEvent::ConnectFailed {
                        attempt,
                        server_id,
                        error: format!("{e:#}"),
                    });
                }
            }
        });
        show_task
    }

    /// Shows the host-key question in the Connecting dialog of its attempt.
    pub(super) fn on_host_key_prompt(&mut self, attempt: u64, prompt: HostKeyPromptUi) {
        let prompt_id = prompt.prompt_id;
        let mut shown = false;
        if self.is_current_attempt(attempt) {
            if let Some(ManagerModal::Connecting(st)) = &mut self.modal {
                st.host_key_prompt = Some(prompt);
                shown = true;
            }
        }
        if !shown {
            // Nobody can see this question: never leave it waiting.
            if let Some(r) = prompts().take(prompt_id) {
                r.reject();
            }
        }
    }

    /// Shows a keyboard-interactive question in the Connecting dialog of its attempt.
    pub(super) fn on_auth_prompt(&mut self, attempt: u64, prompt: crate::ui::modals::AuthPromptUi) {
        let prompt_id = prompt.prompt_id;
        let mut shown = false;
        if self.is_current_attempt(attempt) {
            if let Some(ManagerModal::Connecting(st)) = &mut self.modal {
                st.auth_prompt = Some(prompt);
                shown = true;
            }
        }
        if !shown {
            if let Some(r) = prompts().take(prompt_id) {
                r.reject();
            }
        }
    }

    /// Saves what a successful connection learned: the host keys the user just
    /// trusted and the detected operating system.
    pub(super) fn store_connect_findings(
        &mut self,
        server_id: &str,
        newly_trusted: Vec<TrustedHostRecord>,
        detected_os: Option<String>,
    ) {
        let stored = self.with_vault(|v| -> anyhow::Result<()> {
            for rec in newly_trusted {
                v.trust_host_key(&rec.host, rec.port, &rec.algorithm, &rec.fingerprint_sha256)?;
            }
            if detected_os.is_some() {
                v.update_server_os(server_id, detected_os.clone())?;
            }
            Ok(())
        });
        if let Err(e) = stored {
            self.logger.push(
                LogLevel::Error,
                "Vault",
                format!(
                    "Connected, but the host key or OS could not be saved: {e:#}. \
                     You will be asked to trust this host again."
                ),
            );
        }
    }

    /// Reconnect: the window that lost its session gets the new one and keeps
    /// its tabs, scrollback and open editor.
    pub(super) fn reattach_session(
        &mut self,
        wid: window::Id,
        server: ServerSummary,
        session: SshSession,
        event_tx: mpsc::UnboundedSender<SessionEvent>,
        window_slot: Arc<Mutex<Option<window::Id>>>,
    ) -> Task<Message> {
        if let Ok(mut guard) = window_slot.lock() {
            *guard = Some(wid);
        }
        session.start_stat_polling(event_tx);
        if let Some(srv) = self.server_windows.get_mut(&wid) {
            srv.server = server;
            srv.session = session.clone();
            srv.disconnected = None;
            srv.output_gate = glyph_core::ssh::OutputGate::new(OUTPUT_GATE_BYTES);
            srv.sftp.opened = false;
            srv.tunnels.tunnels.clear();
            srv.tunnels.busy = false;
            let tab_ids: Vec<String> = srv.terminal.shell_tab_ids();
            for tab_id in tab_ids {
                srv.terminal.feed_output(
                    &tab_id,
                    // Leave whatever full-screen program was running
                    // when the link dropped, then mark the new session.
                    b"\x1b[?1049l\x1b[?25h\x1b[0m\r\n\x1b[32m--- reconnected ---\x1b[0m\r\n",
                );
                terminal_page::spawn_open_shell(
                    session.clone(),
                    tab_id,
                    100,
                    30,
                    wid,
                    srv.output_gate.clone(),
                );
            }
            self.logger.push(
                LogLevel::Success,
                "SSH",
                format!("Reconnected to {}", display_server_name(&srv.server)),
            );
        }
        self.start_auto_recording_and_tunnels(wid);
        self.rebuild_palette();
        self.reveal_server_window(wid)
    }

    /// Opens a new server window for a session that just connected.
    pub(super) fn open_server_window(
        &mut self,
        server: ServerSummary,
        session: SshSession,
        event_tx: mpsc::UnboundedSender<SessionEvent>,
        window_slot: Arc<Mutex<Option<window::Id>>>,
    ) -> Task<Message> {
        let (new_wid, open_task) = window::open(server_window_settings());
        if let Ok(mut guard) = window_slot.lock() {
            *guard = Some(new_wid);
        }

        let (cached_commands, cached_secrets) =
            self.with_vault(|v| (v.list_commands(&server.id), v.list_secrets(&server.id)));

        session.start_stat_polling(event_tx);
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
        if let Some(srv) = self.server_windows.get(&new_wid) {
            self.logger.push(
                LogLevel::Success,
                "SSH",
                format!(
                    "Connected to {} ({})",
                    display_server_name(&srv.server),
                    self.endpoint(&srv.server)
                ),
            );
        }
        self.start_auto_recording_and_tunnels(new_wid);
        self.rebuild_palette();

        Task::batch([open_task.discard(), window::gain_focus(new_wid)])
    }

    pub(super) fn on_connect_failed(
        &mut self,
        attempt: u64,
        server_id: String,
        error: String,
    ) -> Task<Message> {
        // The failure of an attempt the user already cancelled or replaced
        // must not overwrite the dialog of the attempt that is running now.
        if !self.is_current_attempt(attempt) {
            return Task::none();
        }
        prompts().reject_attempt(attempt);
        self.connect_started_at = None;
        self.logger.push(
            LogLevel::Error,
            "SSH",
            format!("Connection failed ({server_id}): {error}"),
        );
        // The attempt is over but the dialog stays to show the error, so the
        // attempt is kept as "finished": cancelling its token is harmless.
        if let Some(p) = &self.pending_connect {
            p.cancel.cancel();
        }
        if let Some(ManagerModal::Connecting(st)) = &mut self.modal {
            st.host_key_prompt = None;
            st.auth_prompt = None;
            st.error = Some(error);
        }
        Task::none()
    }

    pub(super) fn respond_host_key(&mut self, pid: u64, accept: bool) -> Task<Message> {
        // Only the prompt on screen can be answered; an id from an older
        // attempt finds nothing here because cancelling rejected it.
        let on_screen = matches!(
            &self.modal,
            Some(ManagerModal::Connecting(st))
                if st.host_key_prompt.as_ref().is_some_and(|p| p.prompt_id == pid)
        );
        if !on_screen {
            return Task::none();
        }
        if let Some(PromptResponder::HostKey(tx)) = prompts().take(pid) {
            let _ = tx.send(accept);
        }
        if let Some(ManagerModal::Connecting(st)) = &mut self.modal {
            st.host_key_prompt = None;
            st.logs.push(if accept {
                "Host key accepted by user — continuing handshake...".into()
            } else {
                "Host key rejected by user — aborting connection.".into()
            });
        }
        Task::none()
    }

    pub(super) fn respond_auth_prompt(&mut self, pid: u64, submit: bool) -> Task<Message> {
        let Some(ManagerModal::Connecting(st)) = &mut self.modal else {
            return Task::none();
        };
        if !st.auth_prompt.as_ref().is_some_and(|p| p.prompt_id == pid) {
            return Task::none();
        }
        let answers = st.auth_prompt.take().map(|p| p.answers).unwrap_or_default();
        st.logs.push(if submit {
            "Verification answer sent — waiting for the server...".into()
        } else {
            "Verification cancelled by user.".into()
        });
        if let Some(PromptResponder::Auth(tx)) = prompts().take(pid) {
            let _ = tx.send(submit.then_some(answers));
        }
        Task::none()
    }

    pub(super) fn retry_connecting(&mut self) -> Task<Message> {
        // Retry is only offered after a failure; a second click while the
        // new attempt runs finds no error and does nothing.
        let retry = match &self.modal {
            Some(ManagerModal::Connecting(st)) if st.error.is_some() => Some(st.server_id.clone()),
            _ => None,
        };
        let Some(sid) = retry else {
            return Task::none();
        };
        let target = self.pending_connect.take().and_then(|p| {
            prompts().reject_attempt(p.attempt);
            p.cancel.cancel();
            p.target_window
        });
        self.begin_connect(sid, target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_connect_request_never_starts_a_second_session() {
        let live = [(1u8, "srv-a", false)];
        let dead = [(1u8, "srv-a", true)];
        // Double click, Retry while running, palette + card: all the same server.
        assert_eq!(
            decide_connect("srv-a", &[], Some("srv-a")),
            ConnectDecision::<u8>::AlreadyConnecting
        );
        assert_eq!(
            decide_connect("srv-a", &dead, Some("srv-a")),
            ConnectDecision::AlreadyConnecting
        );
        assert_eq!(
            decide_connect("srv-a", &live, None),
            ConnectDecision::Focus(1)
        );
        assert_eq!(
            decide_connect("srv-a", &dead, None),
            ConnectDecision::Reconnect(1)
        );
        assert_eq!(decide_connect("srv-b", &live, None), ConnectDecision::Start);
        // Another server's attempt does not block this one.
        assert_eq!(
            decide_connect("srv-b", &live, Some("srv-a")),
            ConnectDecision::Start
        );
    }

    #[test]
    fn cancelling_an_attempt_rejects_its_prompts_and_only_its_prompts() {
        let mut reg = PromptRegistry::default();
        let (hk_tx, mut hk_rx) = oneshot::channel::<bool>();
        let (auth_tx, mut auth_rx) = oneshot::channel::<Option<Vec<String>>>();
        let (other_tx, mut other_rx) = oneshot::channel::<bool>();
        let hk_id = reg.register(7, PromptResponder::HostKey(hk_tx));
        let auth_id = reg.register(7, PromptResponder::Auth(auth_tx));
        let other_id = reg.register(8, PromptResponder::HostKey(other_tx));
        assert_ne!(hk_id, auth_id);

        assert_eq!(reg.reject_attempt(7), 2);
        // The SSH layer hears "no" at once instead of waiting forever.
        assert_eq!(hk_rx.try_recv(), Ok(false));
        assert_eq!(auth_rx.try_recv(), Ok(None));
        // A late click on the old dialog finds nothing to accept.
        assert!(reg.take(hk_id).is_none());
        assert!(reg.take(auth_id).is_none());
        // The other attempt is untouched and can still be answered.
        assert!(other_rx.try_recv().is_err());
        match reg.take(other_id) {
            Some(PromptResponder::HostKey(tx)) => tx.send(true).expect("receiver alive"),
            _ => panic!("the other attempt's prompt should still be open"),
        }
        assert_eq!(other_rx.try_recv(), Ok(true));
        assert_eq!(reg.reject_attempt(7), 0);
    }
}
