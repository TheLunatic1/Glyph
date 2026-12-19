use crate::models::{
    AuthMethod, ConnectionConfig, HostKeyStatus, KnockProtocol, PortKnockStep, TelemetrySnapshot,
};
use crate::telemetry::{stat_command, TelemetryTracker};
use anyhow::{anyhow, Context, Result};
use futures::Future;
use russh::client::{self, AuthResult, DisconnectReason, KeyboardInteractiveAuthResponse};
use russh::keys::agent::client::AgentClient;
use russh::keys::{HashAlg, PrivateKey, PrivateKeyWithHashAlg};
use russh::{ChannelMsg, Disconnect, MethodKind, MethodSet};
use std::collections::HashMap;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, Mutex, Notify, Semaphore};
use tokio_util::sync::CancellationToken;

const MAX_CONCURRENT_EXEC: usize = 4;

/// Deadline used by [`SshSession::exec`] and [`ExecOptions::default`]: long enough for
/// ordinary administration commands, short enough that a command which never exits
/// (`tail -f`, something waiting on stdin) cannot hold an exec slot forever.
pub const DEFAULT_EXEC_TIMEOUT: Duration = Duration::from_secs(300);
/// Deadline for the short commands Glyph runs for its own features (OS detection,
/// telemetry, container queries, SFTP fallbacks).
pub const INTERNAL_EXEC_TIMEOUT: Duration = Duration::from_secs(30);
/// Default cap on captured output (stdout + stderr) of one remote command.
pub const DEFAULT_EXEC_MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
const INTERNAL_EXEC_MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
/// How long to keep waiting for the exit status / channel close after the server sent EOF.
const EXEC_CLOSE_GRACE: Duration = Duration::from_secs(5);

const SESSION_CHANNEL_OPEN_TIMEOUT: Duration = Duration::from_secs(20);
/// A direct-tcpip open only returns once the server finished (or gave up) its own TCP
/// connect, so an unreachable target would otherwise keep the caller waiting for minutes.
pub(crate) const DIRECT_TCPIP_OPEN_TIMEOUT: Duration = Duration::from_secs(30);

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const ZEROTIER_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
/// How long an unanswered host-key prompt is kept open. This is separate from the
/// handshake timeout, which does not run while a prompt is waiting for the user.
pub const HOST_KEY_PROMPT_TIMEOUT: Duration = Duration::from_secs(600);
/// How long an unanswered keyboard-interactive prompt is kept open.
pub const AUTH_PROMPT_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_KEYBOARD_INTERACTIVE_ROUNDS: usize = 8;

#[derive(Debug)]
pub struct HostKeyPrompt {
    pub host: String,
    pub port: u16,
    pub algorithm: String,
    pub fingerprint_sha256: String,
    pub mismatch_expected: Option<String>,
    pub responder: oneshot::Sender<bool>,
}

/// One question the server asked during keyboard-interactive authentication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthPromptItem {
    /// Prompt text exactly as sent by the server, e.g. `"Verification code: "`.
    pub prompt: String,
    /// `false` means the answer is secret and must not be shown while typing.
    pub echo: bool,
}

/// A keyboard-interactive challenge (one-time code, Duo, PAM question) that only the user
/// can answer. Delivered on the channel given in [`ConnectPrompts::auth_prompt_tx`], the
/// same way [`HostKeyPrompt`] is delivered for host keys.
#[derive(Debug)]
pub struct AuthPrompt {
    pub host: String,
    pub port: u16,
    pub username: String,
    /// Optional title sent by the server (often empty).
    pub name: String,
    /// Optional instructions sent by the server (often empty).
    pub instructions: String,
    pub prompts: Vec<AuthPromptItem>,
    /// Reply with exactly one answer per entry of `prompts`, in order. Send `None`, or
    /// drop the sender, to cancel the login.
    pub responder: oneshot::Sender<Option<Vec<String>>>,
}

/// Channels through which a connection attempt asks the user questions.
pub struct ConnectPrompts {
    pub host_key_tx: mpsc::UnboundedSender<HostKeyPrompt>,
    /// When `None`, a server that asks for anything other than the stored password makes
    /// the connection fail with [`AuthChallengeError::NeedsUser`].
    pub auth_prompt_tx: Option<mpsc::UnboundedSender<AuthPrompt>>,
}

/// Why a keyboard-interactive challenge could not be answered. Carried inside the
/// `anyhow::Error` returned by connect; use `downcast_ref::<AuthChallengeError>()`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AuthChallengeError {
    #[error(
        "The server asked for additional verification ({}) and this connection has no way to ask you for it. Connect from the Glyph window or terminal client, which can prompt for one-time codes.",
        describe_prompts(.prompts)
    )]
    NeedsUser { prompts: Vec<String> },
    #[error("The verification prompt from the server was cancelled.")]
    Cancelled,
    #[error("The verification prompt from the server was not answered within {} minutes.", .0.as_secs() / 60)]
    TimedOut(Duration),
}

fn describe_prompts(prompts: &[String]) -> String {
    let shown: Vec<String> = prompts
        .iter()
        .map(|p| format!("\"{}\"", p.trim().trim_end_matches(':').trim()))
        .collect();
    if shown.is_empty() {
        "no prompt text".to_string()
    } else {
        shown.join(", ")
    }
}

#[derive(Debug, Clone)]
pub enum ShellEvent {
    Data { tab_id: String, bytes: Vec<u8> },
    Closed { tab_id: String },
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum SessionEvent {
    Status(String),
    Stats(TelemetrySnapshot),
    /// The statistics poll produced nothing usable this round, and why. A
    /// later `Stats` means it works again. Without this a dashboard cannot
    /// tell "0%" from "no reading".
    StatsUnavailable(String),
    Shell(ShellEvent),
    Disconnected(String),
}

#[derive(Debug, Clone)]
pub struct TrustedHostRecord {
    pub host: String,
    pub port: u16,
    pub algorithm: String,
    pub fingerprint_sha256: String,
}

/// How a remote command is run by [`SshSession::exec_with`].
#[derive(Debug, Clone)]
pub struct ExecOptions {
    /// Total time allowed, including waiting for a free exec slot. `None` disables the
    /// deadline; only do that together with `cancel`.
    pub timeout: Option<Duration>,
    /// Cap on captured stdout + stderr. When it is reached the command is stopped and
    /// [`ExecOutput::truncated`] is set.
    pub max_output_bytes: usize,
    /// Cancelling this token stops the command and returns [`ExecError::Cancelled`].
    pub cancel: Option<CancellationToken>,
    /// Interleave stderr into `stdout` in arrival order (like `2>&1`), leaving
    /// [`ExecOutput::stderr`] empty.
    pub merge_stderr: bool,
}

impl Default for ExecOptions {
    fn default() -> Self {
        Self {
            timeout: Some(DEFAULT_EXEC_TIMEOUT),
            max_output_bytes: DEFAULT_EXEC_MAX_OUTPUT_BYTES,
            cancel: None,
            merge_stderr: false,
        }
    }
}

impl ExecOptions {
    /// Limits for the short commands Glyph issues for its own features.
    pub fn internal() -> Self {
        Self {
            timeout: Some(INTERNAL_EXEC_TIMEOUT),
            max_output_bytes: INTERNAL_EXEC_MAX_OUTPUT_BYTES,
            cancel: None,
            merge_stderr: false,
        }
    }

    pub fn with_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_max_output_bytes(mut self, max_output_bytes: usize) -> Self {
        self.max_output_bytes = max_output_bytes;
        self
    }

    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    pub fn merged(mut self) -> Self {
        self.merge_stderr = true;
        self
    }
}

/// Result of a remote command that ran to completion (or was stopped at the output cap).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecOutput {
    pub stdout: String,
    pub stderr: String,
    /// Exit code reported by the server. `None` if the command was killed by a signal,
    /// stopped at the output cap, or the server closed the channel without reporting one.
    pub exit_status: Option<u32>,
    /// Signal name (e.g. `"KILL"`) if the server reported that a signal ended the command.
    pub exit_signal: Option<String>,
    /// Output reached [`ExecOptions::max_output_bytes`]; the command was stopped and the
    /// captured output is incomplete.
    pub truncated: bool,
}

impl ExecOutput {
    /// `true` only when the server reported exit code 0 and the output is complete.
    pub fn success(&self) -> bool {
        self.exit_status == Some(0) && !self.truncated
    }

    /// One-line explanation of why the command did not succeed, preferring what the
    /// command itself printed on stderr.
    pub fn failure_message(&self) -> String {
        let detail = [self.stderr.trim(), self.stdout.trim()]
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or("");
        let cause = if self.truncated {
            "output limit reached; command stopped".to_string()
        } else if let Some(sig) = &self.exit_signal {
            format!("killed by signal {sig}")
        } else {
            match self.exit_status {
                Some(code) => format!("exit status {code}"),
                None => "the server reported no exit status".to_string(),
            }
        };
        if detail.is_empty() {
            cause
        } else {
            format!("{detail} ({cause})")
        }
    }

    /// Turn a non-zero exit, signal, missing status or truncated output into an error.
    pub fn into_checked(self, what: &str) -> Result<Self> {
        if self.success() {
            Ok(self)
        } else {
            Err(anyhow!("{what} failed: {}", self.failure_message()))
        }
    }
}

/// A remote command that was stopped before it finished. Carried inside the
/// `anyhow::Error` from the exec functions; use `downcast_ref::<ExecError>()` to reach the
/// output captured so far.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ExecError {
    #[error("Remote command timed out after {} s and was stopped", .timeout.as_secs_f32())]
    TimedOut {
        timeout: Duration,
        partial: ExecOutput,
    },
    #[error("Remote command was cancelled")]
    Cancelled { partial: ExecOutput },
}

#[derive(Clone)]
pub struct ShellHandle {
    cmd_tx: mpsc::UnboundedSender<ShellCmd>,
}

enum ShellCmd {
    Data(Vec<u8>),
    Resize(u32, u32),
    Close,
}

impl ShellHandle {
    pub fn write(&self, bytes: Vec<u8>) {
        let _ = self.cmd_tx.send(ShellCmd::Data(bytes));
    }

    pub fn resize(&self, cols: u32, rows: u32) {
        let _ = self.cmd_tx.send(ShellCmd::Resize(cols, rows));
    }

    pub fn close(&self) {
        let _ = self.cmd_tx.send(ShellCmd::Close);
    }
}

/// Optional flow control for shell output, for consumers that render it.
///
/// Shell output is delivered on an unbounded channel, so a command that prints faster
/// than the consumer can process it would otherwise queue in memory without limit. A
/// shell opened with [`SshSession::open_shell_gated`] stops reading from the SSH channel
/// once `limit_bytes` of output are waiting, which makes the server slow the command
/// down, and resumes when the consumer reports progress with [`OutputGate::ack`].
/// Keystrokes and resizes are still sent while reading is paused.
#[derive(Clone)]
pub struct OutputGate {
    inner: Arc<OutputGateInner>,
}

struct OutputGateInner {
    pending: AtomicUsize,
    limit: usize,
    resumed: Notify,
}

impl OutputGate {
    pub fn new(limit_bytes: usize) -> Self {
        Self {
            inner: Arc::new(OutputGateInner {
                pending: AtomicUsize::new(0),
                limit: limit_bytes.max(1),
                resumed: Notify::new(),
            }),
        }
    }

    /// The consumer has finished with `bytes` bytes of output it received.
    pub fn ack(&self, bytes: usize) {
        // A compare-exchange loop rather than `fetch_update`, which is
        // deprecated (renamed `try_update`) in newer toolchains.
        let pending = &self.inner.pending;
        let mut current = pending.load(Ordering::SeqCst);
        loop {
            let next = current.saturating_sub(bytes);
            match pending.compare_exchange_weak(current, next, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
        self.inner.resumed.notify_waiters();
    }

    /// Bytes delivered to the consumer that it has not acknowledged yet.
    pub fn pending_bytes(&self) -> usize {
        self.inner.pending.load(Ordering::SeqCst)
    }

    pub fn is_full(&self) -> bool {
        self.pending_bytes() >= self.inner.limit
    }

    fn add(&self, bytes: usize) {
        self.inner.pending.fetch_add(bytes, Ordering::SeqCst);
    }

    /// Resolves once the consumer has acknowledged enough output to read more.
    async fn wait_for_room(&self) {
        loop {
            let resumed = self.inner.resumed.notified();
            tokio::pin!(resumed);
            // Register before checking, so an `ack` between the check and the await
            // is not missed.
            resumed.as_mut().enable();
            if !self.is_full() {
                return;
            }
            resumed.await;
        }
    }
}

/// Shared between a connection attempt and its handler so the handshake deadline can be
/// suspended while the user is looking at a host-key prompt.
#[derive(Default)]
struct HandshakeClock {
    prompt_open: AtomicBool,
    prompt_expired: AtomicBool,
}

pub struct GlyphHandler {
    host: String,
    port: u16,
    known_hosts: Arc<HashMap<String, String>>,
    host_key_tx: mpsc::UnboundedSender<HostKeyPrompt>,
    newly_trusted: Arc<Mutex<Vec<TrustedHostRecord>>>,
    disconnect_tx: Option<mpsc::UnboundedSender<SessionEvent>>,
    intentional_close: Arc<AtomicBool>,
    remote_tunnels: Arc<Mutex<HashMap<u16, crate::tunnels::RemoteTunnelTarget>>>,
    forward_agent: bool,
    /// Cancelled when the transport ends for any reason (target session only).
    closed: Option<CancellationToken>,
    clock: Arc<HandshakeClock>,
}

impl client::Handler for GlyphHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> std::result::Result<bool, Self::Error> {
        let pk = server_public_key.public_key();
        let fp = pk.fingerprint(HashAlg::Sha256).to_string();
        let alg = pk.algorithm().to_string();
        let key = format!("{}:{}", self.host, self.port);

        let status = match self.known_hosts.get(&key) {
            None => HostKeyStatus::Unknown,
            Some(expected) if expected == &fp => HostKeyStatus::Trusted,
            Some(expected) => HostKeyStatus::Mismatch {
                expected: expected.clone(),
                actual: fp.clone(),
            },
        };

        if status == HostKeyStatus::Trusted {
            return Ok(true);
        }

        let mismatch_expected = match status {
            HostKeyStatus::Mismatch { expected, .. } => Some(expected),
            _ => None,
        };

        let (resp_tx, resp_rx) = oneshot::channel();
        let prompt = HostKeyPrompt {
            host: self.host.clone(),
            port: self.port,
            algorithm: alg.clone(),
            fingerprint_sha256: fp.clone(),
            mismatch_expected,
            responder: resp_tx,
        };

        if self.host_key_tx.send(prompt).is_err() {
            return Ok(false);
        }

        self.clock.prompt_open.store(true, Ordering::SeqCst);
        let answer = tokio::time::timeout(HOST_KEY_PROMPT_TIMEOUT, resp_rx).await;
        self.clock.prompt_open.store(false, Ordering::SeqCst);
        let accepted = match answer {
            Ok(reply) => reply.unwrap_or(false),
            Err(_) => {
                self.clock.prompt_expired.store(true, Ordering::SeqCst);
                false
            }
        };
        if accepted {
            self.newly_trusted.lock().await.push(TrustedHostRecord {
                host: self.host.clone(),
                port: self.port,
                algorithm: alg,
                fingerprint_sha256: fp,
            });
        }
        Ok(accepted)
    }

    async fn disconnected(
        &mut self,
        reason: DisconnectReason<Self::Error>,
    ) -> std::result::Result<(), Self::Error> {
        if let Some(closed) = &self.closed {
            closed.cancel();
        }
        if !self.intentional_close.load(Ordering::SeqCst) {
            if let Some(tx) = &self.disconnect_tx {
                let msg = match &reason {
                    DisconnectReason::ReceivedDisconnect(info) => {
                        if info.message.is_empty() {
                            "Connection closed by remote server.".to_string()
                        } else {
                            format!("Disconnected: {}", info.message)
                        }
                    }
                    DisconnectReason::Error(e) => format!("Connection was lost: {e}"),
                };
                let _ = tx.send(SessionEvent::Disconnected(msg));
            }
        }
        match reason {
            DisconnectReason::ReceivedDisconnect(_) => Ok(()),
            DisconnectReason::Error(e) => Err(e),
        }
    }

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: russh::Channel<russh::client::Msg>,
        _connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: russh::client::ChannelOpenHandle,
        _session: &mut russh::client::Session,
    ) -> std::result::Result<(), Self::Error> {
        let target = {
            let guard = self.remote_tunnels.lock().await;
            guard.get(&(connected_port as u16)).cloned()
        };
        let Some(target) = target else {
            reply
                .reject(russh::ChannelOpenFailure::AdministrativelyProhibited)
                .await;
            return Ok(());
        };
        reply.accept().await;
        tokio::spawn(async move {
            if let Ok(mut local) =
                tokio::net::TcpStream::connect((target.local_host.as_str(), target.local_port))
                    .await
            {
                let mut ssh_stream = channel.into_stream();
                let _ = tokio::io::copy_bidirectional(&mut ssh_stream, &mut local).await;
            }
        });
        Ok(())
    }

    async fn server_channel_open_agent_forward(
        &mut self,
        channel: russh::Channel<russh::client::Msg>,
        reply: russh::client::ChannelOpenHandle,
        _session: &mut russh::client::Session,
    ) -> std::result::Result<(), Self::Error> {
        if !self.forward_agent {
            reply
                .reject(russh::ChannelOpenFailure::AdministrativelyProhibited)
                .await;
            return Ok(());
        }

        #[cfg(windows)]
        let agent_res = tokio::net::windows::named_pipe::ClientOptions::new()
            .open(r"\\.\pipe\openssh-ssh-agent");
        #[cfg(unix)]
        let agent_res = match std::env::var("SSH_AUTH_SOCK") {
            Ok(sock_path) if !sock_path.trim().is_empty() => {
                tokio::net::UnixStream::connect(sock_path).await
            }
            _ => Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "SSH_AUTH_SOCK not set",
            )),
        };

        let Ok(mut agent_stream) = agent_res else {
            reply.reject(russh::ChannelOpenFailure::ConnectFailed).await;
            return Ok(());
        };

        reply.accept().await;
        tokio::spawn(async move {
            let mut ssh_stream = channel.into_stream();
            let _ = tokio::io::copy_bidirectional(&mut ssh_stream, &mut agent_stream).await;
        });
        Ok(())
    }
}

pub(crate) type SharedHandle = Arc<client::Handle<GlyphHandler>>;

#[derive(Clone)]
pub struct SshSession {
    pub(crate) inner: Arc<SshSessionInner>,
}

pub(crate) struct SshSessionInner {
    /// Guarded by a plain lock that is only ever held long enough to clone the `Arc`, so
    /// a slow channel open on one task never blocks another task (or `disconnect`).
    handle: RwLock<Option<SharedHandle>>,
    /// Cancelled when the session ends for any reason: explicit disconnect, transport
    /// loss, or the last `SshSession` clone being dropped. Tunnel listeners and the stat
    /// poller stop on it.
    pub(crate) closed: CancellationToken,
    exec_sem: Arc<Semaphore>,
    shells: Mutex<HashMap<String, ShellHandle>>,
    stat_abort: Mutex<Option<tokio::task::JoinHandle<()>>>,
    intentional_close: Arc<AtomicBool>,
    pub(crate) sftp: Mutex<Option<Arc<russh_sftp::client::SftpSession>>>,
    pub(crate) tunnels: Mutex<HashMap<String, crate::tunnels::ActiveTunnel>>,
    pub(crate) remote_tunnels: Arc<Mutex<HashMap<u16, crate::tunnels::RemoteTunnelTarget>>>,
    forward_agent: bool,
    env_vars: Vec<(String, String)>,
}

impl SshSessionInner {
    pub(crate) fn handle(&self) -> Result<SharedHandle> {
        self.handle
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| anyhow!("Not connected"))
    }

    fn take_handle(&self) -> Option<SharedHandle> {
        self.handle
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// Stop everything that lives on this machine and depends on the transport: tunnel
    /// listeners (freeing their local ports), remote-forward routing and the stat poller.
    async fn teardown_local(&self) {
        if let Some(h) = self.stat_abort.lock().await.take() {
            h.abort();
        }
        let active: Vec<crate::tunnels::ActiveTunnel> = {
            let mut map = self.tunnels.lock().await;
            map.drain().map(|(_, v)| v).collect()
        };
        for t in active {
            t.cancel.cancel();
            if let Some(task) = t.task {
                task.abort();
            }
        }
        self.remote_tunnels.lock().await.clear();
    }
}

impl Drop for SshSessionInner {
    fn drop(&mut self) {
        // Listener tasks hold child tokens of `closed`, so this frees their ports even
        // when nobody called `disconnect()`.
        self.closed.cancel();
        if let Some(h) = self.stat_abort.get_mut().take() {
            h.abort();
        }
    }
}

pub struct ConnectOutcome {
    pub session: SshSession,
    pub os: Option<String>,
    pub newly_trusted_hosts: Vec<TrustedHostRecord>,
}

/// Everything a connection attempt shares across its ProxyJump hops.
#[derive(Clone)]
struct ConnectCtx {
    known_hosts: Arc<HashMap<String, String>>,
    newly_trusted: Arc<Mutex<Vec<TrustedHostRecord>>>,
    intentional_close: Arc<AtomicBool>,
    event_tx: mpsc::UnboundedSender<SessionEvent>,
    host_key_tx: mpsc::UnboundedSender<HostKeyPrompt>,
    auth_prompt_tx: Option<mpsc::UnboundedSender<AuthPrompt>>,
}

/// State that only the final hop (the session the caller gets back) owns.
struct TargetParts {
    remote_tunnels: Arc<Mutex<HashMap<u16, crate::tunnels::RemoteTunnelTarget>>>,
    closed: CancellationToken,
}

impl SshSession {
    /// Connect without a keyboard-interactive prompt channel. Servers that only ask for
    /// the stored password still work; a server that asks for a one-time code makes this
    /// fail with [`AuthChallengeError::NeedsUser`]. Use [`SshSession::connect_with`] to
    /// let the user answer such prompts.
    pub async fn connect(
        config: ConnectionConfig,
        known_hosts: HashMap<String, String>,
        event_tx: mpsc::UnboundedSender<SessionEvent>,
        host_key_tx: mpsc::UnboundedSender<HostKeyPrompt>,
    ) -> Result<ConnectOutcome> {
        Self::connect_with(
            config,
            known_hosts,
            event_tx,
            ConnectPrompts {
                host_key_tx,
                auth_prompt_tx: None,
            },
        )
        .await
    }

    pub async fn connect_with(
        config: ConnectionConfig,
        known_hosts: HashMap<String, String>,
        event_tx: mpsc::UnboundedSender<SessionEvent>,
        prompts: ConnectPrompts,
    ) -> Result<ConnectOutcome> {
        let newly_trusted = Arc::new(Mutex::new(Vec::new()));
        let intentional_close = Arc::new(AtomicBool::new(false));
        let remote_tunnels = Arc::new(Mutex::new(HashMap::new()));
        let closed = CancellationToken::new();

        let ctx = ConnectCtx {
            known_hosts: Arc::new(known_hosts),
            newly_trusted: Arc::clone(&newly_trusted),
            intentional_close: Arc::clone(&intentional_close),
            event_tx: event_tx.clone(),
            host_key_tx: prompts.host_key_tx,
            auth_prompt_tx: prompts.auth_prompt_tx,
        };

        let handle = connect_recursive(
            &config,
            ctx,
            Some(TargetParts {
                remote_tunnels: Arc::clone(&remote_tunnels),
                closed: closed.clone(),
            }),
        )
        .await?;

        let inner = Arc::new(SshSessionInner {
            handle: RwLock::new(Some(Arc::new(handle))),
            closed: closed.clone(),
            exec_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_EXEC)),
            shells: Mutex::new(HashMap::new()),
            stat_abort: Mutex::new(None),
            intentional_close,
            sftp: Mutex::new(None),
            tunnels: Mutex::new(HashMap::new()),
            remote_tunnels,
            forward_agent: config.forward_agent,
            env_vars: config.env_vars,
        });

        // When the transport ends without `disconnect()` being called (network drop,
        // server restart), forget the tunnels so their ports can be bound again.
        let weak = Arc::downgrade(&inner);
        tokio::spawn(async move {
            closed.cancelled().await;
            if let Some(inner) = weak.upgrade() {
                inner.teardown_local().await;
            }
        });

        let session = SshSession { inner };

        let _ = event_tx.send(SessionEvent::Status("Detecting remote OS...".to_string()));
        let os = session.detect_os().await;

        let trusted_records = newly_trusted.lock().await.clone();

        Ok(ConnectOutcome {
            session,
            os,
            newly_trusted_hosts: trusted_records,
        })
    }

    pub fn start_stat_polling(&self, event_tx: mpsc::UnboundedSender<SessionEvent>) {
        let session = self.clone();
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            let mut prev = inner.stat_abort.lock().await;
            if let Some(old) = prev.take() {
                old.abort();
            }
            let closed = inner.closed.clone();
            let handle = tokio::spawn(async move {
                let mut tracker = TelemetryTracker::new();
                let mut ticker = tokio::time::interval(Duration::from_secs(3));
                loop {
                    tokio::select! {
                        _ = closed.cancelled() => break,
                        _ = ticker.tick() => {}
                    }
                    if !session.is_connected().await {
                        break;
                    }
                    let event = match session.telemetry_raw().await {
                        // None of the sections the parser reads came back:
                        // parsing it would report an idle machine at 0%.
                        Ok(raw) if crate::telemetry::telemetry_unsupported(&raw) => {
                            SessionEvent::StatsUnavailable(
                                "This server did not return the Linux statistics the dashboard \
                                 reads (top, free, /proc/stat)."
                                    .to_string(),
                            )
                        }
                        Ok(raw) => SessionEvent::Stats(tracker.parse(&raw)),
                        Err(e) => SessionEvent::StatsUnavailable(format!(
                            "The statistics command failed: {e}"
                        )),
                    };
                    if event_tx.send(event).is_err() {
                        break;
                    }
                }
            });
            *prev = Some(handle);
        });
    }

    pub async fn is_connected(&self) -> bool {
        self.inner.handle().is_ok_and(|h| !h.is_closed())
    }

    /// Resolves when the session has ended for any reason (explicit disconnect, network
    /// loss, server-side close). A UI can await this to switch a window into a
    /// "disconnected" state and offer to reconnect.
    pub async fn wait_closed(&self) {
        self.inner.closed.cancelled().await;
    }

    /// A token that is cancelled when the session ends. Cancelling the returned token
    /// does not affect the session.
    pub fn closed_token(&self) -> CancellationToken {
        self.inner.closed.child_token()
    }

    pub(crate) async fn open_session_channel(
        &self,
        purpose: &str,
    ) -> Result<russh::Channel<client::Msg>> {
        let handle = self.inner.handle()?;
        tokio::time::timeout(SESSION_CHANNEL_OPEN_TIMEOUT, handle.channel_open_session())
            .await
            .map_err(|_| anyhow!("Timed out opening {purpose}"))?
            .with_context(|| format!("Failed to open {purpose}"))
    }

    /// Run a command and return its output with stderr interleaved, as a terminal would
    /// show it. The exit status is not checked: a failing command still returns `Ok`.
    /// Bounded by [`DEFAULT_EXEC_TIMEOUT`] and [`DEFAULT_EXEC_MAX_OUTPUT_BYTES`]; use
    /// [`SshSession::exec_with`] for the exit status, separate streams, other limits or
    /// cancellation.
    pub async fn exec(&self, command: &str) -> Result<String> {
        let opts = ExecOptions::default().merged();
        let limit = opts.max_output_bytes;
        let out = self.exec_with(command, opts).await?;
        let mut text = out.stdout;
        if out.truncated {
            text.push_str(&format!(
                "\n[glyph: output truncated after {limit} bytes; command stopped]\n"
            ));
        }
        Ok(text)
    }

    /// Run a command and fail unless it exits with status 0. On failure the error message
    /// is the command's stderr (or stdout) plus the exit status.
    pub async fn exec_checked(&self, command: &str, opts: ExecOptions) -> Result<ExecOutput> {
        self.exec_with(command, opts)
            .await?
            .into_checked("Remote command")
    }

    /// Run a command with explicit limits and return stdout, stderr and the exit status.
    ///
    /// Errors: the channel could not be opened, the server refused the request, the
    /// deadline passed ([`ExecError::TimedOut`]) or the caller cancelled
    /// ([`ExecError::Cancelled`]). In the last two cases the remote command is sent
    /// `SIGTERM` and its channel is closed. A command that merely exits non-zero is `Ok`;
    /// check [`ExecOutput::success`].
    pub async fn exec_with(&self, command: &str, opts: ExecOptions) -> Result<ExecOutput> {
        enum Stop {
            Finished(Result<()>),
            TimedOut,
            Cancelled,
        }

        let mut state = ExecState::new(opts.max_output_bytes, opts.merge_stderr);
        let mut channel_slot = None;
        let stop = {
            let run = self.exec_collect(command, &mut channel_slot, &mut state);
            tokio::pin!(run);
            let deadline = async {
                match opts.timeout {
                    Some(t) => tokio::time::sleep(t).await,
                    None => std::future::pending().await,
                }
            };
            let cancelled = async {
                match &opts.cancel {
                    Some(token) => token.cancelled().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                res = &mut run => Stop::Finished(res),
                _ = deadline => Stop::TimedOut,
                _ = cancelled => Stop::Cancelled,
            }
        };

        let finished_cleanly = matches!(stop, Stop::Finished(Ok(()))) && !state.truncated;
        if let Some(channel) = channel_slot.take() {
            // Best effort, and bounded: a stuck transport must not turn a timeout into a hang.
            let _ = tokio::time::timeout(Duration::from_secs(2), async {
                if !finished_cleanly {
                    let _ = channel.signal(russh::Sig::TERM).await;
                }
                let _ = channel.close().await;
            })
            .await;
        }

        match stop {
            Stop::Finished(res) => {
                res?;
                Ok(state.into_output())
            }
            Stop::TimedOut => Err(ExecError::TimedOut {
                timeout: opts.timeout.unwrap_or_default(),
                partial: state.into_output(),
            }
            .into()),
            Stop::Cancelled => Err(ExecError::Cancelled {
                partial: state.into_output(),
            }
            .into()),
        }
    }

    async fn exec_collect(
        &self,
        command: &str,
        channel_slot: &mut Option<russh::Channel<client::Msg>>,
        state: &mut ExecState,
    ) -> Result<()> {
        let _permit = self
            .inner
            .exec_sem
            .acquire()
            .await
            .map_err(|_| anyhow!("Session closed"))?;

        let channel = self.open_session_channel("SSH exec channel").await?;
        // Parked in the caller's slot so the channel can still be closed when this future
        // is dropped by a timeout or cancellation.
        let channel = channel_slot.insert(channel);
        channel
            .exec(true, command.as_bytes())
            .await
            .context("Failed to execute remote command")?;

        let mut eof = false;
        loop {
            let msg = if eof {
                match tokio::time::timeout(EXEC_CLOSE_GRACE, channel.wait()).await {
                    Ok(msg) => msg,
                    Err(_) => break,
                }
            } else {
                channel.wait().await
            };
            let Some(msg) = msg else { break };
            match msg {
                ChannelMsg::Data { data } => state.push(false, &data),
                ChannelMsg::ExtendedData { data, .. } => state.push(true, &data),
                ChannelMsg::ExitStatus { exit_status } => state.exit_status = Some(exit_status),
                ChannelMsg::ExitSignal { signal_name, .. } => {
                    state.exit_signal = Some(signal_label(&signal_name));
                }
                ChannelMsg::Failure if !state.started => {
                    return Err(anyhow!("The server refused to run the command"));
                }
                ChannelMsg::Success => state.started = true,
                ChannelMsg::Eof => eof = true,
                ChannelMsg::Close => break,
                _ => {}
            }
            if state.truncated {
                break;
            }
            // The exit status may arrive before or after EOF; wait for both so it is not lost.
            if eof && (state.exit_status.is_some() || state.exit_signal.is_some()) {
                break;
            }
        }
        Ok(())
    }

    /// Run Glyph's telemetry script and return its raw output for
    /// [`TelemetryTracker::parse`]. Runs through `sh` so it does not depend on the
    /// account's login shell, with the short internal deadline.
    pub async fn telemetry_raw(&self) -> Result<String> {
        let out = self
            .exec_with(&stat_command(), ExecOptions::internal())
            .await?;
        Ok(out.stdout)
    }

    pub async fn detect_os(&self) -> Option<String> {
        let script = concat!(
            r#"if [ -f /etc/openwrt_release ]; then echo openwrt; "#,
            r#"elif [ -f /etc/os-release ]; then grep "^ID=" /etc/os-release 2>/dev/null | head -1 | cut -d= -f2 | tr -d "\"'\r"; "#,
            r#"elif [ -f /etc/alpine-release ]; then echo alpine; "#,
            r#"elif [ -f /etc/gentoo-release ]; then echo gentoo; "#,
            r#"elif [ -f /etc/freebsd-version ] || uname -s 2>/dev/null | grep -qi freebsd; then echo freebsd; "#,
            r#"else uname -s 2>/dev/null | tr "[:upper:]" "[:lower:]"; fi 2>/dev/null"#,
        );
        match self
            .exec_with(&sh_wrap(script), ExecOptions::internal())
            .await
        {
            Ok(out) => out
                .stdout
                .lines()
                .next()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty()),
            Err(_) => None,
        }
    }

    pub async fn deploy_public_key(&self, public_key: &str) -> Result<()> {
        let trimmed = public_key.trim();
        if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
            return Err(anyhow!("Invalid OpenSSH public key"));
        }
        let escaped = trimmed.replace('\'', "'\\''");
        let cmd = format!(
            "mkdir -p ~/.ssh && chmod 700 ~/.ssh && touch ~/.ssh/authorized_keys && chmod 600 ~/.ssh/authorized_keys && (grep -qxF '{escaped}' ~/.ssh/authorized_keys || printf '%s\\n' '{escaped}' >> ~/.ssh/authorized_keys)"
        );
        self.exec_with(&cmd, ExecOptions::internal())
            .await?
            .into_checked("Installing the public key on the server")?;
        Ok(())
    }

    pub async fn open_shell(
        &self,
        tab_id: String,
        cols: u32,
        rows: u32,
        event_tx: mpsc::UnboundedSender<SessionEvent>,
    ) -> Result<ShellHandle> {
        self.open_shell_gated(tab_id, cols, rows, event_tx, None)
            .await
    }

    /// Like [`SshSession::open_shell`], but with `gate` the shell stops reading output
    /// while the gate is full. The consumer must call [`OutputGate::ack`] for every
    /// `ShellEvent::Data` it has processed, or the shell stalls.
    pub async fn open_shell_gated(
        &self,
        tab_id: String,
        cols: u32,
        rows: u32,
        event_tx: mpsc::UnboundedSender<SessionEvent>,
        gate: Option<OutputGate>,
    ) -> Result<ShellHandle> {
        let channel = self.open_session_channel("PTY session channel").await?;

        let (mut rx, tx) = channel.split();
        tx.request_pty(
            false,
            "xterm-256color",
            cols.max(10),
            rows.max(4),
            0,
            0,
            &[],
        )
        .await
        .context("PTY allocation failed")?;
        for (k, v) in &self.inner.env_vars {
            let _ = tx.set_env(false, k.as_str(), v.as_str()).await;
        }
        if self.inner.forward_agent {
            let _ = tx.agent_forward(false).await;
        }
        tx.request_shell(false)
            .await
            .context("Failed to start remote shell")?;

        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<ShellCmd>();
        let shell_handle = ShellHandle { cmd_tx };

        {
            let mut shells = self.inner.shells.lock().await;
            if let Some(old) = shells.insert(tab_id.clone(), shell_handle.clone()) {
                old.close();
            }
        }

        let tab_read = tab_id.clone();
        let tx_read = event_tx.clone();
        let inner_weak = Arc::downgrade(&self.inner);

        // Writer + Reader coordinated task
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    cmd = cmd_rx.recv() => {
                        match cmd {
                            Some(ShellCmd::Data(bytes)) => {
                                if tx.data_bytes(bytes).await.is_err() {
                                    break;
                                }
                            }
                            Some(ShellCmd::Resize(c, r)) => {
                                let _ = tx.window_change(c.max(10), r.max(4), 0, 0).await;
                            }
                            Some(ShellCmd::Close) | None => {
                                let _ = tx.eof().await;
                                let _ = tx.close().await;
                                break;
                            }
                        }
                    }
                    // Reading is paused while the consumer is behind; writes above still go out.
                    _ = async {
                        if let Some(g) = &gate {
                            g.wait_for_room().await;
                        }
                    }, if gate.as_ref().is_some_and(OutputGate::is_full) => {}
                    msg = rx.wait(), if !gate.as_ref().is_some_and(OutputGate::is_full) => {
                        match msg {
                            Some(ChannelMsg::Data { data }) => {
                                if let Some(g) = &gate {
                                    g.add(data.len());
                                }
                                let _ = tx_read.send(SessionEvent::Shell(ShellEvent::Data {
                                    tab_id: tab_read.clone(),
                                    bytes: data.to_vec(),
                                }));
                            }
                            Some(ChannelMsg::ExtendedData { data, .. }) => {
                                if let Some(g) = &gate {
                                    g.add(data.len());
                                }
                                let _ = tx_read.send(SessionEvent::Shell(ShellEvent::Data {
                                    tab_id: tab_read.clone(),
                                    bytes: data.to_vec(),
                                }));
                            }
                            Some(ChannelMsg::Close | ChannelMsg::Eof) | None => {
                                break;
                            }
                            _ => {}
                        }
                    }
                }
            }
            if let Some(inner) = inner_weak.upgrade() {
                inner.shells.lock().await.remove(&tab_read);
            }
            let _ = tx_read.send(SessionEvent::Shell(ShellEvent::Closed { tab_id: tab_read }));
        });

        Ok(shell_handle)
    }

    pub async fn open_direct_tcpip(
        &self,
        host: &str,
        port: u16,
    ) -> Result<impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static> {
        let handle = self.inner.handle()?;
        let ch = open_direct_tcpip_channel(&handle, host, port)
            .await
            .with_context(|| format!("SSH direct-tcpip failed to {host}:{port}"))?;
        Ok(ch.into_stream())
    }

    pub async fn close_shell(&self, tab_id: &str) {
        if let Some(shell) = self.inner.shells.lock().await.remove(tab_id) {
            shell.close();
        }
    }

    pub async fn disconnect(&self) {
        self.inner.intentional_close.store(true, Ordering::SeqCst);

        self.inner.teardown_local().await;

        if let Some(sftp) = self.inner.sftp.lock().await.take() {
            let _ = sftp.close().await;
        }

        let shells: Vec<ShellHandle> = {
            let mut map = self.inner.shells.lock().await;
            map.drain().map(|(_, v)| v).collect()
        };
        for sh in shells {
            sh.close();
        }

        if let Some(handle) = self.inner.take_handle() {
            let _ = handle
                .disconnect(Disconnect::ByApplication, "User disconnected", "en")
                .await;
        }
        self.inner.closed.cancel();
    }
}

struct ExecState {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit_status: Option<u32>,
    exit_signal: Option<String>,
    truncated: bool,
    started: bool,
    max_bytes: usize,
    merge_stderr: bool,
}

impl ExecState {
    fn new(max_bytes: usize, merge_stderr: bool) -> Self {
        Self {
            stdout: Vec::new(),
            stderr: Vec::new(),
            exit_status: None,
            exit_signal: None,
            truncated: false,
            started: false,
            max_bytes,
            merge_stderr,
        }
    }

    fn push(&mut self, is_stderr: bool, data: &[u8]) {
        self.started = true;
        let room = self
            .max_bytes
            .saturating_sub(self.stdout.len() + self.stderr.len());
        let take = data.len().min(room);
        if take < data.len() {
            self.truncated = true;
        }
        let buf = if is_stderr && !self.merge_stderr {
            &mut self.stderr
        } else {
            &mut self.stdout
        };
        buf.extend_from_slice(&data[..take]);
    }

    fn into_output(self) -> ExecOutput {
        ExecOutput {
            stdout: String::from_utf8_lossy(&self.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&self.stderr).into_owned(),
            exit_status: self.exit_status,
            exit_signal: self.exit_signal,
            truncated: self.truncated,
        }
    }
}

fn signal_label(sig: &russh::Sig) -> String {
    match sig {
        russh::Sig::Custom(name) => name.clone(),
        other => format!("{other:?}"),
    }
}

/// Open a direct-tcpip channel with a deadline. Takes the handle by reference so callers
/// never hold a session-wide lock while the server is still connecting to the target.
pub(crate) async fn open_direct_tcpip_channel(
    handle: &client::Handle<GlyphHandler>,
    host: &str,
    port: u16,
) -> Result<russh::Channel<client::Msg>> {
    tokio::time::timeout(
        DIRECT_TCPIP_OPEN_TIMEOUT,
        handle.channel_open_direct_tcpip(host, port as u32, "127.0.0.1", 0),
    )
    .await
    .map_err(|_| {
        anyhow!(
            "no answer from the server within {} s",
            DIRECT_TCPIP_OPEN_TIMEOUT.as_secs()
        )
    })?
    .map_err(|e| anyhow!("{e}"))
}

pub(crate) fn posix_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Wrap a POSIX-sh script so it runs under `sh` whatever the account's login shell is
/// (the SSH server hands exec requests to the login shell, which may be fish or csh).
/// Scripts passed here must not contain `\\` or a backslash directly before a single
/// quote: fish treats those as escapes inside single quotes.
pub(crate) fn sh_wrap(script: &str) -> String {
    format!("sh -c {}", posix_quote(script))
}

/// Await `fut` for at most `budget`, not counting time during which a host-key prompt is
/// waiting for the user. Returns `None` on timeout.
async fn with_handshake_timeout<F: Future>(
    fut: F,
    budget: Duration,
    clock: &HandshakeClock,
) -> Option<F::Output> {
    const TICK: Duration = Duration::from_millis(200);
    tokio::pin!(fut);
    let mut used = Duration::ZERO;
    let mut last = tokio::time::Instant::now();
    loop {
        tokio::select! {
            out = &mut fut => return Some(out),
            _ = tokio::time::sleep(TICK) => {}
        }
        let now = tokio::time::Instant::now();
        if !clock.prompt_open.load(Ordering::SeqCst) {
            used += now - last;
        }
        last = now;
        if used >= budget {
            return None;
        }
    }
}

fn handshake_error(
    config: &ConnectionConfig,
    clock: &HandshakeClock,
    e: russh::Error,
) -> anyhow::Error {
    if clock.prompt_expired.load(Ordering::SeqCst) {
        anyhow!(
            "The host key prompt for {}:{} was not answered within {} minutes; connection aborted.",
            config.host,
            config.port,
            HOST_KEY_PROMPT_TIMEOUT.as_secs() / 60
        )
    } else {
        anyhow!("SSH connection failed: {e}")
    }
}

fn connect_recursive<'a>(
    config: &'a ConnectionConfig,
    ctx: ConnectCtx,
    target: Option<TargetParts>,
) -> Pin<Box<dyn Future<Output = Result<client::Handle<GlyphHandler>>> + Send + 'a>> {
    Box::pin(async move {
        let russh_cfg = Arc::new(client::Config {
            inactivity_timeout: Some(Duration::from_secs(300)),
            keepalive_interval: (config.keepalive_secs > 0)
                .then(|| Duration::from_secs(config.keepalive_secs as u64)),
            keepalive_max: 3,
            ..Default::default()
        });

        let event_tx = ctx.event_tx.clone();
        let auth_prompt_tx = ctx.auth_prompt_tx.clone();
        let is_target = target.is_some();
        let clock = Arc::new(HandshakeClock::default());
        let make_handler = {
            let ctx = ctx.clone();
            let clock = Arc::clone(&clock);
            move || {
                let (remote_tunnels, closed) = match target {
                    Some(parts) => (parts.remote_tunnels, Some(parts.closed)),
                    None => (Arc::new(Mutex::new(HashMap::new())), None),
                };
                GlyphHandler {
                    host: config.host.clone(),
                    port: config.port,
                    known_hosts: ctx.known_hosts,
                    host_key_tx: ctx.host_key_tx,
                    newly_trusted: ctx.newly_trusted,
                    disconnect_tx: is_target.then(|| ctx.event_tx.clone()),
                    intentional_close: ctx.intentional_close,
                    remote_tunnels,
                    forward_agent: is_target && config.forward_agent,
                    closed,
                    clock,
                }
            }
        };

        let mut handle = if let Some(jump_cfg) = &config.proxy_jump {
            let _ = event_tx.send(SessionEvent::Status(format!(
                "Connecting via ProxyJump {}@{}:{}...",
                jump_cfg.username, jump_cfg.host, jump_cfg.port
            )));
            let jump_handle = connect_recursive(jump_cfg, ctx.clone(), None).await?;

            let _ = event_tx.send(SessionEvent::Status(format!(
                "Opening forward channel through jump host to {}:{}...",
                config.host, config.port
            )));
            let channel = open_direct_tcpip_channel(&jump_handle, &config.host, config.port)
                .await
                .context("ProxyJump direct-tcpip failed")?;
            let stream = channel.into_stream();

            with_handshake_timeout(
                client::connect_stream(russh_cfg, stream, make_handler()),
                HANDSHAKE_TIMEOUT,
                &clock,
            )
            .await
            .ok_or_else(|| {
                anyhow!(
                    "SSH handshake timed out for {}:{}",
                    config.host,
                    config.port
                )
            })?
            .map_err(|e| handshake_error(config, &clock, e))?
        } else if !config.zerotier.trim().is_empty() {
            if !config.port_knock.is_empty() {
                crate::zerotier::perform_port_knock_over_zerotier(
                    &config.zerotier,
                    &config.host,
                    &config.port_knock,
                    Some(&event_tx),
                )
                .await?;
            }
            let stream = crate::zerotier::connect_tcp_stream(
                &config.zerotier,
                &config.host,
                config.port,
                Some(&event_tx),
            )
            .await?;
            let _ = event_tx.send(SessionEvent::Status(format!(
                "Establishing SSH handshake with {}:{} over ZeroTier...",
                config.host, config.port
            )));
            with_handshake_timeout(
                client::connect_stream(russh_cfg, stream, make_handler()),
                ZEROTIER_HANDSHAKE_TIMEOUT,
                &clock,
            )
            .await
            .ok_or_else(|| {
                anyhow!(
                    "SSH handshake timed out over ZeroTier for {}:{}",
                    config.host,
                    config.port
                )
            })?
            .map_err(|e| handshake_error(config, &clock, e))?
        } else {
            if !config.port_knock.is_empty() {
                perform_port_knock(&config.host, &config.port_knock, &event_tx).await;
            }
            let _ = event_tx.send(SessionEvent::Status(format!(
                "Initializing connection to {}:{}...",
                config.host, config.port
            )));
            let addr = format!("{}:{}", config.host, config.port);
            with_handshake_timeout(
                client::connect(russh_cfg, addr, make_handler()),
                HANDSHAKE_TIMEOUT,
                &clock,
            )
            .await
            .ok_or_else(|| anyhow!("Connection timed out to {}:{}", config.host, config.port))?
            .map_err(|e| handshake_error(config, &clock, e))?
        };

        let _ = event_tx.send(SessionEvent::Status(format!(
            "Authenticating as {}...",
            config.username
        )));
        authenticate_session(&mut handle, config, &event_tx, auth_prompt_tx.as_ref()).await?;
        Ok(handle)
    })
}

async fn perform_port_knock(
    host: &str,
    steps: &[PortKnockStep],
    event_tx: &mpsc::UnboundedSender<SessionEvent>,
) {
    let summary: String = steps
        .iter()
        .map(|s| format!("{}:{}", s.protocol, s.port))
        .collect::<Vec<_>>()
        .join(" -> ");
    let _ = event_tx.send(SessionEvent::Status(format!(
        "Port knocking {host} ({summary})..."
    )));

    for step in steps {
        match step.protocol {
            KnockProtocol::Tcp => {
                let _ = tokio::time::timeout(
                    Duration::from_millis(250),
                    tokio::net::TcpStream::connect((host, step.port)),
                )
                .await;
            }
            KnockProtocol::Udp => {
                if let Ok(sock) = tokio::net::UdpSocket::bind("0.0.0.0:0").await {
                    let _ = sock.send_to(b"glyph", (host, step.port)).await;
                }
            }
        }
        let delay = step.delay_ms.min(5000);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
    }
}

struct AuthCtx<'a> {
    config: &'a ConnectionConfig,
    auth_prompt_tx: Option<&'a mpsc::UnboundedSender<AuthPrompt>>,
    /// Keyboard-interactive is attempted at most once per connection so a wrong password
    /// is not replayed against the server's lockout counter.
    keyboard_interactive_tried: bool,
}

async fn authenticate_session(
    handle: &mut client::Handle<GlyphHandler>,
    config: &ConnectionConfig,
    event_tx: &mpsc::UnboundedSender<SessionEvent>,
    auth_prompt_tx: Option<&mpsc::UnboundedSender<AuthPrompt>>,
) -> Result<()> {
    let user = &config.username;
    let pass = config.passphrase.as_deref().filter(|s| !s.is_empty());
    let password = config.password.as_deref().filter(|p| !p.is_empty());
    let mut ctx = AuthCtx {
        config,
        auth_prompt_tx,
        keyboard_interactive_tried: false,
    };

    let mut skipped: Vec<String> = config.skipped_key.iter().cloned().collect();
    let keys = key_candidates(config);

    // 1. A password server signs in with its password, and an attached key is only a
    // fallback. Where the server does not take passwords the key goes first, so a server
    // that relies on its key does not log a failed password on every connection.
    let mut password_tried = false;
    let mut offer_keyboard_interactive = false;
    if let (AuthMethod::Password, Some(password), false) =
        (config.auth_method, password, keys.is_empty())
    {
        let offered = match handle.authenticate_none(user).await {
            Ok(AuthResult::Success) => return Ok(()),
            Ok(AuthResult::Failure {
                remaining_methods, ..
            }) => remaining_methods,
            Err(e) => return Err(anyhow!("Authentication error: {e}")),
        };
        if offered.is_empty() || offered.contains(&MethodKind::Password) {
            password_tried = true;
            match password_step(handle, user, password, event_tx).await? {
                PasswordStep::Accepted => return Ok(()),
                PasswordStep::Rejected {
                    keyboard_interactive,
                } => offer_keyboard_interactive = keyboard_interactive,
            }
        }
    }

    // 2. Attached keys. Only the key the server is set to use may end the login with an
    // error; any other one is skipped if it cannot be read.
    for candidate in &keys {
        let key = match load_key(candidate, pass, event_tx).await {
            Ok(key) => key,
            Err(e) if candidate.required => return Err(e),
            Err(e) => {
                log::info!("Skipping an attached SSH key that could not be used");
                let _ = event_tx.send(SessionEvent::Status(
                    "Skipping the attached SSH key: it could not be read.".to_string(),
                ));
                skipped.push(format!("The SSH key attached to it was skipped: {e}."));
                continue;
            }
        };
        if public_key_step(handle, &mut ctx, key).await? {
            return Ok(());
        }
    }

    // 3. SSH Agent (when requested or as candidate)
    if config.auth_method == AuthMethod::Agent {
        let _ = event_tx.send(SessionEvent::Status(
            "Querying local SSH Agent...".to_string(),
        ));
        if try_agent_auth(handle, user).await? {
            return Ok(());
        }
    }

    // 4. Password
    if let (Some(password), false) = (password, password_tried) {
        match password_step(handle, user, password, event_tx).await? {
            PasswordStep::Accepted => return Ok(()),
            PasswordStep::Rejected {
                keyboard_interactive,
            } => offer_keyboard_interactive = keyboard_interactive,
        }
    }
    // Keyboard-interactive fallback for PAM / challenge-response servers (password +
    // one-time code, or servers that only offer this method).
    if offer_keyboard_interactive && try_keyboard_interactive(handle, &mut ctx).await? {
        return Ok(());
    }

    // 5. Try SSH Agent as last-resort fallback if user didn't specify password/key
    if config.auth_method != AuthMethod::Agent
        && try_agent_auth(handle, user).await.unwrap_or(false)
    {
        return Ok(());
    }

    // 6. No stored password, but the caller can ask the user: let the server prompt.
    if password.is_none()
        && ctx.auth_prompt_tx.is_some()
        && try_keyboard_interactive(handle, &mut ctx).await?
    {
        return Ok(());
    }

    let mut message =
        "All configured authentication methods were rejected by the server.".to_string();
    for reason in skipped {
        message.push(' ');
        message.push_str(&reason);
    }
    Err(anyhow!(message))
}

enum PasswordStep {
    Accepted,
    Rejected {
        /// The server would take a keyboard-interactive login next.
        keyboard_interactive: bool,
    },
}

async fn password_step(
    handle: &mut client::Handle<GlyphHandler>,
    user: &str,
    password: &str,
    event_tx: &mpsc::UnboundedSender<SessionEvent>,
) -> Result<PasswordStep> {
    let _ = event_tx.send(SessionEvent::Status(
        "Authenticating with password...".to_string(),
    ));
    let res = handle
        .authenticate_password(user, password)
        .await
        .map_err(|e| anyhow!("Password auth error: {e}"))?;
    Ok(match res {
        AuthResult::Success => PasswordStep::Accepted,
        AuthResult::Failure {
            remaining_methods, ..
        } => PasswordStep::Rejected {
            keyboard_interactive: remaining_methods.is_empty()
                || remaining_methods.contains(&MethodKind::KeyboardInteractive),
        },
    })
}

enum KeySource<'a> {
    Vault(&'a str),
    /// A key file, or key text pasted into the path field.
    Path(&'a str),
}

struct KeyCandidate<'a> {
    source: KeySource<'a>,
    /// The server is set to sign in with this key, so a problem with it is an error.
    required: bool,
}

/// The attached keys in the order to try them, the one the server is set to use first.
fn key_candidates(config: &ConnectionConfig) -> Vec<KeyCandidate<'_>> {
    let vault = config.private_key_pem.as_deref();
    let path = config
        .private_key_path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty());
    let uses_vault_key = config.auth_method == AuthMethod::VaultKey;
    let uses_key_file = config.auth_method == AuthMethod::KeyFile;

    let mut out = Vec::with_capacity(2);
    if let Some(pem) = vault {
        out.push(KeyCandidate {
            source: KeySource::Vault(pem),
            required: uses_vault_key || (uses_key_file && path.is_none()),
        });
    }
    if let Some(path) = path {
        out.push(KeyCandidate {
            source: KeySource::Path(path),
            required: uses_key_file || (uses_vault_key && vault.is_none()),
        });
    }
    out.sort_by_key(|c| !c.required);
    out
}

async fn load_key(
    candidate: &KeyCandidate<'_>,
    passphrase: Option<&str>,
    event_tx: &mpsc::UnboundedSender<SessionEvent>,
) -> Result<PrivateKey> {
    let status = |text: String| {
        let _ = event_tx.send(SessionEvent::Status(text));
    };
    match candidate.source {
        KeySource::Vault(pem) => {
            status("Trying Vault SSH private key...".to_string());
            decode_private_key(pem, passphrase)
        }
        // Imported profiles sometimes carry the key text itself in this field. Use it
        // as a key, and never echo it into the status line or an error message.
        KeySource::Path(text) if looks_like_private_key_text(text) => {
            status("Trying SSH private key stored in the profile...".to_string());
            decode_private_key(text, passphrase)
        }
        KeySource::Path(path) => {
            status(format!("Loading SSH private key from {path}..."));
            let pem = tokio::fs::read_to_string(Path::new(path))
                .await
                .with_context(|| format!("Could not read private key at \"{path}\""))?;
            decode_private_key(&pem, passphrase)
        }
    }
}

/// Whether a private key (any format [`decode_private_key`] accepts) needs a passphrase.
/// Text that is not a recognisable key reports `false`; decoding it gives the real error.
pub fn private_key_is_encrypted(pem: &str) -> bool {
    let text = normalize_key_text(pem);
    if text.contains("-----BEGIN OPENSSH PRIVATE KEY-----") {
        return PrivateKey::from_openssh(&text).is_ok_and(|k| k.is_encrypted());
    }
    if text.starts_with("PuTTY-User-Key-File-") {
        return ppk_is_encrypted(&text);
    }
    text.contains("Proc-Type: 4,ENCRYPTED")
        || text.contains("-----BEGIN ENCRYPTED PRIVATE KEY-----")
}

fn ppk_is_encrypted(text: &str) -> bool {
    text.lines()
        .find_map(|l| l.strip_prefix("Encryption:"))
        .is_some_and(|v| v.trim() != "none")
}

/// Strip a byte-order mark, surrounding blank space and per-line indentation or trailing
/// spaces, which pasted keys often carry and the decoders reject.
fn normalize_key_text(pem: &str) -> String {
    pem.trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// `true` when a "key path" value is actually key material rather than a file name.
pub(crate) fn looks_like_private_key_text(value: &str) -> bool {
    value.contains("-----BEGIN ") || value.starts_with("PuTTY-User-Key-File-")
}

/// Decode a private key in any format Glyph accepts: OpenSSH (`BEGIN OPENSSH PRIVATE
/// KEY`), classic PEM as written by AWS, older `ssh-keygen` and `ssh-keygen -m PEM`
/// (`BEGIN RSA PRIVATE KEY`, `BEGIN EC PRIVATE KEY`), PKCS#8 (`BEGIN PRIVATE KEY`,
/// `BEGIN ENCRYPTED PRIVATE KEY`) and PuTTY `.ppk`. The returned key is decrypted.
pub fn decode_private_key(pem: &str, passphrase: Option<&str>) -> Result<PrivateKey> {
    let passphrase = passphrase.filter(|p| !p.is_empty());
    let normalized = normalize_key_text(pem);
    let text = normalized.as_str();
    let missing_passphrase =
        || anyhow!("Private key is passphrase-protected, but no passphrase was provided");
    let wrong_passphrase = || anyhow!("Incorrect passphrase for SSH private key");

    if text.contains("-----BEGIN OPENSSH PRIVATE KEY-----") {
        let key = PrivateKey::from_openssh(text)
            .map_err(|e| anyhow!("Invalid SSH private key format: {e}"))?;
        return if key.is_encrypted() {
            let pass = passphrase.ok_or_else(missing_passphrase)?;
            key.decrypt(pass).map_err(|_| wrong_passphrase())
        } else {
            Ok(key)
        };
    }

    if text.starts_with("PuTTY-User-Key-File-") {
        let encrypted = ppk_is_encrypted(text);
        if encrypted && passphrase.is_none() {
            return Err(missing_passphrase());
        }
        return russh::keys::decode_secret_key(text, passphrase).map_err(|e| {
            if encrypted {
                wrong_passphrase()
            } else {
                anyhow!("Invalid PuTTY private key: {e}")
            }
        });
    }

    let legacy_encrypted = text.contains("Proc-Type: 4,ENCRYPTED");
    let pkcs8_encrypted = text.contains("-----BEGIN ENCRYPTED PRIVATE KEY-----");
    if legacy_encrypted {
        let cipher = text
            .lines()
            .find_map(|l| l.strip_prefix("DEK-Info:"))
            .and_then(|v| v.split(',').next())
            .map(|c| c.trim().to_string())
            .unwrap_or_default();
        if cipher != "AES-128-CBC" {
            return Err(anyhow!(
                "This private key uses legacy PEM encryption ({}) that Glyph cannot read. Convert it once with: ssh-keygen -p -f <keyfile>",
                if cipher.is_empty() { "unknown cipher" } else { cipher.as_str() }
            ));
        }
    }
    if legacy_encrypted || pkcs8_encrypted {
        let pass = passphrase.ok_or_else(missing_passphrase)?;
        return russh::keys::decode_secret_key(text, Some(pass)).map_err(|_| wrong_passphrase());
    }

    if !text.contains("-----BEGIN ") {
        return Err(anyhow!(
            "Invalid SSH private key format: no private key header found (expected an OpenSSH, PEM, PKCS#8 or PuTTY key)"
        ));
    }
    // An unencrypted key must be decoded without a passphrase: the PKCS#8 decoder treats
    // any supplied passphrase as proof that the key is encrypted and then fails.
    russh::keys::decode_secret_key(text, None)
        .map_err(|e| anyhow!("Invalid SSH private key format: {e}"))
}

/// Offer a public key. Returns `Ok(true)` when the session is authenticated, including the
/// case where the server accepted the key and then required a second factor that was
/// completed here.
async fn public_key_step(
    handle: &mut client::Handle<GlyphHandler>,
    ctx: &mut AuthCtx<'_>,
    key: PrivateKey,
) -> Result<bool> {
    let user = ctx.config.username.as_str();
    let hash_alg = if matches!(key.algorithm(), russh::keys::Algorithm::Rsa { .. }) {
        handle
            .best_supported_rsa_hash()
            .await
            .ok()
            .flatten()
            .flatten()
    } else {
        None
    };

    let res = handle
        .authenticate_publickey(user, PrivateKeyWithHashAlg::new(Arc::new(key), hash_alg))
        .await
        .map_err(|e| anyhow!("Public key auth error: {e}"))?;
    match res {
        AuthResult::Success => Ok(true),
        AuthResult::Failure {
            remaining_methods,
            partial_success: true,
        } => continue_after_partial_success(handle, ctx, &remaining_methods).await,
        AuthResult::Failure { .. } => Ok(false),
    }
}

/// The server accepted one factor and wants another (`AuthenticationMethods
/// publickey,password` or `publickey,keyboard-interactive`).
async fn continue_after_partial_success(
    handle: &mut client::Handle<GlyphHandler>,
    ctx: &mut AuthCtx<'_>,
    remaining: &MethodSet,
) -> Result<bool> {
    let user = ctx.config.username.as_str();
    let mut remaining = remaining.clone();
    if remaining.contains(&MethodKind::Password) {
        if let Some(password) = ctx.config.password.as_deref().filter(|p| !p.is_empty()) {
            let res = handle
                .authenticate_password(user, password)
                .await
                .map_err(|e| anyhow!("Password auth error: {e}"))?;
            match res {
                AuthResult::Success => return Ok(true),
                AuthResult::Failure {
                    remaining_methods, ..
                } => remaining = remaining_methods,
            }
        }
    }
    if remaining.contains(&MethodKind::KeyboardInteractive) {
        return try_keyboard_interactive(handle, ctx).await;
    }
    Ok(false)
}

/// A prompt the stored account password is the right answer to. Anything asking for a
/// code, a token or a *new* password is not.
fn looks_like_password_prompt(item: &AuthPromptItem) -> bool {
    if item.echo {
        return false;
    }
    let p = item.prompt.to_lowercase();
    const NOT_THE_PASSWORD: &[&str] = &[
        "one-time",
        "one time",
        "otp",
        "verification",
        "code",
        "token",
        "passcode",
        "new ",
        "retype",
        "again",
        "confirm",
    ];
    p.contains("password") && !NOT_THE_PASSWORD.iter().any(|w| p.contains(w))
}

async fn try_keyboard_interactive(
    handle: &mut client::Handle<GlyphHandler>,
    ctx: &mut AuthCtx<'_>,
) -> Result<bool> {
    if ctx.keyboard_interactive_tried {
        return Ok(false);
    }
    ctx.keyboard_interactive_tried = true;

    let config = ctx.config;
    let user = config.username.as_str();
    let mut stored_password = config.password.as_deref().filter(|p| !p.is_empty());

    let mut resp = handle
        .authenticate_keyboard_interactive_start(user, None)
        .await
        .map_err(|e| anyhow!("Keyboard-interactive error: {e}"))?;
    for _ in 0..MAX_KEYBOARD_INTERACTIVE_ROUNDS {
        let (name, instructions, prompts) = match resp {
            KeyboardInteractiveAuthResponse::Success => return Ok(true),
            KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(false),
            KeyboardInteractiveAuthResponse::InfoRequest {
                name,
                instructions,
                prompts,
            } => (name, instructions, prompts),
        };
        let items: Vec<AuthPromptItem> = prompts
            .into_iter()
            .map(|p| AuthPromptItem {
                prompt: p.prompt,
                echo: p.echo,
            })
            .collect();

        // Fill in what the stored password can answer; everything else needs the user.
        let mut answers: Vec<Option<String>> = Vec::with_capacity(items.len());
        for item in &items {
            if looks_like_password_prompt(item) {
                // The password is given once. A server that asks for it again has
                // rejected it, and repeating it would only run up its lockout counter.
                answers.push(stored_password.take().map(str::to_string));
            } else {
                answers.push(None);
            }
        }
        let open: Vec<usize> = (0..items.len()).filter(|i| answers[*i].is_none()).collect();

        if !open.is_empty() {
            let asked: Vec<AuthPromptItem> = open.iter().map(|i| items[*i].clone()).collect();
            let Some(tx) = ctx.auth_prompt_tx else {
                if asked.iter().all(looks_like_password_prompt) {
                    // Only the password was asked for and it is unavailable or was
                    // already refused: an ordinary rejection.
                    return Ok(false);
                }
                return Err(AuthChallengeError::NeedsUser {
                    prompts: asked.into_iter().map(|a| a.prompt).collect(),
                }
                .into());
            };
            let (resp_tx, resp_rx) = oneshot::channel();
            let prompt = AuthPrompt {
                host: config.host.clone(),
                port: config.port,
                username: config.username.clone(),
                name,
                instructions,
                prompts: asked,
                responder: resp_tx,
            };
            if tx.send(prompt).is_err() {
                return Err(AuthChallengeError::Cancelled.into());
            }
            let replies = match tokio::time::timeout(AUTH_PROMPT_TIMEOUT, resp_rx).await {
                Err(_) => return Err(AuthChallengeError::TimedOut(AUTH_PROMPT_TIMEOUT).into()),
                Ok(Ok(Some(replies))) if replies.len() == open.len() => replies,
                Ok(_) => return Err(AuthChallengeError::Cancelled.into()),
            };
            for (slot, reply) in open.into_iter().zip(replies) {
                answers[slot] = Some(reply);
            }
        }

        let answers: Vec<String> = answers.into_iter().map(Option::unwrap_or_default).collect();
        resp = handle
            .authenticate_keyboard_interactive_respond(answers)
            .await
            .map_err(|e| anyhow!("Keyboard-interactive response error: {e}"))?;
    }
    Ok(false)
}

async fn try_agent_auth(handle: &mut client::Handle<GlyphHandler>, user: &str) -> Result<bool> {
    #[cfg(unix)]
    let mut agent = match AgentClient::connect_env().await {
        Ok(a) => a.dynamic(),
        Err(_) => return Ok(false),
    };

    #[cfg(windows)]
    let mut agent = match AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent").await {
        Ok(a) => a.dynamic(),
        Err(_) => match AgentClient::connect_pageant().await {
            Ok(p) => p.dynamic(),
            Err(_) => return Ok(false),
        },
    };

    let Ok(identities) = agent.request_identities().await else {
        return Ok(false);
    };

    for id in identities {
        if let russh::keys::agent::AgentIdentity::PublicKey { key, .. } = id {
            let hash_alg = if matches!(key.algorithm(), russh::keys::Algorithm::Rsa { .. }) {
                handle
                    .best_supported_rsa_hash()
                    .await
                    .ok()
                    .flatten()
                    .flatten()
            } else {
                None
            };
            if let Ok(res) = handle
                .authenticate_publickey_with(user, key, hash_alg, &mut agent)
                .await
            {
                if res.success() {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ssh_key::{getrandom::SysRng, rand_core::UnwrapErr, Algorithm, EcdsaCurve, LineEnding};

    // The classic-PEM fixtures below are public test vectors from the russh 0.65 test
    // suite (src/keys/mod.rs, src/keys/format/tests.rs) and RFC 8410; they protect nothing.

    /// PKCS#1, the format of AWS EC2 `.pem` downloads and `ssh-keygen -m PEM -t rsa`.
    const PKCS1_RSA: &str = "-----BEGIN RSA PRIVATE KEY-----
MIIEpQIBAAKCAQEAw/FG8YLVoXhsUVZcWaY7iZekMxQ2TAfSVh0LTnRuzsumeLhb
0fh4scIt4C4MLwpGe/u3vj290C28jLkOtysqnIpB4iBUrFNRmEz2YuvjOzkFE8Ju
0l1VrTZ9APhpLZvzT2N7YmTXcLz1yWopCe4KqTHczEP4lfkothxEoACXMaxezt5o
wIYfagDaaH6jXJgJk1SQ5VYrROVpDjjX8/Zg01H1faFQUikYx0M8EwL1fY5B80Hd
6DYSok8kUZGfkZT8HQ54DBgocjSs449CVqkVoQC1aDB+LZpMWovY15q7hFgfQmYD
qulbZRWDxxogS6ui/zUR2IpX7wpQMKKkBS1qdQIDAQABAoIBAQCodpcCKfS2gSzP
uapowY1KvP/FkskkEU18EDiaWWyzi1AzVn5LRo+udT6wEacUAoebLU5K2BaMF+aW
Lr1CKnDWaeA/JIDoMDJk+TaU0i5pyppc5LwXTXvOEpzi6rCzL/O++88nR4AbQ7sm
Uom6KdksotwtGvttJe0ktaUi058qaoFZbels5Fwk5bM5GHDdV6De8uQjSfYV813P
tM/6A5rRVBjC5uY0ocBHxPXkqAdHfJuVk0uApjLrbm6k0M2dg1X5oyhDOf7ZIzAg
QGPgvtsVZkQlyrD1OoCMPwzgULPXTe8SktaP9EGvKdMf5kQOqUstqfyx+E4OZa0A
T82weLjBAoGBAOUChhaLQShL3Vsml/Nuhhw5LsxU7Li34QWM6P5AH0HMtsSncH8X
ULYcUKGbCmmMkVb7GtsrHa4ozy0fjq0Iq9cgufolytlvC0t1vKRsOY6poC2MQgaZ
bqRa05IKwhZdHTr9SUwB/ngtVNWRzzbFKLkn2W5oCpQGStAKqz3LbKstAoGBANsJ
EyrXPbWbG+QWzerCIi6shQl+vzOd3cxqWyWJVaZglCXtlyySV2eKWRW7TcVvaXQr
Nzm/99GNnux3pUCY6szy+9eevjFLLHbd+knzCZWKTZiWZWr503h/ztfFwrMzhoAh
z4nukD/OETugPvtG01c2sxZb/F8LH9KORznhlSlpAoGBAJnqg1J9j3JU4tZTbwcG
fo5ThHeCkINp2owPc70GPbvMqf4sBzjz46QyDaM//9SGzFwocplhNhaKiQvrzMnR
LSVucnCEm/xdXLr/y6S6tEiFCwnx3aJv1uQRw2bBYkcDmBTAjVXPdUcyOHU+BYXr
Jv6ioMlKlel8/SUsNoFWypeVAoGAXhr3Bjf1xlm+0O9PRyZjQ0RR4DN5eHbB/XpQ
cL8hclsaK3V5tuek79JL1f9kOYhVeVi74G7uzTSYbCY3dJp+ftGCjDAirNEMaIGU
cEMgAgSqs/0h06VESwg2WRQZQ57GkbR1E2DQzuj9FG4TwSe700OoC9o3gqon4PHJ
/j9CM8kCgYEAtPJf3xaeqtbiVVzpPAGcuPyajTzU0QHPrXEl8zr/+iSK4Thc1K+c
b9sblB+ssEUQD5IQkhTWcsXdslINQeL77WhIMZ2vBAH8Hcin4jgcLmwUZfpfnnFs
QaChXiDsryJZwsRnruvMRX9nedtqHrgnIsJLTXjppIhGhq5Kg4RQfOU=
-----END RSA PRIVATE KEY-----
";

    /// PKCS#8 RSA (`ssh-keygen -m pkcs8 -t rsa`, `openssl genpkey`).
    const PKCS8_RSA: &str = "-----BEGIN PRIVATE KEY-----
MIIEvwIBADANBgkqhkiG9w0BAQEFAASCBKkwggSlAgEAAoIBAQDTwWfiCKHw/1F6
pvm6hZpFSjCVSu4Pp0/M4xT9Cec1+2uj/6uEE9Vh/UhlerkxVbrW/YaqjnlAiemZ
0RGN+sq7b8LxsgvOAo7gdBv13TLkKxNFiRbSy8S257uA9/K7G4Uw+NW22zoLSKCp
pdJOFzaYMIT/UX9EOq9hIIn4bS4nXJ4V5+aHBtMddHHDQPEDHBHuifpP2L4Wopzu
WoQoVtN9cwHSLh0Bd7uT+X9useIJrFzcsxVXwD2WGfR59Ue3rxRu6JqC46Klf55R
5NQ8OQ+7NHXjW5HO076W1GXcnhGKT5CGjglTdk5XxQkNZsz72cHu7RDaADdWAWnE
hSyH7flrAgMBAAECggEAbFdpCjn2eTJ4grOJ1AflTYxO3SOQN8wXxTFuHKUDehgg
E7GNFK99HnyTnPA0bmx5guQGEZ+BpCarsXpJbAYj0dC1wimhZo7igS6G272H+zua
yZoBZmrBQ/++bJbvxxGmjM7TsZHq2bkYEpR3zGKOGUHB2kvdPJB2CNC4JrXdxl7q
djjsr5f/SreDmHqcNBe1LcyWLSsuKTfwTKhsE1qEe6QA2uOpUuFrsdPoeYrfgapu
sK6qnpxvOTJHCN/9jjetrP2fGl78FMBYfXzjAyKSKzLvzOwMAmcHxy50RgUvezx7
A1RwMpB7VoV0MOpcAjlQ1T7YDH9avdPMzp0EZ24y+QKBgQD/MxDJjHu33w13MnIg
R4BrgXvrgL89Zde5tML2/U9C2LRvFjbBvgnYdqLsuqxDxGY/8XerrAkubi7Fx7QI
m2uvTOZF915UT/64T35zk8nAAFhzicCosVCnBEySvdwaaBKoj/ywemGrwoyprgFe
r8LGSo42uJi0zNf5IxmVzrDlRwKBgQDUa3P/+GxgpUYnmlt63/7sII6HDssdTHa9
x5uPy8/2ackNR7FruEAJR1jz6akvKnvtbCBeRxLeOFwsseFta8rb2vks7a/3I8ph
gJlbw5Bttpc+QsNgC61TdSKVsfWWae+YT77cfGPM4RaLlxRnccW1/HZjP2AMiDYG
WCiluO+svQKBgQC3a/yk4FQL1EXZZmigysOCgY6Ptfm+J3TmBQYcf/R4F0mYjl7M
4coxyxNPEty92Gulieh5ey0eMhNsFB1SEmNTm/HmV+V0tApgbsJ0T8SyO41Xfar7
lHZjlLN0xQFt+V9vyA3Wyh9pVGvFiUtywuE7pFqS+hrH2HNindfF1MlQAQKBgQDF
YxBIxKzY5duaA2qMdMcq3lnzEIEXua0BTxGz/n1CCizkZUFtyqnetWjoRrGK/Zxp
FDfDw6G50397nNPQXQEFaaZv5HLGYYC3N8vKJKD6AljqZxmsD03BprA7kEGYwtn8
m+XMdt46TNMpZXt1YJiLMo1ETmjPXGdvX85tqLs2tQKBgQDCbwd+OBzSiic3IQlD
E/OHAXH6HNHmUL3VD5IiRh4At2VAIl8JsmafUvvbtr5dfT3PA8HB6sDG4iXQsBbR
oTSAo/DtIWt1SllGx6MvcPqL1hp1UWfoIGTnE3unHtgPId+DnjMbTcuZOuGl7evf
abw8VeY2goORjpBXsfydBETbgQ==
-----END PRIVATE KEY-----
";

    /// PKCS#8 ECDSA P-256 (`ssh-keygen -t ecdsa -m pkcs8`).
    const PKCS8_P256: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgE0C7/pyJDcZTAgWo
ydj6EE8QkZ91jtGoGmdYAVd7LaqhRANCAATWkGOof7R/PAUuOr2+ZPUgB8rGVvgr
qa92U3p4fkJToKXku5eq/32OBj23YMtz76jO3yfMbtG3l1JWLowPA8tV
-----END PRIVATE KEY-----
";

    /// SEC1 EC key (`ssh-keygen -t ecdsa -m PEM`, `openssl ecparam -genkey`), P-384.
    const SEC1_P384: &str = "-----BEGIN EC PRIVATE KEY-----
MIGkAgEBBDBNK0jwKqqf8zkM+Z2l++9r8bzdTS/XCoB4N1J07dPxpByyJyGbhvIy
1kLvY2gIvlmgBwYFK4EEACKhZANiAAQvPxAK2RhvH/k5inDa9oMxUZPvvb9fq8G3
9dKW1tS+ywhejnKeu/48HXAXgx2g6qMJjEPpcTy/DaYm12r3GTaRzOBQmxSItStk
lpQg5vf23Fc9fFrQ9AnQKrb1dgTkoxQ=
-----END EC PRIVATE KEY-----";

    /// PKCS#8 Ed25519, from RFC 8410 section 10.3.
    const PKCS8_ED25519: &str = "-----BEGIN PRIVATE KEY-----
MC4CAQAwBQYDK2VwBCIEINTuctv5E1hK1bbY8fdp+K06/nwoy/HU++CXqI9EdVhC
-----END PRIVATE KEY-----";

    /// Legacy passphrase-protected PEM (`Proc-Type: 4,ENCRYPTED`); passphrase "12345".
    const PKCS1_RSA_ENCRYPTED: &str = "-----BEGIN RSA PRIVATE KEY-----
Proc-Type: 4,ENCRYPTED
DEK-Info: AES-128-CBC,EA77308AAF46981303D8C44D548D097E

QR18hXmAgGehm1QMMYGF34PAtBpTj+8/ZPFx2zZxir7pzDpfYoNAIf/fzLsW1ruG
0xo/ZK/T3/TpMgjmLsCR6q+KU4jmCcCqWQIGWYJt9ljFI5y/CXr5uqP3DKcqtdxQ
fbBAfXJ8ITF+Tj0Cljm2S1KYHor+mkil5Lf/ZNiHxcLfoI3xRnpd+2cemN9Ly9eY
HNTbeWbLosfjwdfPJNWFNV5flm/j49klx/UhXhr5HNFNgp/MlTrvkH4rBt4wYPpE
cZBykt4Fo1KGl95pT22inGxQEXVHF1Cfzrf5doYWxjiRTmfhpPSz/Tt0ev3+jIb8
Htx6N8tNBoVxwCiQb7jj3XNim2OGohIp5vgW9sh6RDfIvr1jphVOgCTFKSo37xk0
156EoCVo3VcLf+p0/QitbUHR+RGW/PvUJV/wFR5ShYqjI+N2iPhkD24kftJ/MjPt
AAwCm/GYoYjGDhIzQMB+FETZKU5kz23MQtZFbYjzkcI/RE87c4fkToekNCdQrsoZ
wG0Ne2CxrwwEnipHCqT4qY+lZB9EbqQgbWOXJgxA7lfznBFjdSX7uDc/mnIt9Y6B
MZRXH3PTfotHlHMe+Ypt5lfPBi/nruOl5wLo3L4kY5pUyqR0cXKNycIJZb/pJAnE
ryIb59pZP7njvoHzRqnC9dycnTFW3geK5LU+4+JMUS32F636aorunRCl6IBmVQHL
uZ+ue714fn/Sn6H4dw6IH1HMDG1hr8ozP4sNUCiAQ05LsjDMGTdrUsr2iBBpkQhu
VhUDZy9g/5XF1EgiMbZahmqi5WaJ5K75ToINHb7RjOE7MEiuZ+RPpmYLE0HXyn9X
HTx0ZGr022dDI6nkvUm6OvEwLUUmmGKRHKe0y1EdICGNV+HWqnlhGDbLWeMyUcIY
M6Zh9Dw3WXD3kROf5MrJ6n9MDIXx9jy7nmBh7m6zKjBVIw94TE0dsRcWb0O1IoqS
zLQ6ihno+KsQHDyMVLEUz1TuE52rIpBmqexDm3PdDfCgsNdBKP6QSTcoqcfHKeex
K93FWgSlvFFQQAkJumJJ+B7ZWnK+2pdjdtWwTpflAKNqc8t//WmjWZzCtbhTHCXV
1dnMk7azWltBAuXnjW+OqmuAzyh3ayKgqfW66mzSuyQNa1KqFhqpJxOG7IHvxVfQ
kYeSpqODnL87Zd/dU8s0lOxz3/ymtjPMHlOZ/nHNqW90IIeUwWJKJ46Kv6zXqM1t
MeD1lvysBbU9rmcUdop0D3MOgGpKkinR5gy4pUsARBiz4WhIm8muZFIObWes/GDS
zmmkQRO1IcfXKAHbq/OdwbLBm4vM9nk8vPfszoEQCnfOSd7aWrLRjDR+q2RnzNzh
K+fodaJ864JFIfB/A+aVviVWvBSt0eEbEawhTmNPerMrAQ8tRRhmNxqlDP4gOczi
iKUmK5recsXk5us5Ik7peIR/f9GAghpoJkF0HrHio47SfABuK30pzcj62uNWGljS
3d9UQLCepT6RiPFhks/lgimbtSoiJHql1H9Q/3q4MuO2PuG7FXzlTnui3zGw/Vvy
br8gXU8KyiY9sZVbmplRPF+ar462zcI2kt0a18mr0vbrdqp2eMjb37QDbVBJ+rPE
-----END RSA PRIVATE KEY-----
";

    fn ed25519() -> PrivateKey {
        PrivateKey::random(&mut UnwrapErr(SysRng), Algorithm::Ed25519).unwrap()
    }

    #[test]
    fn decodes_classic_pem_and_pkcs8_keys() {
        let rsa = decode_private_key(PKCS1_RSA, None).unwrap();
        assert!(rsa.algorithm().is_rsa());
        assert!(!rsa.is_encrypted());
        assert!(!private_key_is_encrypted(PKCS1_RSA));

        assert!(decode_private_key(PKCS8_RSA, None)
            .unwrap()
            .algorithm()
            .is_rsa());
        assert_eq!(
            decode_private_key(PKCS8_P256, None).unwrap().algorithm(),
            Algorithm::Ecdsa {
                curve: EcdsaCurve::NistP256
            }
        );
        assert_eq!(
            decode_private_key(SEC1_P384, None).unwrap().algorithm(),
            Algorithm::Ecdsa {
                curve: EcdsaCurve::NistP384
            }
        );
        assert_eq!(
            decode_private_key(PKCS8_ED25519, None).unwrap().algorithm(),
            Algorithm::Ed25519
        );
    }

    #[test]
    fn stale_passphrase_does_not_break_an_unencrypted_key() {
        // A profile may still carry a passphrase after the key was re-exported without one.
        for key in [PKCS1_RSA, PKCS8_RSA, PKCS8_P256, SEC1_P384, PKCS8_ED25519] {
            decode_private_key(key, Some("left-over")).unwrap();
        }
        let openssh = ed25519().to_openssh(LineEnding::LF).unwrap();
        decode_private_key(&openssh, Some("left-over")).unwrap();
    }

    #[test]
    fn tolerates_crlf_indentation_and_bom() {
        let crlf = PKCS1_RSA.replace('\n', "\r\n");
        decode_private_key(&crlf, None).unwrap();
        let pasted: String = PKCS8_P256.lines().map(|l| format!("    {l}  \n")).collect();
        decode_private_key(&format!("\u{feff}\n\n{pasted}\n"), None).unwrap();
    }

    #[test]
    fn encrypted_keys_need_the_right_passphrase() {
        // Legacy PEM encryption.
        assert!(private_key_is_encrypted(PKCS1_RSA_ENCRYPTED));
        assert!(decode_private_key(PKCS1_RSA_ENCRYPTED, Some("12345"))
            .unwrap()
            .algorithm()
            .is_rsa());
        let err = decode_private_key(PKCS1_RSA_ENCRYPTED, None).unwrap_err();
        assert!(
            err.to_string().contains("no passphrase was provided"),
            "{err}"
        );
        let err = decode_private_key(PKCS1_RSA_ENCRYPTED, Some("wrong")).unwrap_err();
        assert!(err.to_string().contains("Incorrect passphrase"), "{err}");

        // Encrypted PKCS#8.
        let key = ed25519();
        let mut pem = Vec::new();
        russh::keys::encode_pkcs8_pem_encrypted(&key, b"hunter22", 10, &mut pem).unwrap();
        let pem = String::from_utf8(pem).unwrap();
        assert!(private_key_is_encrypted(&pem));
        assert_eq!(
            decode_private_key(&pem, Some("hunter22"))
                .unwrap()
                .public_key(),
            key.public_key()
        );
        let err = decode_private_key(&pem, None).unwrap_err();
        assert!(
            err.to_string().contains("no passphrase was provided"),
            "{err}"
        );
        let err = decode_private_key(&pem, Some("wrong")).unwrap_err();
        assert!(err.to_string().contains("Incorrect passphrase"), "{err}");

        // Encrypted OpenSSH format keeps working as before.
        let enc = key
            .encrypt(&mut SysRng, "hunter22")
            .unwrap()
            .to_openssh(LineEnding::LF)
            .unwrap();
        assert!(private_key_is_encrypted(&enc));
        assert_eq!(
            decode_private_key(&enc, Some("hunter22"))
                .unwrap()
                .public_key(),
            key.public_key()
        );
        assert!(decode_private_key(&enc, None)
            .unwrap_err()
            .to_string()
            .contains("no passphrase was provided"));
        assert!(decode_private_key(&enc, Some("wrong"))
            .unwrap_err()
            .to_string()
            .contains("Incorrect passphrase"));
        assert!(!private_key_is_encrypted(
            &key.to_openssh(LineEnding::LF).unwrap()
        ));
    }

    #[test]
    fn unsupported_or_malformed_keys_get_a_specific_error() {
        let des3 = PKCS1_RSA_ENCRYPTED.replace(
            "DEK-Info: AES-128-CBC,EA77308AAF46981303D8C44D548D097E",
            "DEK-Info: DES-EDE3-CBC,EA77308AAF469813",
        );
        let err = decode_private_key(&des3, Some("12345")).unwrap_err();
        assert!(err.to_string().contains("DES-EDE3-CBC"), "{err}");
        assert!(err.to_string().contains("ssh-keygen -p"), "{err}");

        for junk in [
            "",
            "not a key",
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIA== me@host",
        ] {
            let err = decode_private_key(junk, None).unwrap_err();
            assert!(
                err.to_string().contains("Invalid SSH private key format"),
                "{err}"
            );
            assert!(!private_key_is_encrypted(junk));
        }
        let truncated = &PKCS1_RSA[..PKCS1_RSA.len() / 2];
        assert!(decode_private_key(truncated, None).is_err());
    }

    #[test]
    fn key_text_in_the_path_field_is_recognised() {
        assert!(looks_like_private_key_text(PKCS1_RSA));
        assert!(looks_like_private_key_text(
            "-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA"
        ));
        assert!(looks_like_private_key_text(
            "PuTTY-User-Key-File-3: ssh-ed25519"
        ));
        for path in [
            "~/.ssh/id_ed25519",
            "C:\\Users\\me\\key.pem",
            "/home/me/aws.pem",
        ] {
            assert!(!looks_like_private_key_text(path));
        }
    }

    fn secret(prompt: &str) -> AuthPromptItem {
        AuthPromptItem {
            prompt: prompt.to_string(),
            echo: false,
        }
    }

    #[test]
    fn only_real_password_prompts_get_the_stored_password() {
        for p in [
            "Password: ",
            "password:",
            "tester@host's password: ",
            "(current) UNIX password: ",
        ] {
            assert!(looks_like_password_prompt(&secret(p)), "{p}");
        }
        for p in [
            "Verification code: ",
            "One-time password (OATH) for `tester': ",
            "Enter OTP: ",
            "Duo two-factor login for tester\nPasscode or option (1-3): ",
            "New password: ",
            "Retype new password: ",
            "Password again: ",
            "Token password: ",
            "YubiKey for `tester': ",
            "",
        ] {
            assert!(!looks_like_password_prompt(&secret(p)), "{p}");
        }
        // A prompt whose answer is echoed is not asking for a secret.
        assert!(!looks_like_password_prompt(&AuthPromptItem {
            prompt: "Password: ".into(),
            echo: true,
        }));
    }

    #[test]
    fn challenge_error_names_the_prompt() {
        let err = AuthChallengeError::NeedsUser {
            prompts: vec!["Verification code: ".into()],
        };
        assert!(err.to_string().contains("\"Verification code\""), "{err}");
    }

    #[test]
    fn exec_output_explains_failures() {
        let ok = ExecOutput {
            exit_status: Some(0),
            ..Default::default()
        };
        assert!(ok.success());
        assert!(ok.clone().into_checked("x").is_ok());

        let failed = ExecOutput {
            stdout: "some output\n".into(),
            stderr: "cp: cannot create regular file: Permission denied\n".into(),
            exit_status: Some(1),
            ..Default::default()
        };
        assert!(!failed.success());
        assert_eq!(
            failed.clone().into_checked("Copying a to b").unwrap_err().to_string(),
            "Copying a to b failed: cp: cannot create regular file: Permission denied (exit status 1)"
        );

        let silent = ExecOutput {
            exit_status: Some(127),
            ..Default::default()
        };
        assert_eq!(silent.failure_message(), "exit status 127");
        let killed = ExecOutput {
            exit_signal: Some("KILL".into()),
            ..Default::default()
        };
        assert_eq!(killed.failure_message(), "killed by signal KILL");
        // No exit status at all is not success.
        assert!(!ExecOutput::default().success());
        // Exit 0 with truncated output is not success either.
        let cut = ExecOutput {
            exit_status: Some(0),
            truncated: true,
            ..Default::default()
        };
        assert!(!cut.success());
    }

    #[test]
    fn exec_state_caps_output_across_both_streams() {
        let mut split = ExecState::new(10, false);
        split.push(false, b"123456");
        split.push(true, b"abcdef");
        split.push(false, b"more");
        let out = split.into_output();
        assert_eq!(out.stdout, "123456");
        assert_eq!(out.stderr, "abcd");
        assert!(out.truncated);

        let mut merged = ExecState::new(100, true);
        merged.push(false, b"out1 ");
        merged.push(true, b"err1 ");
        merged.push(false, b"out2");
        let out = merged.into_output();
        assert_eq!(out.stdout, "out1 err1 out2");
        assert_eq!(out.stderr, "");
        assert!(!out.truncated);
    }

    #[test]
    fn sh_wrap_quotes_embedded_single_quotes() {
        assert_eq!(sh_wrap("echo hi"), "sh -c 'echo hi'");
        assert_eq!(sh_wrap("echo 'a b'"), "sh -c 'echo '\\''a b'\\'''");
    }

    #[tokio::test]
    async fn handshake_deadline_does_not_run_while_a_host_key_prompt_is_open() {
        let budget = Duration::from_millis(700);

        // No prompt: a handshake slower than the budget times out.
        let clock = HandshakeClock::default();
        let slow = tokio::time::sleep(Duration::from_millis(3000));
        assert!(with_handshake_timeout(slow, budget, &clock).await.is_none());

        // The user takes far longer than the budget to answer the prompt: no timeout.
        let clock = Arc::new(HandshakeClock::default());
        let c = Arc::clone(&clock);
        let with_prompt = async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            c.prompt_open.store(true, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(2500)).await;
            c.prompt_open.store(false, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(100)).await;
            "connected"
        };
        assert_eq!(
            with_handshake_timeout(with_prompt, budget, &clock).await,
            Some("connected")
        );

        // After the prompt is answered the deadline applies again.
        let clock = Arc::new(HandshakeClock::default());
        let c = Arc::clone(&clock);
        let stalls_after_prompt = async move {
            c.prompt_open.store(true, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(600)).await;
            c.prompt_open.store(false, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_secs(30)).await;
        };
        let started = std::time::Instant::now();
        assert!(with_handshake_timeout(stalls_after_prompt, budget, &clock)
            .await
            .is_none());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn output_gate_pauses_until_acknowledged() {
        let gate = OutputGate::new(100);
        assert!(!gate.is_full());
        gate.add(60);
        assert!(!gate.is_full());
        gate.add(60);
        assert!(gate.is_full());
        assert_eq!(gate.pending_bytes(), 120);

        // A full gate keeps the reader waiting.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), gate.wait_for_room())
                .await
                .is_err()
        );

        let waiter = {
            let gate = gate.clone();
            tokio::spawn(async move { gate.wait_for_room().await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        gate.ack(10);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished(), "110 of 100 bytes are still pending");
        gate.ack(60);
        tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("the reader resumes once there is room")
            .expect("waiter task");

        // Acknowledging more than was delivered never underflows.
        gate.ack(10_000);
        assert_eq!(gate.pending_bytes(), 0);
    }
}
